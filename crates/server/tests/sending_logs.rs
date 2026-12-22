//! What sending logs: never an address, a subject or anything a message says.
//! In a test binary of its own, as the job queue's log tests are.

mod common;

use common::checks::StandIns;
use common::mail::{label, mailbox, primary_address, workspace};
use common::postfix::Postfix;
use common::setup;
use posthouse_server::audit::Actor;
use posthouse_server::db::MIGRATOR;
use posthouse_server::jobs::{self, Kinds};
use posthouse_server::{deliver, sending};
use sqlx::PgPool;
use std::sync::{Arc, Mutex};

#[derive(Clone, Default)]
struct Logs(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Logs {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn logs_hold_no_address_subject_or_content(db: PgPool) {
    let workspace = workspace(&db, "Moss household").await;
    let mailbox = mailbox(&db, workspace).await;
    primary_address(&db, workspace, mailbox, "joel@example.com").await;
    label(&db, mailbox, "Sent", Some("sent")).await;
    sqlx::query("UPDATE domains SET stage = 'sending_ready', dbl_clean_at = now()")
        .execute(&mut setup(&db).await)
        .await
        .unwrap();
    sending::allow(&db, workspace, "tests").await.unwrap();
    let (postfix, storage) = (Postfix::start().await, StandIns::default().storage());
    let kinds = deliver::kinds(Kinds::default(), &db, &storage, &postfix.outbound);

    let logs = Logs::default();
    let subscriber = tracing_subscriber::fmt()
        .with_writer({
            let logs = logs.clone();
            move || logs.clone()
        })
        .with_ansi(false)
        .finish();
    let _logging = tracing::subscriber::set_default(subscriber);
    let raw = "From: joel@example.com\r\nTo: ann@example.org\r\n\
               Subject: Zebra\r\nMessage-ID: <giraffe@example.com>\r\n\r\nElephant\r\n";
    let actor = Actor::Operator("tests".into());
    deliver::send(&db, &storage, &actor, "joel@example.com", raw.into())
        .await
        .unwrap();
    // Refused, then dead, then handed over.
    postfix.refuse(Some("ann@example.org"));
    jobs::run_next(&db, &kinds).await.unwrap();
    sqlx::query("UPDATE jobs SET run_at = now(), attempts = 7")
        .execute(&db)
        .await
        .unwrap();
    jobs::run_next(&db, &kinds).await.unwrap();
    postfix.refuse(None);
    deliver::send(&db, &storage, &actor, "joel@example.com", raw.into())
        .await
        .unwrap();
    jobs::run_next(&db, &kinds).await.unwrap();

    let text = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
    for said in ["a Delivery is waiting", "550 5.1.1", "dead", "handed over"] {
        assert!(text.contains(said), "{said}: {text}");
    }
    for secret in ["@", "example", "Zebra", "giraffe", "Elephant"] {
        assert!(!text.contains(secret), "{secret}: {text}");
    }
}
