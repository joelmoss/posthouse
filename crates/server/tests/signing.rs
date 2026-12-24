//! Signing what is sent with its Domain's DKIM key, and having Rspamd score
//! it (docs/sending-mail.md). `bin/dev smoke` checks the signatures
//! themselves, with another program's verifier, where the message arrives.

mod common;

use axum::Router;
use axum::body::Bytes;
use axum::http::HeaderMap;
use axum::routing::post;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use common::postfix::OnData;
use common::sender::{MESSAGE, Sender, take_out_signature};
use posthouse_server::db::MIGRATOR;
use posthouse_server::dkim::KEY_BITS;
use posthouse_server::jobs::Ran;
use posthouse_server::rspamd::Rspamd;
use rsa::PrivateKey;
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use tokio::sync::mpsc;

fn finished(ran: Option<Ran>) -> bool {
    matches!(ran, Some(Ran::Finished(_)))
}

fn a_key() -> PrivateKey {
    PrivateKey::new(&mut getrandom::SysRng, KEY_BITS).unwrap()
}

/// The value of one of the signature's tags.
fn tag<'a>(signature: &'a str, name: &str) -> &'a str {
    signature
        .split(';')
        .find_map(|tag| tag.strip_prefix(name)?.strip_prefix('='))
        .unwrap_or_else(|| panic!("no {name}= in {signature}"))
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_message_is_signed_as_its_from_domain_without_its_bcc(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    joel.send(MESSAGE).await.unwrap();
    assert!(finished(joel.work().await));

    let (signature, message) = take_out_signature(&joel.postfix.handed()[0].message);
    assert_eq!(tag(&signature, "d"), "example.com");
    assert_eq!(tag(&signature, "s"), "ph1");
    assert_eq!(tag(&signature, "a"), "rsa-sha256");
    let (_, body) = message.split_once("\r\n\r\n").unwrap();
    assert_eq!(tag(&signature, "bh"), STANDARD.encode(Sha256::digest(body)));
    let signed: Vec<&str> = tag(&signature, "h").split(':').collect();
    // Once for the one it has, and once more, so none can be added.
    for name in ["From", "Subject", "To", "Cc", "X-Posthouse-Delivery"] {
        let count = signed
            .iter()
            .filter(|s| s.eq_ignore_ascii_case(name))
            .count();
        assert_eq!(count, 2, "{name} in {signed:?}");
    }
    assert!(!signed.iter().any(|name| name.eq_ignore_ascii_case("bcc")));
}

/// Postfix would change a CR on its own, after it was signed.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_cr_that_ends_no_line_is_gone_before_it_is_signed(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    joel.send(&MESSAGE.replace("Hello", "Hel\rlo\r"))
        .await
        .unwrap();
    assert!(finished(joel.work().await));

    let (_, message) = take_out_signature(&joel.postfix.handed()[0].message);
    assert!(message.contains("\r\n\r\nHel lo\r\n"), "{message:?}");
}

/// As a file has whose every CRLF was made into one again. The stored message is as it was given.
#[sqlx::test(migrator = "MIGRATOR")]
async fn doubled_line_endings_go_as_single_ones(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    joel.send(&MESSAGE.replace('\r', "\r\r")).await.unwrap();
    assert!(finished(joel.work().await));

    let (signature, message) = take_out_signature(&joel.postfix.handed()[0].message);
    let (_, sent) = message.split_once("\r\n").unwrap();
    assert_eq!(sent, MESSAGE.replace("Bcc: cat@example.net\r\n", ""));
    let (_, body) = MESSAGE.split_once("\r\n\r\n").unwrap();
    assert_eq!(tag(&signature, "bh"), STANDARD.encode(Sha256::digest(body)));
}

