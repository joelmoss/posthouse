//! What the job queue logs. In a test binary of its own: logs are caught by
//! a subscriber set for this test's thread, and tracing can decide that no
//! one wants a log line if another test on a thread with no subscriber
//! reaches it at the same moment.

mod common;

use bytes::Bytes;
use common::checks::StandIns;
use common::mail::{mailbox, workspace};
use posthouse_server::audit::Actor;
use posthouse_server::db::MIGRATOR;
use posthouse_server::jobs::{self, Job, Kinds, NewJob};
use posthouse_server::storage::{self, clean_up};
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

    /// Catches what this thread logs, at every level, while the guard lives.
    fn catch(&self) -> tracing::subscriber::DefaultGuard {
        let subscriber = tracing_subscriber::fmt()
            .with_writer({
                let logs = self.clone();
                move || logs.clone()
            })
            .with_ansi(false)
            .with_max_level(tracing::Level::TRACE)
            .finish();
        tracing::subscriber::set_default(subscriber)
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

/// A failure that will be retried is not a problem yet: only a dead job
/// is, so only that one is a warning or error, and reaches Sentry.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_failure_that_will_be_retried_is_logged_as_info(db: PgPool) {
    let kinds = Kinds::default().add("fails", |_: &mut PgConnection, _: &Job| {
        Box::pin(async { Err("it went wrong".into()) })
    });
    let logs = Logs::default();
    let _logging = logs.catch();
    let mut conn = db.acquire().await.unwrap();
    jobs::queue(&mut conn, NewJob::new("fails")).await.unwrap();
    drop(conn);

    jobs::run_next(&db, &kinds).await.unwrap();

    let retried = logs
        .text()
        .lines()
        .find(|line| line.contains("will be tried again"))
        .map(str::to_owned)
        .expect("the failure wasn't logged");
    assert!(retried.contains(" INFO "), "{retried}");
}

/// While the database is out of reach every look for work fails. That is
/// logged once, not every second, so an outage doesn't fill Sentry.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_worker_that_cant_take_jobs_says_so_once(db: PgPool) {
    let logs = Logs::default();
    let _logging = logs.catch();
    db.close().await;
    let (_stop, stopping) = tokio::sync::watch::channel(false);

    let worked = tokio::time::timeout(
        std::time::Duration::from_millis(2500),
        jobs::work(db, Arc::new(Kinds::default()), stopping),
    )
    .await;

    assert!(worked.is_err(), "the worker stopped");
    let text = logs.text();
    let said = text
        .lines()
        .filter(|line| line.contains("ERROR") && line.contains("couldn't take a job"))
        .count();
    assert_eq!(said, 1, "{text}");
}

/// How many, and nothing of which: not when it works, nor when the object storage names one.
#[sqlx::test(migrator = "MIGRATOR")]
async fn removing_stored_messages_logs_only_how_many(db: PgPool) {
    let stand_ins = StandIns::default();
    let storage = stand_ins.storage();
    let workspace = workspace(&db, "Moss household").await;
    let mailbox = mailbox(&db, workspace).await;
    let actor = Actor::Operator("test".into());
    let key = storage.key_for_delivery(&db, &actor, workspace).await;
    let key = key.unwrap();
    let mut secrets = vec![workspace.to_string(), mailbox.to_string()];
    for raw in [&b"Subject: One\r\n\r\n"[..], b"Subject: Two\r\n\r\n"] {
        let raw = Bytes::from_static(raw);
        let hash = storage.store(&db, &key, mailbox, raw).await;
        let hash = hash.unwrap().unwrap();
        let name = key.object_name(&hash);
        secrets.push(name.rsplit('/').next().unwrap().to_owned());
        secrets.push(storage::hex(&hash));
    }
    sqlx::query("UPDATE uploads SET held_at = now() - interval '2 days'")
        .execute(&db)
        .await
        .unwrap();
    let kinds = clean_up::kinds(Kinds::default(), &db, &storage);
    let mut conn = db.acquire().await.unwrap();
    let logs = Logs::default();
    let _logging = logs.catch();
    let mut run = async || {
        jobs::queue(&mut conn, NewJob::new(clean_up::JOB))
            .await
            .unwrap();
        jobs::run_next(&db, &kinds).await.unwrap()
    };

    stand_ins.blobs.refuse_deletes(true);
    run().await;
    assert!(logs.text().contains("(a stored message)"));
    stand_ins.blobs.refuse_deletes(false);
    for sql in [
        "UPDATE raw_removals SET began_at = now() - interval '1 hour'",
        "UPDATE jobs SET run_at = now() + interval '1 day'",
    ] {
        sqlx::query(sql).execute(&db).await.unwrap();
    }
    run().await;

    let text = logs.text();
    let removed: Vec<&str> = text
        .lines()
        .filter(|line| line.contains("removed stored messages"))
        .collect();
    assert_eq!(removed.len(), 1, "{removed:?}");
    assert!(removed[0].contains("removed=2"), "{}", removed[0]);
    for secret in secrets {
        assert!(!text.contains(&secret), "{secret} was logged");
    }
}
