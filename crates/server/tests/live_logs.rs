//! What the Nudge listener logs. In a test binary of its own: logs are caught
//! by a subscriber set for this test's thread, and tracing can decide that no
//! one wants a log line if another test on a thread with no subscriber
//! reaches it at the same moment.

mod common;

use common::live::{self, *};
use common::mail::*;
use common::*;
use posthouse_server::db::MIGRATOR;
use sqlx::PgPool;
use std::sync::Arc;
use std::time::Duration;

/// Everything logged while it lives, as text.
#[derive(Clone, Default)]
struct Logs(Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for Logs {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Logs {
    /// The lines that say the listener is back.
    fn again(&self) -> Vec<String> {
        let text = String::from_utf8(self.0.lock().unwrap().clone()).unwrap();
        let again = text
            .lines()
            .filter(|line| line.contains("hearing nudges again"));
        again.map(str::to_owned).collect()
    }
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn hearing_nudges_again_is_logged_once_and_only_after_a_loss(db: PgPool) {
    let logs = Logs::default();
    let subscriber = tracing_subscriber::fmt()
        .with_writer({
            let logs = logs.clone();
            move || logs.clone()
        })
        .with_ansi(false)
        .finish();
    let _logging = tracing::subscriber::set_default(subscriber);
    let (_, joel, token) = signed_in_user(&db).await;
    let joels = own_mailbox(&db, joel).await;
    let server = server(&db).await;
    let mut socket = connect(&server, &token).await;
    assert_eq!(logs.again(), [""; 0], "as it starts");

    sqlx::query(
        "SELECT pg_terminate_backend(pid) FROM pg_stat_activity
         WHERE datname = current_database() AND query LIKE 'LISTEN%'",
    )
    .execute(&db)
    .await
    .unwrap();
    assert_eq!(close_code(&mut socket).await, 1012);
    for _ in 0..500 {
        if !logs.again().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let token = live::sign_in(&server, ADDRESS).await;
    let mut socket = connect(&server, &token).await;
    label(&db, joels, "Inbox", Some("inbox")).await;
    assert_eq!(next_nudge(&mut socket).await["version"], 1);
    drop(server);
    assert_eq!(close_code(&mut socket).await, 1001);
    let again = logs.again();
    assert_eq!(again.len(), 1, "{again:?}");
    assert!(again[0].contains(" INFO "), "{again:?}");
    assert!(again[0].contains("down_for="), "{again:?}");
}