/// Postfix takes such a space out, and the signature doesn't cover a header laid out so.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_space_before_a_headers_colon_is_gone_before_it_is_signed(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let spaced = MESSAGE
        .replace("From:", "From :")
        .replace("Bcc:", "Bcc :")
        .replace("Subject:", "Subject \t:");
    joel.send(&spaced).await.unwrap();
    assert!(finished(joel.work().await));

    let (_, message) = take_out_signature(&joel.postfix.handed()[0].message);
    let (_, sent) = message.split_once("\r\n").unwrap();
    assert_eq!(sent, MESSAGE.replace("Bcc: cat@example.net\r\n", ""));
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn without_a_published_key_it_waits_and_goes_once_there_is_one(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    joel.remove_key().await;
    let delivery = joel.send(MESSAGE).await.unwrap();
    assert!(finished(joel.work().await));

    assert_eq!(joel.state(delivery).await, "waiting");
    assert_eq!(joel.jobs().await, [(0, None, false)]);

    joel.publish_key(&a_key()).await;
    joel.work_again().await;
    assert_eq!(joel.state(delivery).await, "handed_over");
    assert_eq!(joel.postfix.handed().len(), 1);
}

/// Such as one under another master key, which can be put right.
#[sqlx::test(migrator = "MIGRATOR")]
async fn with_a_key_that_cant_be_read_it_waits(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    sqlx::query("UPDATE dkim_keys SET master_key_version = 2")
        .execute(&mut common::setup(&db).await)
        .await
        .unwrap();
    let delivery = joel.send(MESSAGE).await.unwrap();
    assert!(finished(joel.work().await));

    assert_eq!(joel.state(delivery).await, "waiting");
    assert_eq!(joel.jobs().await, [(0, None, false)]);
    assert_eq!(joel.postfix.handed(), []);
}

/// By then the message is signed with a key that is no longer the Domain's.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_key_removed_or_replaced_just_before_the_mark_holds_it(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let delivery = joel.send(MESSAGE).await.unwrap();
    for (asked, replacement) in [(1, None), (2, Some(a_key()))] {
        // The second run starts with a key of its own.
        joel.publish_key(&a_key()).await;
        joel.make_due().await;
        joel.postfix.on_data(OnData::Wait);
        let run = joel.start();
        joel.postfix.until_asked(asked).await;
        match &replacement {
            Some(key) => joel.publish_key(key).await,
            None => joel.remove_key().await,
        }
        joel.postfix.go_on();

        assert!(finished(run.await.unwrap()));
        assert_eq!(joel.state(delivery).await, "waiting");
        assert_eq!(joel.postfix.handed(), []);
        assert_eq!(joel.jobs().await, [(0, None, false)]);
    }

    joel.postfix.on_data(OnData::Take);
    joel.work_again().await;
    assert_eq!(joel.state(delivery).await, "handed_over");
}

/// Rspamd is given the message as it was sent, once it has gone, so it can
/// only say what it thinks.
#[sqlx::test(migrator = "MIGRATOR")]
async fn rspamd_scores_what_was_sent_and_can_refuse_nothing(db: PgPool) {
    let (told, mut heard) = mpsc::unbounded_channel();
    let rspamd = Router::new().route(
        "/checkv2",
        post(move |headers: HeaderMap, body: Bytes| async move {
            let _ = told.send((headers, body));
            r#"{"action": "reject", "score": 1000.0, "required_score": 15.0}"#
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    tokio::spawn(axum::serve(listener, rspamd).into_future());
    let mut joel = Sender::allowed(&db).await;
    joel.rspamd = Rspamd::at(&address).unwrap();
    let delivery = joel.send(MESSAGE).await.unwrap();

    assert!(finished(joel.work().await));

    assert_eq!(joel.state(delivery).await, "handed_over");
    let (headers, scored) = heard.try_recv().unwrap();
    assert_eq!(scored, joel.postfix.handed()[0].message);
    assert_eq!(headers["queue-id"], format!("{delivery}:1").as_str());
    assert_eq!(headers["user"], "posthouse");
    // It logs an envelope it is told of.
    for envelope in ["from", "rcpt"] {
        assert!(!headers.contains_key(envelope), "{envelope}");
    }
}
