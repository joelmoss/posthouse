//! The LMTP listener Postfix delivers to (docs/receiving-mail.md): the
//! protocol, and that a delivery reaches the ingest worker. What a delivery
//! stores is tested in tests/ingest.rs.

mod common;

use common::checks::StandIns;
use common::mail::{label, mailbox, primary_address, workspace};
use common::setup;
use posthouse_server::db::MIGRATOR;
use posthouse_server::ingest::Ingest;
use posthouse_server::lmtp::Lmtp;
use posthouse_server::storage;
use sqlx::PgPool;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use uuid::Uuid;

/// A listener on a port of its own, as the server runs it.
struct Listening {
    address: std::net::SocketAddr,
    _stop: watch::Sender<bool>,
}

async fn listen(lmtp: Lmtp) -> Listening {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (stop, stopping) = watch::channel(false);
    tokio::spawn(lmtp.serve(listener, stopping));
    Listening {
        address,
        _stop: stop,
    }
}

fn lmtp(db: &PgPool, stand_ins: &StandIns) -> Lmtp {
    Lmtp::new(Ingest::new(db.clone(), stand_ins.storage()))
}

/// A connection, as Postfix's LMTP client holds one.
struct Postfix {
    read: BufReader<OwnedReadHalf>,
    write: OwnedWriteHalf,
}

impl Postfix {
    async fn connect(listening: &Listening) -> Self {
        let (read, write) = TcpStream::connect(listening.address)
            .await
            .unwrap()
            .into_split();
        let mut postfix = Self {
            read: BufReader::new(read),
            write,
        };
        assert!(postfix.reply().await.starts_with("220 "));
        postfix
    }

    async fn send(&mut self, text: &str) {
        self.write.write_all(text.as_bytes()).await.unwrap();
    }

    /// One reply, its lines joined by newlines.
    async fn reply(&mut self) -> String {
        let mut lines = Vec::new();
        loop {
            let mut line = String::new();
            self.read.read_line(&mut line).await.unwrap();
            assert!(line.ends_with("\r\n"), "an unfinished reply: {line:?}");
            let line = line.trim_end().to_owned();
            let last = line.as_bytes().get(3) != Some(&b'-');
            lines.push(line);
            if last {
                return lines.join("\n");
            }
        }
    }

    async fn command(&mut self, command: &str) -> String {
        self.send(&format!("{command}\r\n")).await;
        self.reply().await
    }

    /// LHLO, MAIL FROM and a RCPT TO for each recipient, each answered.
    async fn start(&mut self, recipients: &[&str]) {
        assert!(
            self.command("LHLO mx.posthouse.test")
                .await
                .starts_with("250")
        );
        assert!(
            self.command("MAIL FROM:<ada@example.org>")
                .await
                .starts_with("250")
        );
        for recipient in recipients {
            let reply = self.command(&format!("RCPT TO:<{recipient}>")).await;
            assert!(reply.starts_with("250"), "{reply}");
        }
    }
}

/// Joel's Mailbox, with its Inbox, at a Verified Domain.
async fn joels_mailbox(db: &PgPool) -> Uuid {
    let workspace = workspace(db, "Moss household").await;
    let mailbox = mailbox(db, workspace).await;
    primary_address(db, workspace, mailbox, "joel@example.com").await;
    sqlx::query("UPDATE domains SET stage = 'verified', dbl_clean_at = now()")
        .execute(&mut setup(db).await)
        .await
        .unwrap();
    label(db, mailbox, "Inbox", Some("inbox")).await;
    mailbox
}

