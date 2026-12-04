//! What a request logs. In a test binary of its own: logs are caught by a
//! subscriber set for this test's thread, and tracing can decide that no
//! one wants a log line if another test on a thread with no subscriber
//! reaches it at the same moment.

mod common;

use axum::body::Body;
use common::*;
use posthouse_server::db::MIGRATOR;
use sqlx::PgPool;
use std::sync::Arc;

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

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_download_logs_its_route_not_the_hash_it_names(db: PgPool) {
    let logs = Logs::default();
    let subscriber = tracing_subscriber::fmt()
        .with_writer({
            let logs = logs.clone();
            move || logs.clone()
        })
        .with_ansi(false)
        .finish();
    let _logging = tracing::subscriber::set_default(subscriber);
    let app = app(db);
    let hash = "ab".repeat(32);
    let path = format!("/v1/mailboxes/{}/raw/{hash}", uuid::Uuid::now_v7());

    send(&app, request("GET", &path).body(Body::empty()).unwrap()).await;

    let text = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
    assert!(
        text.contains("/v1/mailboxes/{mailbox_id}/raw/{hash}"),
        "{text}"
    );
    assert!(!text.contains(&hash), "{text}");
}
