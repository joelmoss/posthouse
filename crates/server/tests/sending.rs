//! Sending (docs/sending-mail.md): who may send, what a send stores, and how
//! the `deliver` job hands a Delivery to the outbound Postfix.

mod common;

use common::mail::{add_label, delete_message};
use common::sender::{MESSAGE, Sender};
use posthouse_server::audit::Actor;
use posthouse_server::daily_limit::DailyLimits;
use posthouse_server::db::MIGRATOR;
use posthouse_server::deliver::{self, Refused};
use posthouse_server::jobs::Ran;
use posthouse_server::sending;
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_message_goes_to_everyone_without_its_bcc_header(db: PgPool) {
    let joel = Sender::allowed(&db).await;

    let delivery = joel.send(MESSAGE).await.unwrap();
    assert_eq!(joel.state(delivery).await, "waiting");
    assert!(matches!(joel.work().await, Some(Ran::Finished(_))));

    let handed = joel.postfix.handed();
    assert_eq!(handed.len(), 1);
    assert!(
        handed[0].mail.starts_with("MAIL FROM:<joel@example.com> "),
        "{}",
        handed[0].mail
    );
    assert_eq!(
        handed[0].recipients,
        ["ann@example.org", "bob@example.org", "cat@example.net"]
    );
    let without_bcc = MESSAGE.replace("Bcc: cat@example.net\r\n", "");
    let id_header = format!("X-Posthouse-Delivery: {delivery}:1\r\n");
    let (_, unsigned) = common::sender::take_out_signature(&handed[0].message);
    assert_eq!(unsigned, id_header + &without_bcc);
    assert_eq!(joel.state(delivery).await, "handed_over");
    assert_eq!(joel.work().await, None);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn what_is_stored_is_in_sent_and_keeps_its_bcc_header(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    joel.send(MESSAGE).await.unwrap();

    let (hash, read, role): (Vec<u8>, bool, String) = sqlx::query_as(
        "SELECT m.raw_hash, m.read, l.role
         FROM deliveries d
         JOIN messages m ON m.mailbox_id = d.mailbox_id AND m.id = d.message_id
         JOIN message_labels ml ON ml.mailbox_id = m.mailbox_id AND ml.message_id = m.id
         JOIN labels l ON l.mailbox_id = ml.mailbox_id AND l.id = ml.label_id
         WHERE m.mailbox_id = $1",
    )
    .bind(joel.mailbox)
    .fetch_one(&db)
    .await
    .unwrap();
    assert!(read);
    assert_eq!(role, "sent");

    let storage = joel.stand_ins.storage();
    let mut conn = db.acquire().await.unwrap();
    let key = storage.key(&mut conn, joel.workspace).await.unwrap();
    let stored = storage
        .find(&key.unwrap(), &hash.try_into().unwrap())
        .await
        .unwrap()
        .unwrap();
    let raw = storage.read(&stored, 0..stored.len()).await.unwrap();
    assert_eq!(String::from_utf8(raw).unwrap(), MESSAGE);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn the_same_file_sent_twice_is_one_message_and_two_deliveries(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    joel.send(MESSAGE).await.unwrap();
    joel.send(MESSAGE).await.unwrap();

    let counts: (i64, i64) =
        sqlx::query_as("SELECT (SELECT count(*) FROM messages), (SELECT count(*) FROM deliveries)")
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(counts, (1, 2));
}

/// Such as a copy of one's own message, saved from the Inbox and sent again.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_file_already_received_goes_under_sent_and_is_read(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    joel.send(MESSAGE).await.unwrap();
    let message: Uuid = sqlx::query_scalar("SELECT id FROM messages")
        .fetch_one(&db)
        .await
        .unwrap();
    // As it would be had it been received.
    joel.sql("DELETE FROM message_labels").await;
    joel.sql("UPDATE messages SET read = false").await;
    add_label(&db, joel.mailbox, message, joel.inbox).await;
    let filed = async || -> (bool, i64, Vec<String>) {
        sqlx::query_as(
            "SELECT m.read, m.version, array_agg(l.role ORDER BY l.role)
             FROM messages m
             JOIN message_labels ml ON ml.mailbox_id = m.mailbox_id AND ml.message_id = m.id
             JOIN labels l ON l.mailbox_id = ml.mailbox_id AND l.id = ml.label_id
             GROUP BY m.mailbox_id, m.id",
        )
        .fetch_one(&db)
        .await
        .unwrap()
    };
    let received = filed().await;
    assert_eq!(
        (received.0, &received.2[..]),
        (false, &["inbox".into()][..])
    );

    joel.send(MESSAGE).await.unwrap();

    let sent = filed().await;
    assert!(sent.0);
    assert!(sent.1 > received.1, "Devices fetch the change");
    assert_eq!(sent.2, ["inbox", "sent"]);

    // Nothing changes the next time, so no Device has it to fetch.
    joel.send(MESSAGE).await.unwrap();
    assert_eq!(filed().await, sent);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_workspace_sends_only_while_it_is_allowed_to(db: PgPool) {
    let joel = Sender::new(&db).await;
    assert!(matches!(joel.send(MESSAGE).await, Err(Refused::NotAllowed)));

    assert_eq!(joel.allow().await, Some(0));
    joel.send(MESSAGE).await.unwrap();

    assert!(joel.pause().await);
    assert!(matches!(joel.send(MESSAGE).await, Err(Refused::NotAllowed)));
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn allowing_and_pausing_are_audited_and_the_first_time_is_kept(db: PgPool) {
    let first = async || -> Option<String> {
        sqlx::query_scalar("SELECT sending_first_allowed_at::text FROM workspaces")
            .fetch_one(&db)
            .await
            .unwrap()
    };
    let joel = Sender::new(&db).await;
    assert_eq!(first().await, None);
    joel.allow().await;
    let allowed_at = first().await;
    assert!(allowed_at.is_some());
    joel.pause().await;
    joel.allow().await;
    assert_eq!(first().await, allowed_at);
    // Neither changes anything when it is so already.
    assert_eq!(joel.allow().await, None);

    let entries: Vec<(String, Value)> = sqlx::query_as(
        "SELECT actor, after - 'sending_first_allowed_at' - 'sending_paused_at'
         FROM audit_entries
         WHERE table_name = 'workspaces' AND action = 'update' AND workspace_id = $1
           AND after ? 'sending_allowed'
         ORDER BY at, id",
    )
    .bind(joel.workspace)
    .fetch_all(&db)
    .await
    .unwrap();
    let allowed = (
        "operator: placement tests".to_owned(),
        json!({ "sending_allowed": true }),
    );
    let paused = (
        "operator: looks like spam".to_owned(),
        json!({ "sending_allowed": false }),
    );
    assert_eq!(entries, [allowed.clone(), paused, allowed]);
}

/// When it began is what `allow` counts from, so a second pause mustn't move it.
#[sqlx::test(migrator = "MIGRATOR")]
async fn pausing_a_paused_workspace_changes_nothing(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    assert!(joel.pause().await);
    joel.paused_for("30 days").await;

    assert!(!joel.pause().await);

    let days: f64 = sqlx::query_scalar(
        "SELECT extract(epoch FROM now() - sending_paused_at)::float8 / 86400 FROM workspaces",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert!((29.9..30.1).contains(&days), "{days}");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_workspace_is_found_by_its_id_or_a_proven_domain(db: PgPool) {
    let joel = Sender::new(&db).await;
    let find = async |name: &str| {
        let mut conn = db.acquire().await.unwrap();
        sending::find_workspace(&mut conn, name).await.unwrap()
    };
    assert_eq!(
        find(&joel.workspace.to_string()).await,
        Some(joel.workspace)
    );
    assert_eq!(find("Example.com").await, Some(joel.workspace));
    joel.stage("unverified").await;
    assert_eq!(find("example.com").await, None);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn the_from_address_must_be_the_workspaces_own_at_a_ready_domain(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let from = |header: &str| MESSAGE.replace("From: Joel <joel@example.com>", header);

    for wrong in [
        "From: ann@example.org",
        "From: joel@example.com, ann@example.org",
        "From: joel@example.com\r\nFrom: ann@example.org",
        "Sender: joel@example.com",
        "From: Boss, joel@example.com",
        "From: joel@example.com\r\nFrom: \"ceo@bank.example\"",
        "From: ceo@bank.example:joel@example.com;",
    ] {
        let sent = joel.send(&from(wrong)).await;
        assert!(matches!(sent, Err(Refused::From)), "{wrong}: {sent:?}");
    }

    let (actor, storage) = (Actor::CleanUp, joel.stand_ins.storage());
    let unknown = from("From: nobody@example.com");
    let (limits, nobody) = (DailyLimits::LOCAL, "nobody@example.com");
    let sent = deliver::send(&db, &storage, limits, &actor, nobody, unknown.into()).await;
    assert!(matches!(sent, Err(Refused::NoSuchAddress)), "{sent:?}");

    joel.stage("verified").await;
    let sent = joel.send(MESSAGE).await;
    assert!(matches!(sent, Err(Refused::NotSendingReady)), "{sent:?}");
    joel.stage("receiving").await;
    joel.send(MESSAGE).await.unwrap();
}

/// The signature would vouch for whoever they name.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_file_goes_without_the_headers_that_name_another_sender(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let others = "Sender: Ann <ann@example.com>\r\nresent-from: ann@example.com\r\n\
                  Resent-Sender : ann@example.com\r\nResent-Bcc: dan@example.org\r\n";

    joel.send(&format!("{others}{MESSAGE}")).await.unwrap();
    joel.work().await;

    let handed = &joel.postfix.handed()[0];
    assert!(!handed.recipients.contains(&"dan@example.org".into()));
    let (_, unsigned) = common::sender::take_out_signature(&handed.message);
    let without_bcc = MESSAGE.replace("Bcc: cat@example.net\r\n", "");
    let (id_header, message) = unsigned.split_once("\r\n").unwrap();
    assert!(id_header.starts_with("X-Posthouse-Delivery: "));
    assert_eq!(message, without_bcc);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_message_needs_recipients_mail_can_be_sent_to(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let to = |header: &str| format!("From: joel@example.com\r\n{header}\r\n\r\nHello\r\n");

    let sent = joel.send(&to("Subject: To nobody")).await;
    assert!(matches!(sent, Err(Refused::NoRecipients)), "{sent:?}");

    let sent = joel
        .send(&to(
            "To: ann@example.org, joel@localhost, \"a> SIZE=1\"@example.org",
        ))
        .await;
    assert!(matches!(sent, Err(Refused::BadRecipients(2))), "{sent:?}");
}

/// `To: ann, bob@example.org` would go to Bob alone, so nobody is sent it, and whoever sends it is
/// told which header is wrong, with nothing from it.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_message_naming_somebody_with_no_address_isnt_sent(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let to = |headers: &str| format!("From: joel@example.com\r\n{headers}\r\n\r\nHello\r\n");
    for (headers, named) in [
        ("To: ann, bob@example.org", "To"),
        ("To: bob@example.org\r\nCc: Ann <>", "Cc"),
        (
            "To: bob@example.org\r\nBcc: Friends: ann, cat@example.net;",
            "Bcc",
        ),
        ("To: ann\r\nBcc: ann", "To and Bcc"),
    ] {
        let refused = joel.send(&to(headers)).await.unwrap_err();
        assert!(
            matches!(refused, Refused::WithoutAddress(_)),
            "{headers}: {refused:?}"
        );
        let said = refused.to_string();
        assert!(
            said.ends_with(&format!("in the message's {named}")),
            "{said}"
        );
        assert!(!said.contains("ann"), "{said}");
    }

    let empty_group = to("To: undisclosed-recipients:;\r\nBcc: bob@example.org");
    joel.send(&empty_group).await.unwrap();
    joel.work().await;
    assert_eq!(joel.postfix.handed()[0].recipients, ["bob@example.org"]);
}

/// A mail server would end the headers there. Leaving the line out could lose text without a word,
/// as when a file has no empty line between its headers and its text.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_message_with_other_lines_among_its_headers_isnt_sent(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let headers = "From: joel@example.com\r\nTo: ann@example.org\r\n";
    for lines in [
        "Secret: text\r\nis here\r\n",
        "Dear Secret: text\r\n\r\nmore\r\n",
        "X-Secrét: text\r\n\r\nmore\r\n",
        "secret text\r\n Bcc: cat@example.net\r\n\r\nmore\r\n",
        "Secret text",
    ] {
        let refused = joel.send(&format!("{headers}{lines}")).await.unwrap_err();

        assert!(
            matches!(refused, Refused::NotAHeader),
            "{lines:?}: {refused:?}"
        );
        let said = refused.to_string();
        assert!(!said.to_lowercase().contains("secr"), "{said}");
    }
    let stored: i64 = sqlx::query_scalar("SELECT count(*) FROM messages")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!((stored, joel.stand_ins.blobs.puts()), (0, 0));

    // The line a mailbox file puts before each message is no part of it.
    let mbox = format!("From joel@example.com Thu Dec 24 10:00:00 2026\r\n{MESSAGE}");
    joel.send(&mbox).await.unwrap();
    joel.work().await;
    let message = &joel.postfix.handed()[0].message;
    assert!(
        message.contains("\r\nFrom: Joel <joel@example.com>\r\n"),
        "{message}"
    );
    assert!(!message.contains("10:00:00"), "{message}");
}

/// Postfix would never take more, so it isn't tried for 5 days first.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_message_has_at_most_1000_recipients(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let to = |count: usize| {
        let mut people: Vec<String> = (1..=count).map(|n| format!("p{n}@example.org")).collect();
        // Somebody named twice counts once.
        people.push("P1@example.org".into());
        let people = people.join(",\r\n ");
        format!("From: joel@example.com\r\nTo: {people}\r\n\r\nHello\r\n")
    };

    let sent = joel.send(&to(1001)).await;
    assert!(
        matches!(sent, Err(Refused::TooManyRecipients(1001))),
        "{sent:?}"
    );
    assert_eq!(joel.stand_ins.blobs.puts(), 0);
    assert_eq!(joel.jobs().await, []);

    joel.send(&to(1000)).await.unwrap();
    joel.work().await;
    assert_eq!(joel.postfix.handed()[0].recipients.len(), 1000);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn nobody_is_sent_a_message_when_one_recipient_is_refused(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let delivery = joel.send(MESSAGE).await.unwrap();

    joel.postfix.refuse(Some(("bob@example.org", "550 5.1.1")));
    assert!(matches!(joel.work().await, Some(Ran::Failed { .. })));
    assert_eq!(joel.postfix.handed(), []);
    assert_eq!(joel.state(delivery).await, "waiting");
    // Postfix's reply names the recipient, and the error mustn't.
    let error = "the outbound Postfix refused a recipient: 550 5.1.1".to_owned();
    assert_eq!(joel.jobs().await, [(1, Some(error), false)]);

    // The next try goes to everyone.
    joel.postfix.refuse(None);
    sqlx::query("UPDATE jobs SET run_at = now()")
        .execute(&db)
        .await
        .unwrap();
    joel.work().await;
    assert_eq!(joel.postfix.handed()[0].recipients.len(), 3);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_paused_workspaces_deliveries_are_held_until_it_is_allowed(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let delivery = joel.send(MESSAGE).await.unwrap();
    joel.pause().await;

    assert!(matches!(joel.work().await, Some(Ran::Finished(_))));
    assert_eq!(joel.postfix.handed(), []);
    assert_eq!(joel.state(delivery).await, "waiting");
    // Its next run is queued for later, and no try was used up.
    assert_eq!(joel.jobs().await, [(0, None, false)]);

    assert_eq!(joel.allow().await, Some(1));
    assert!(matches!(joel.work().await, Some(Ran::Finished(_))));
    assert_eq!(joel.postfix.handed().len(), 1);
    assert_eq!(joel.state(delivery).await, "handed_over");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_delivery_is_held_while_its_domain_isnt_sending_ready(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let delivery = joel.send(MESSAGE).await.unwrap();
    joel.stage("verified").await;

    joel.work().await;

    assert_eq!(joel.postfix.handed(), []);
    assert_eq!(joel.state(delivery).await, "waiting");
    assert_eq!(joel.jobs().await, [(0, None, false)]);
}

/// The Delivery keeps the ID the draft had, so a draft is never sent twice.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_delivery_outlives_its_message(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let delivery = joel.send(MESSAGE).await.unwrap();
    let message: Uuid = sqlx::query_scalar("SELECT id FROM messages")
        .fetch_one(&db)
        .await
        .unwrap();

    delete_message(&db, joel.mailbox, message).await;

    let kept: Uuid = sqlx::query_scalar("SELECT message_id FROM deliveries WHERE id = $1")
        .bind(delivery)
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(kept, message);
}

/// Everyone read from a Bcc is sent the message, so none of those headers may be in it, however it
/// is laid out. Nor may another Delivery's ID.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_badly_laid_out_header_is_taken_out_too(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let rest = "To: ann@example.org\r\n\r\nHello\r\n";
    let forged = format!("X-Posthouse-Delivery: {}:1", Uuid::nil());
    for (count, start) in [
        " Bcc: cat@example.net\r\nFrom: joel@example.com\r\n".to_owned(),
        "From: joel@example.com\r\n\x0cBcc: cat@example.net\r\n".to_owned(),
        "From: joel@example.com\r\n\rBcc: dan@example.net,\r\n\tcat@example.net\r\n".to_owned(),
        format!("From: joel@example.com\r\n\x0c{forged}\r\nBcc: cat@example.net\r\n"),
        format!(" {forged}\r\nFrom: joel@example.com\r\nBcc: cat@example.net\r\n"),
    ]
    .iter()
    .enumerate()
    {
        joel.send(&format!("{start}{rest}")).await.unwrap();
        joel.work().await;

        let handed = &joel.postfix.handed()[count];
        assert!(
            handed.recipients.contains(&"cat@example.net".to_owned()),
            "{start:?}"
        );
        let message = &handed.message;
        // With its colon, since the DKIM signature's base64 can hold the letters by chance.
        for hidden in ["example.net", "Bcc:", &Uuid::nil().to_string()] {
            assert!(!message.contains(hidden), "{start:?} became {message:?}");
        }
    }
}

/// A message can't pass itself off as another Delivery.
#[sqlx::test(migrator = "MIGRATOR")]
async fn an_id_header_in_the_message_itself_is_taken_out(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let forged = format!("x-posthouse-delivery: {}:1\r\n{MESSAGE}", Uuid::nil());
    let delivery = joel.send(&forged).await.unwrap();

    joel.work().await;

    let message = &joel.postfix.handed()[0].message;
    assert!(message.starts_with(&format!("X-Posthouse-Delivery: {delivery}:1\r\n")));
    assert!(!message.contains(&Uuid::nil().to_string()), "{message}");
}
