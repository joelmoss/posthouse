//! What the job queue logs. In a test binary of its own: logs are caught by
//! a subscriber set for this test's thread, and tracing can decide that no
//! one wants a log line if another test on a thread with no subscriber
//! reaches it at the same moment.

use posthouse_server::db::MIGRATOR;
use posthouse_server::jobs::{self, Job, Kinds, NewJob};
use serde_json::json;
use sqlx::{PgConnection, PgPool};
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

impl Logs {
    fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_dead_job_is_logged_as_an_error(db: PgPool) {
    let kinds = Kinds::default().add("fails", |_: &mut PgConnection, _: &Job| {
        Box::pin(async { Err("it went wrong".into()) })
    });
    let logs = Logs::default();
    let subscriber = tracing_subscriber::fmt()
        .with_writer({
            let logs = logs.clone();
            move || logs.clone()
        })
        .with_ansi(false)
        .finish();
    let _logging = tracing::subscriber::set_default(subscriber);
    let job = NewJob::new("fails").payload(json!({}));
    let mut conn = db.acquire().await.unwrap();
    let id = jobs::queue(&mut conn, job).await.unwrap().unwrap();
    drop(conn);
    sqlx::query("UPDATE jobs SET attempts = 7")
        .execute(&db)
        .await
        .unwrap();

    jobs::run_next(&db, &kinds).await.unwrap();

    let error = logs
        .text()
        .lines()
        .find(|line| line.contains("ERROR"))
        .map(str::to_owned)
        .expect("no error was logged");
    assert!(error.contains("dead"), "{error}");
    assert!(error.contains(&id.to_string()), "{error}");
    assert!(error.contains("it went wrong"), "{error}");
}
