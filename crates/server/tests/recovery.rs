//! Bringing deleted mail back (docs/deleted-mail.md): `missing-raw`, and the
//! SQL in `infra/recovery/` that copies one Message from a restored database
//! to the live one.

mod common;

use axum::Router;
use bytes::Bytes;
use common::checks::StandIns;
use common::mail::*;
use common::*;
use posthouse_server::audit::Actor;
use posthouse_server::db::MIGRATOR;
use posthouse_server::ingest::{Ingest, Outcome};
use posthouse_server::master_key::LOCAL_MASTER_KEY;
use serde_json::{Value, json};
use sqlx::{AssertSqlSafe, PgConnection, PgPool};
use std::process::Command;
use uuid::Uuid;

const COPY: &str = include_str!("../../../infra/recovery/copy-message.sql");
const PASTE: &str = include_str!("../../../infra/recovery/paste-message.sql");

/// What copy-message.sql prints, a statement each, with these settings.
async fn copy(db: &PgPool, settings: &[(&str, Uuid)]) -> sqlx::Result<Vec<String>> {
    let mut conn = db.acquire().await.unwrap().detach();
    for (name, value) in settings {
        sqlx::query("SELECT set_config($1, $2, false)")
            .bind(name)
            .bind(value.to_string())
            .execute(&mut conn)
            .await?;
    }
    sqlx::query_scalar(COPY).fetch_all(&mut conn).await
}

/// The one statement copy-message.sql prints for the Mailbox's Message.
async fn copied(db: &PgPool, mailbox: Uuid, message: Uuid) -> String {
    let settings = [
        ("posthouse.mailbox", mailbox),
        ("posthouse.message", message),
    ];
    let mut statements = copy(db, &settings).await.unwrap();
    assert_eq!(statements.len(), 1, "one Message is copied");
    statements.remove(0)
}

/// Runs paste-message.sql after what copy-message.sql printed, in a session
/// of its own.
async fn paste(db: &PgPool, copied: &str) -> sqlx::Result<()> {
    let mut conn: PgConnection = db.acquire().await.unwrap().detach();
    sqlx::raw_sql(AssertSqlSafe(format!("{copied}\n{PASTE}")))
        .execute(&mut conn)
        .await?;
    Ok(())
}