const MESSAGE: &str = "From: ada@example.org\r\nSubject: Lunch\r\n\r\nHello\r\n";

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_delivery_answers_for_each_recipient_and_stores_the_message(db: PgPool) {
    let mailbox = joels_mailbox(&db).await;
    let stand_ins = StandIns::default();
    let listening = listen(lmtp(&db, &stand_ins)).await;
    let mut postfix = Postfix::connect(&listening).await;
    postfix
        .start(&["joel@example.com", "nobody@example.com"])
        .await;

    assert!(postfix.command("DATA").await.starts_with("354"));
    postfix
        .send("From: ada@example.org\r\nSubject: Dots\r\n\r\n..leading dot\r\n.\r\n")
        .await;

    assert!(postfix.reply().await.starts_with("250 2.0.0"));
    assert!(postfix.reply().await.starts_with("550 5.1.1"));
    let hash: Vec<u8> = sqlx::query_scalar("SELECT raw_hash FROM messages WHERE mailbox_id = $1")
        .bind(mailbox)
        .fetch_one(&db)
        .await
        .unwrap();
    let unstuffed = b"From: ada@example.org\r\nSubject: Dots\r\n\r\n.leading dot\r\n";
    assert_eq!(hash, storage::hash(unstuffed));
    assert!(postfix.command("QUIT").await.starts_with("221"));
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn pipelined_commands_are_answered_in_order(db: PgPool) {
    joels_mailbox(&db).await;
    let stand_ins = StandIns::default();
    let listening = listen(lmtp(&db, &stand_ins)).await;
    let mut postfix = Postfix::connect(&listening).await;
    assert!(
        postfix
            .command("LHLO mx.posthouse.test")
            .await
            .contains("PIPELINING")
    );

    postfix
        .send("MAIL FROM:<ada@example.org>\r\nRCPT TO:<joel@example.com>\r\nDATA\r\n")
        .await;

    assert!(postfix.reply().await.starts_with("250"));
    assert!(postfix.reply().await.starts_with("250"));
    assert!(postfix.reply().await.starts_with("354"));
    postfix.send(&format!("{MESSAGE}.\r\n")).await;
    assert!(postfix.reply().await.starts_with("250 2.0.0"));
    postfix.send("RSET\r\nNOOP\r\nQUIT\r\n").await;
    assert!(postfix.reply().await.starts_with("250"));
    assert!(postfix.reply().await.starts_with("250"));
    assert!(postfix.reply().await.starts_with("221"));
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_message_over_the_size_limit_is_refused(db: PgPool) {
    joels_mailbox(&db).await;
    let stand_ins = StandIns::default();
    let listening = listen(lmtp(&db, &stand_ins).max_size(1000)).await;
    let mut postfix = Postfix::connect(&listening).await;
    assert!(
        postfix
            .command("LHLO mx.posthouse.test")
            .await
            .contains("SIZE 1000")
    );

    let reply = postfix
        .command("MAIL FROM:<ada@example.org> SIZE=1001")
        .await;
    assert!(reply.starts_with("552 5.3.4"), "{reply}");

    postfix.start(&["joel@example.com"]).await;
    assert!(postfix.command("DATA").await.starts_with("354"));
    postfix
        .send(&format!(
            "Subject: Big\r\n\r\n{}\r\n.\r\n",
            "x".repeat(2000)
        ))
        .await;
    let reply = postfix.reply().await;
    assert!(reply.starts_with("552 5.3.4"), "{reply}");
    assert!(stand_ins.blobs.objects().is_empty());
    assert!(
        postfix.command("NOOP").await.starts_with("250"),
        "the connection goes on"
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_delivery_past_the_limit_at_once_is_told_to_try_later(db: PgPool) {
    joels_mailbox(&db).await;
    let stand_ins = StandIns::default();
    let listening = listen(lmtp(&db, &stand_ins).max_deliveries(1)).await;
    let mut first = Postfix::connect(&listening).await;
    let mut second = Postfix::connect(&listening).await;
    first.start(&["joel@example.com"]).await;
    second.start(&["joel@example.com"]).await;
    assert!(first.command("DATA").await.starts_with("354"));

    let reply = second.command("DATA").await;

    assert!(reply.starts_with("451"), "{reply}");
    first.send(&format!("{MESSAGE}.\r\n")).await;
    assert!(first.reply().await.starts_with("250"));
    assert!(
        second.command("DATA").await.starts_with("354"),
        "once the first is done"
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn commands_out_of_order_are_refused(db: PgPool) {
    let stand_ins = StandIns::default();
    let listening = listen(lmtp(&db, &stand_ins)).await;
    let mut postfix = Postfix::connect(&listening).await;

    assert!(
        postfix
            .command("MAIL FROM:<ada@example.org>")
            .await
            .starts_with("503")
    );
    assert!(
        postfix
            .command("LHLO mx.posthouse.test")
            .await
            .starts_with("250")
    );
    assert!(
        postfix
            .command("RCPT TO:<joel@example.com>")
            .await
            .starts_with("503")
    );
    assert!(
        postfix
            .command("MAIL FROM:<ada@example.org>")
            .await
            .starts_with("250")
    );
    assert!(postfix.command("DATA").await.starts_with("503"));
    assert!(postfix.command("EXPN staff").await.starts_with("500"));
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_message_at_postfixs_limit_still_fits_once_headers_are_added(db: PgPool) {
    let stand_ins = StandIns::default();
    let listening = listen(lmtp(&db, &stand_ins)).await;
    let mut postfix = Postfix::connect(&listening).await;
    assert!(
        postfix
            .command("LHLO mx.posthouse.test")
            .await
            .starts_with("250")
    );

    // Postfix's message_size_limit, plus the headers Postfix and Rspamd add.
    let reply = postfix
        .command(&format!(
            "MAIL FROM:<ada@example.org> SIZE={}",
            52_428_800 + 20_000
        ))
        .await;

    assert!(reply.starts_with("250"), "{reply}");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_quoted_local_part_holding_an_angle_bracket_is_read_whole(db: PgPool) {
    let mailbox = joels_mailbox(&db).await;
    let stand_ins = StandIns::default();
    let listening = listen(lmtp(&db, &stand_ins)).await;
    let mut postfix = Postfix::connect(&listening).await;
    postfix.start(&["\"joel+news>2026\"@example.com"]).await;

    assert!(postfix.command("DATA").await.starts_with("354"));
    postfix.send(&format!("{MESSAGE}.\r\n")).await;

    let reply = postfix.reply().await;
    assert!(reply.starts_with("250 2.0.0"), "{reply}");
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM messages WHERE mailbox_id = $1")
        .bind(mailbox)
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(count, 1);
}