async fn changes(app: &Router, token: &str, mailbox: Uuid, since: i64) -> Value {
    let path = format!("/v1/mailboxes/{mailbox}/changes?since={since}");
    get_signed_in(app, &path, token).await.body
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_message_copied_from_a_backup_comes_back_to_every_device(db: PgPool) {
    let (app, joel, token) = signed_in_user(&db).await;
    let mailbox = own_mailbox(&db, joel).await;
    let work = label(&db, mailbox, "Work", None).await;
    let trash = label(&db, mailbox, "Trash", Some("trash")).await;
    // Quotes and backslashes, which must cross from one database to the other.
    let subject = r#"It's a "test" \n"#;
    let old = message(
        &db,
        mailbox,
        subject,
        "2026-12-01T09:00:00Z",
        &[work, trash],
    )
    .await;
    sqlx::query(
        "INSERT INTO message_references SELECT mailbox_id, id, sha256('parent') FROM messages",
    )
    .execute(&db)
    .await
    .unwrap();
    let before = changes(&app, &token, mailbox, 0).await;
    let copied = copied(&db, mailbox, old).await;
    delete_message(&db, mailbox, old).await;
    sqlx::query("DELETE FROM threads")
        .execute(&db)
        .await
        .unwrap();
    let deleted = changes(&app, &token, mailbox, 0).await["version"]
        .as_i64()
        .unwrap();

    paste(&db, &copied).await.unwrap();

    let after = changes(&app, &token, mailbox, deleted).await;
    assert_eq!(after["version"], deleted + 1);
    let mut expected = before["messages"][0].clone();
    let back = &after["messages"][0];
    assert_ne!(back["id"], expected["id"], "the old ID stays deleted");
    expected["id"] = back["id"].clone();
    expected["version"] = json!(deleted + 1);
    expected["labels"] = json!([work]);
    assert_eq!(*back, expected);
    let references: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM message_references r JOIN messages m ON m.id = r.message_id
         WHERE r.referenced = sha256('parent')",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(references, 1);

    let again = paste(&db, &copied).await.unwrap_err().to_string();
    assert!(again.contains("already holds this Message"), "{again}");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_message_with_no_label_left_comes_back_to_the_inbox(db: PgPool) {
    let (app, joel, token) = signed_in_user(&db).await;
    let mailbox = own_mailbox(&db, joel).await;
    let inbox = label(&db, mailbox, "Inbox", Some("inbox")).await;
    let trash = label(&db, mailbox, "Trash", Some("trash")).await;
    let old = message(&db, mailbox, "Lunch", "2026-12-01T09:00:00Z", &[trash]).await;
    let copied = copied(&db, mailbox, old).await;
    delete_message(&db, mailbox, old).await;

    paste(&db, &copied).await.unwrap();

    let after = changes(&app, &token, mailbox, 0).await;
    assert_eq!(after["messages"][0]["labels"], json!([inbox]));
}

/// Messages are keyed by their Mailbox and ID (docs/adr/0012), so another
/// Mailbox can hold the same ID.
#[sqlx::test(migrator = "MIGRATOR")]
async fn only_the_named_mailboxs_message_is_copied(db: PgPool) {
    let (app, joel, token) = signed_in_user(&db).await;
    let other = own_mailbox(&db, joel).await;
    let mailbox = own_mailbox(&db, joel).await;
    for mailbox in [other, mailbox] {
        label(&db, mailbox, "Inbox", Some("inbox")).await;
    }
    let id = message(&db, other, "Theirs", "2026-12-01T09:00:00Z", &[]).await;
    let ours = message(&db, mailbox, "Ours", "2026-12-01T09:00:00Z", &[]).await;
    sqlx::query("UPDATE messages SET id = $1 WHERE id = $2")
        .bind(id)
        .bind(ours)
        .execute(&db)
        .await
        .unwrap();
    let untouched = changes(&app, &token, other, 0).await;

    let copied = copied(&db, mailbox, id).await;
    delete_message(&db, mailbox, id).await;
    paste(&db, &copied).await.unwrap();

    let back = changes(&app, &token, mailbox, 0).await;
    assert_eq!(back["messages"].as_array().unwrap().len(), 1);
    assert_eq!(back["messages"][0]["subject"], "Ours");
    assert_eq!(changes(&app, &token, other, 0).await, untouched);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn copying_needs_both_the_mailbox_and_the_message(db: PgPool) {
    for (given, missing) in [
        ("posthouse.message", "posthouse.mailbox"),
        ("posthouse.mailbox", "posthouse.message"),
    ] {
        let error = copy(&db, &[(given, Uuid::nil())]).await.unwrap_err();
        assert!(error.to_string().contains(missing), "{error}");
    }
}

/// A Mailbox that takes mail for joel@example.com, with its Inbox and Junk.
async fn receiving(db: &PgPool) -> Uuid {
    let workspace = workspace(db, "Moss household").await;
    let mailbox = mailbox(db, workspace).await;
    primary_address(db, workspace, mailbox, "joel@example.com").await;
    sqlx::query("UPDATE domains SET stage = 'verified', dbl_clean_at = now()")
        .execute(&mut setup(db).await)
        .await
        .unwrap();
    label(db, mailbox, "Inbox", Some("inbox")).await;
    label(db, mailbox, "Junk", Some("junk")).await;
    mailbox
}

/// Delivers a message with this Message-ID that refers to these, as Postfix
/// would, and returns its Message's ID.
async fn arrives(db: &PgPool, id: &str, subject: &str, references: &[&str], junk: bool) -> Uuid {
    let action = if junk { "add header" } else { "no action" };
    let raw = format!(
        "Received: from mail.example.org (mail.example.org [192.0.2.1])\r\n\
         \tby mx.posthouse.test (Postfix) with ESMTP id 17B40C6D19\r\n\
         \tfor <joel@example.com>; Fri, 04 Dec 2026 19:26:09 +0000 (UTC)\r\n\
         From: ada@example.org\r\nTo: joel@example.com\r\nSubject: {subject}\r\n\
         Message-ID: {id}\r\nReferences: {}\r\n\
         X-Rspamd-Action: {action}\r\n\
         X-Spamd-Result: default: False [0.40 / 15.00];\r\n\r\n{id}\r\n",
        references.join(" ")
    );
    let outcomes = Ingest::new(db.clone(), StandIns::default().storage())
        .deliver(raw.into(), &["joel@example.com".to_owned()])
        .await;
    assert_eq!(outcomes, [Outcome::Delivered]);
    sqlx::query_scalar("SELECT id FROM messages WHERE message_id_header = $1")
        .bind(id)
        .fetch_one(db)
        .await
        .unwrap()
}

/// The Thread and version of the Message with this Message-ID.
async fn threaded(db: &PgPool, id: &str) -> (Uuid, i64) {
    sqlx::query_as("SELECT thread_id, version FROM messages WHERE message_id_header = $1")
        .bind(id)
        .fetch_one(db)
        .await
        .unwrap()
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_message_joins_a_reply_that_arrived_while_it_was_gone(db: PgPool) {
    let mailbox = receiving(&db).await;
    let lunch = arrives(&db, "<lunch@x>", "Lunch", &[], false).await;
    let copied = copied(&db, mailbox, lunch).await;
    delete_message(&db, mailbox, lunch).await;
    arrives(&db, "<reply@x>", "Re: Lunch", &["<lunch@x>"], false).await;
    let reply = threaded(&db, "<reply@x>").await;

    paste(&db, &copied).await.unwrap();

    let back = threaded(&db, "<lunch@x>").await;
    assert_eq!(back, (reply.0, version(&db, mailbox).await));
    assert_eq!(threaded(&db, "<reply@x>").await, reply, "the reply stays");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_message_merges_the_threads_it_links_into_the_earliest(db: PgPool) {
    let mailbox = receiving(&db).await;
    let parent = arrives(&db, "<parent@x>", "Lunch", &[], false).await;
    let lunch = arrives(&db, "<lunch@x>", "Re: Lunch", &["<parent@x>"], false).await;
    let copied = copied(&db, mailbox, lunch).await;
    delete_message(&db, mailbox, lunch).await;
    delete_message(&db, mailbox, parent).await;
    // Two replies to it, neither of which names the other, and two that link to
    // it but aren't its conversation: another subject, and Junk.
    arrives(&db, "<one@x>", "Re: Lunch", &["<lunch@x>"], false).await;
    arrives(&db, "<two@x>", "Re: Lunch", &["<lunch@x>"], false).await;
    arrives(&db, "<other@x>", "Dinner", &["<lunch@x>"], false).await;
    arrives(&db, "<junk@x>", "Re: Lunch", &["<lunch@x>"], true).await;
    let one = threaded(&db, "<one@x>").await;
    let two = threaded(&db, "<two@x>").await;
    let other = threaded(&db, "<other@x>").await;
    let junk = threaded(&db, "<junk@x>").await;
    assert_ne!(one.0, two.0);

    paste(&db, &copied).await.unwrap();

    let written = (one.0, version(&db, mailbox).await);
    assert_eq!(threaded(&db, "<lunch@x>").await, written);
    assert_eq!(threaded(&db, "<two@x>").await, written, "moved, and synced");
    assert_eq!(threaded(&db, "<one@x>").await, one);
    assert_eq!(threaded(&db, "<other@x>").await, other);
    assert_eq!(threaded(&db, "<junk@x>").await, junk);
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM threads WHERE id = $1")
        .bind(two.0)
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(left, 0, "the merged Thread goes");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn junk_comes_back_to_a_thread_of_its_own(db: PgPool) {
    let mailbox = receiving(&db).await;
    arrives(&db, "<lunch@x>", "Lunch", &[], false).await;
    let spam = arrives(&db, "<spam@x>", "Re: Lunch", &["<lunch@x>"], true).await;
    let lunch = threaded(&db, "<lunch@x>").await;
    let old = threaded(&db, "<spam@x>").await.0;
    let copied = copied(&db, mailbox, spam).await;
    delete_message(&db, mailbox, spam).await;
    sqlx::query("DELETE FROM threads WHERE id = $1")
        .bind(old)
        .execute(&db)
        .await
        .unwrap();

    paste(&db, &copied).await.unwrap();

    assert_eq!(threaded(&db, "<spam@x>").await.0, old);
    assert_eq!(threaded(&db, "<lunch@x>").await, lunch);
    let junk: bool = sqlx::query_scalar("SELECT junk FROM threads WHERE id = $1")
        .bind(old)
        .fetch_one(&db)
        .await
        .unwrap();
    assert!(junk, "nothing later joins it");
}

/// The command itself, against an object storage that holds nothing.
#[sqlx::test(migrator = "MIGRATOR")]
async fn missing_raw_prints_only_the_names_of_missing_objects(db: PgPool) {
    let stand_ins = StandIns::default();
    let storage = stand_ins.storage();
    let workspace = workspace(&db, "Moss household").await;
    let mailbox = mailbox(&db, workspace).await;
    let key = storage
        .key_for_delivery(&db, &Actor::Operator("test".into()), workspace)
        .await
        .unwrap();
    let hash = storage
        .store(
            &db,
            &key,
            mailbox,
            Bytes::from_static(b"Subject: One\r\n\r\n"),
        )
        .await
        .unwrap()
        .unwrap();
    message(&db, mailbox, "One", "2026-12-01T09:00:00Z", &[]).await;
    sqlx::query("UPDATE messages SET raw_hash = $1")
        .bind(&hash[..])
        .execute(&db)
        .await
        .unwrap();
    let empty = Router::new().fallback(|| async {
        r#"<?xml version="1.0" encoding="UTF-8"?>
<ListBucketResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/"><Name>mail</Name><Prefix></Prefix><KeyCount>0</KeyCount><MaxKeys>1000</MaxKeys><IsTruncated>false</IsTruncated></ListBucketResult>"#
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, empty).await });
    let name: String = sqlx::query_scalar("SELECT current_database()")
        .fetch_one(&db)
        .await
        .unwrap();
    let mut url = url::Url::parse(&std::env::var("DATABASE_URL").unwrap()).unwrap();
    url.set_path(&name);

    let mut command = Command::new(env!("CARGO_BIN_EXE_posthouse-server"));
    command
        .arg("missing-raw")
        .env("DATABASE_URL", url.as_str())
        .env("POSTHOUSE_DBL_SERVER", "127.0.0.1:5354")
        .env("POSTHOUSE_DKIM_PUBLISH", "log")
        .env("POSTHOUSE_MASTER_KEY", LOCAL_MASTER_KEY)
        .env("POSTHOUSE_S3_ENDPOINT", endpoint)
        .env("POSTHOUSE_S3_REGION", "us-east-1")
        .env("POSTHOUSE_S3_BUCKET", "mail")
        .env("POSTHOUSE_S3_ACCESS_KEY", "key")
        .env("POSTHOUSE_S3_SECRET_KEY", "secret")
        .env("POSTHOUSE_INITIAL_DAILY_LIMIT", "1")
        .env("POSTHOUSE_DAILY_LIMIT", "2");
    let ran = tokio::task::spawn_blocking(move || command.output())
        .await
        .unwrap()
        .unwrap();

    let logs = String::from_utf8_lossy(&ran.stderr);
    assert!(ran.status.success(), "{logs}");
    let printed = String::from_utf8(ran.stdout).unwrap();
    assert_eq!(printed, format!("{}\n", key.object_name(&hash)));
}
