//! The job queue: the Scheduler from the architecture (docs/build-plan.md,
//! step 6). Jobs wait in the `jobs` table until they are due, and workers
//! in this binary run them.
//!
//! A worker claims a job with `FOR UPDATE SKIP LOCKED` and runs it inside
//! that same transaction, acting as `job: <kind> <id>` (docs/adr/0017). A
//! finished job deletes its own row before it does anything else, so a
//! follow-up it queues may reuse its key. A crash releases the job to run
//! again, and a failed job's writes roll back.

use futures_util::FutureExt;
use serde_json::Value;
use sqlx::{PgConnection, PgPool};
use std::any::Any;
use std::collections::HashMap;
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;
use tokio::task::JoinSet;
use uuid::Uuid;

use crate::audit::{self, Actor};

/// What a job is given to run.
#[derive(Clone, Debug)]
pub struct Job {
    pub id: Uuid,
    pub kind: String,
    pub payload: Value,
    /// Its failed tries before this one.
    pub attempts: i32,
}

impl Job {
    /// Who the job acts as, in the audit trail.
    pub fn actor(&self) -> Actor {
        Actor::Job {
            kind: self.kind.clone(),
            id: self.id,
        }
    }
}

/// A job to queue.
#[derive(Clone, Debug)]
pub struct NewJob {
    kind: &'static str,
    payload: Value,
    key: Option<String>,
    after: Duration,
}

impl NewJob {
    /// A job of this kind, due now, with an empty payload and no key.
    pub fn new(kind: &'static str) -> Self {
        check_kind(kind);
        Self {
            kind,
            payload: Value::Object(Default::default()),
            key: None,
            after: Duration::ZERO,
        }
    }

    pub fn payload(mut self, payload: Value) -> Self {
        self.payload = payload;
        self
    }

    /// Queueing it does nothing while a job with this key is pending.
    pub fn key(mut self, key: impl Into<String>) -> Self {
        self.key = Some(key.into());
        self
    }

    /// Due this long from now.
    pub fn after(mut self, wait: Duration) -> Self {
        self.after = wait;
        self
    }
}

/// Panics unless the kind is a name the audit trail can record a job's
/// actor by, and the jobs table accepts: a to z, `_` and `-`. A bad name is
/// a mistake in the code, caught by any test that queues it.
fn check_kind(kind: &str) {
    assert!(
        !kind.is_empty()
            && kind
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b == b'_' || b == b'-'),
        "a job's kind may use only a to z, _ and -, not {kind:?}"
    );
}

/// Queues a job, on the caller's connection, so it is queued with the rest
/// of their transaction. Returns its ID, or nothing when a job with its key
/// is already pending.
///
/// While a job with the same key is running, this waits for it to finish:
/// its row is deleted but not yet committed. So a transaction that queues a
/// keyed job does so before it locks any row that job locks, such as its
/// Domain, or the two can deadlock.
pub async fn queue(conn: &mut PgConnection, job: NewJob) -> sqlx::Result<Option<Uuid>> {
    sqlx::query_scalar!(
        "INSERT INTO jobs (kind, payload, key, run_at)
         VALUES ($1, $2, $3, now() + make_interval(secs => $4))
         ON CONFLICT (key) WHERE dead_at IS NULL DO NOTHING
         RETURNING id",
        job.kind,
        job.payload,
        job.key,
        job.after.as_secs_f64()
    )
    .fetch_optional(conn)
    .await
}

/// Why a job failed.
pub type Error = Box<dyn std::error::Error + Send + Sync>;

/// A boxed future, borrowing the job and its transaction.
pub type Running<'a> = Pin<Box<dyn Future<Output = Result<(), Error>> + Send + 'a>>;

type Run = Arc<dyn for<'a> Fn(&'a mut PgConnection, &'a Job) -> Running<'a> + Send + Sync>;

/// The kinds of job the workers can run, how to run each, and how long a
/// job may take.
#[derive(Clone)]
pub struct Kinds {
    runs: HashMap<&'static str, Run>,
    time_limit: Duration,
}

/// The longest a job may run before it counts as failed. Each job should
/// limit its own slow calls well within this: it is a backstop, so a stuck
/// job can't hold its connection and its key, or hold up a shutdown, for
/// ever.
const TIME_LIMIT: Duration = Duration::from_secs(5 * 60);

impl Default for Kinds {
    fn default() -> Self {
        Self {
            runs: HashMap::new(),
            time_limit: TIME_LIMIT,
        }
    }
}

impl Kinds {
    /// Adds a kind. `run` gets the transaction that claimed the job, already
    /// acting as it, and the job.
    pub fn add<F>(mut self, kind: &'static str, run: F) -> Self
    where
        F: for<'a> Fn(&'a mut PgConnection, &'a Job) -> Running<'a> + Send + Sync + 'static,
    {
        check_kind(kind);
        self.runs.insert(kind, Arc::new(run));
        self
    }

    /// How long a job may run before it counts as failed, in place of the
    /// usual 5 minutes.
    pub fn time_limit(mut self, limit: Duration) -> Self {
        self.time_limit = limit;
        self
    }
}

/// How many failed tries make a job dead.
pub const MAX_ATTEMPTS: i32 = 8;

/// How long a job waits to run again after its first failure: a minute.
/// Each wait after that is twice the last, up to an hour.
const FIRST_WAIT_SECS: i32 = 60;
/// The longest wait: an hour.
const LONGEST_WAIT_SECS: i32 = 60 * 60;

/// How long dead jobs are kept, for someone to see why they failed.
const DEAD_DAYS: i32 = 30;

/// Deletes the jobs that died more than 30 days ago, for the clean-up.
pub async fn delete_dead(db: &PgPool) -> sqlx::Result<()> {
    sqlx::query!(
        "DELETE FROM jobs WHERE dead_at < now() - make_interval(days => $1)",
        DEAD_DAYS
    )
    .execute(db)
    .await?;
    Ok(())
}

/// Every kind of job the server runs. None yet: the domain checks add the
/// first (docs/build-plan.md, step 6).
pub fn every_kind() -> Kinds {
    Kinds::default()
}

/// What [`run_next`] did with the job it took.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Ran {
    /// It finished, and its row is gone.
    Finished(Uuid),
    /// It failed, for the `attempts`th time, and is dead if it has failed
    /// too often.
    Failed { id: Uuid, attempts: i32, dead: bool },
}

/// Takes the next due job no other worker holds, and runs it. Returns
/// nothing when no job is due.
pub async fn run_next(db: &PgPool, kinds: &Kinds) -> sqlx::Result<Option<Ran>> {
    let mut tx = db.begin().await?;
    let claimed = sqlx::query_as!(
        Job,
        "SELECT id, kind, payload, attempts FROM jobs
         WHERE dead_at IS NULL AND run_at <= now()
         ORDER BY run_at
         LIMIT 1
         FOR UPDATE SKIP LOCKED"
    )
    .fetch_optional(&mut *tx)
    .await?;
    let Some(job) = claimed else {
        return Ok(None);
    };
    audit::act(&mut tx, &job.actor().into()).await?;
    // First, so a follow-up the job queues may take its key.
    sqlx::query!("DELETE FROM jobs WHERE id = $1", job.id)
        .execute(&mut *tx)
        .await?;
    let error = match kinds.run(&mut tx, &job).await {
        Ok(()) => match still_open(&mut tx).await {
            // Postgres answers a commit of an aborted transaction by rolling
            // it back, without an error, so this is checked first.
            Err(error) => {
                let _ = tx.rollback().await;
                format!("the job's transaction was aborted: {error}")
            }
            Ok(()) => match tx.commit().await {
                Ok(()) => return Ok(Some(Ran::Finished(job.id))),
                Err(error) => error.to_string(),
            },
        },
        Err(error) => {
            // The job's writes, and the deletion of its row, roll back. A
            // rollback that fails leaves the connection to drop, which rolls
            // back too.
            let _ = tx.rollback().await;
            error.to_string()
        }
    };
    record_failure(db, &job, &error).await.map(Some)
}

/// Fails if an error has aborted the transaction, such as one a job
/// ignored.
async fn still_open(conn: &mut PgConnection) -> sqlx::Result<()> {
    sqlx::query!("SELECT 1 AS open").fetch_one(conn).await?;
    Ok(())
}

/// The longest error kept, in characters.
const ERROR_LENGTH: usize = 2000;

/// An error as `last_error` can hold it: no NUL, which Postgres text can't
/// store, and at most 2000 characters.
fn recordable(error: &str) -> String {
    let error = error.replace('\0', "\\0");
    if error.chars().count() <= ERROR_LENGTH {
        return error;
    }
    let mut short: String = error.chars().take(ERROR_LENGTH - 1).collect();
    short.push('…');
    short
}

/// Records a failed try, in a transaction of its own since the job's rolled
/// back, and when to try again. Only the try that claimed the job at
/// `job.attempts` counts, should another worker have taken it since.
async fn record_failure(db: &PgPool, job: &Job, error: &str) -> sqlx::Result<Ran> {
    let error = &recordable(error);
    let recorded = sqlx::query!(
        r#"UPDATE jobs SET
               attempts = attempts + 1,
               last_error = $3,
               run_at = now() + make_interval(secs => least($4 << attempts, $5)),
               dead_at = CASE WHEN attempts + 1 >= $6 THEN now() END
           WHERE id = $1 AND attempts = $2
           RETURNING attempts, dead_at IS NOT NULL AS "dead!""#,
        job.id,
        job.attempts,
        error,
        FIRST_WAIT_SECS,
        LONGEST_WAIT_SECS,
        MAX_ATTEMPTS
    )
    .fetch_optional(db)
    .await?;
    let (id, kind) = (job.id, &job.kind);
    let Some(row) = recorded else {
        // Another worker took the job after this try rolled back, and has
        // recorded its own try since, or finished the job. This try isn't
        // counted, so the job gets one more.
        tracing::warn!(%id, kind, error, "a job failed, and another worker has taken it since");
        return Ok(Ran::Failed {
            id,
            attempts: job.attempts + 1,
            dead: false,
        });
    };
    let (attempts, dead) = (row.attempts, row.dead);
    if dead {
        tracing::error!(%id, kind, attempts, error, "a job failed too often and is dead");
    } else {
        tracing::warn!(%id, kind, attempts, error, "a job failed, and will be tried again");
    }
    Ok(Ran::Failed { id, attempts, dead })
}

impl Kinds {
    /// Runs the job as its kind says. A kind that doesn't exist, a job that
    /// panics, and one that runs past the time limit fail like any other.
    async fn run(&self, conn: &mut PgConnection, job: &Job) -> Result<(), Error> {
        let Some(run) = self.runs.get(job.kind.as_str()) else {
            return Err(format!("no kind of job called {}", job.kind).into());
        };
        // Stopping the job here doesn't stop a statement it left running in
        // Postgres, which its rollback would wait for. Holding each
        // statement to the same limit stops that one within the limit too.
        sqlx::query!(
            "SELECT set_config('statement_timeout', $1, true) AS limit",
            self.time_limit.as_millis().to_string()
        )
        .fetch_one(&mut *conn)
        .await?;
        // Called inside the block, so a panic before the kind's own future
        // starts is caught too.
        let running = AssertUnwindSafe(async { run(conn, job).await }).catch_unwind();
        match tokio::time::timeout(self.time_limit, running).await {
            Ok(Ok(outcome)) => outcome,
            Ok(Err(panic)) => Err(panicked(panic).into()),
            Err(_) => Err(format!(
                "took longer than its time limit of {} seconds",
                self.time_limit.as_secs_f64()
            )
            .into()),
        }
    }
}

/// What a panicking job said.
fn panicked(panic: Box<dyn Any + Send>) -> String {
    let message = panic
        .downcast_ref::<&str>()
        .map(|message| message.to_string())
        .or_else(|| panic.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "something that isn't text".into());
    format!("panicked: {message}")
}

/// How many workers run jobs at once.
pub const WORKERS: usize = 4;

/// How often an idle worker looks for due jobs.
const LOOK_EVERY: Duration = Duration::from_secs(1);

/// Starts the workers, which run jobs until `stop` turns true.
pub fn start(db: PgPool, kinds: Kinds, stop: watch::Receiver<bool>) -> JoinSet<()> {
    let kinds = Arc::new(kinds);
    let mut workers = JoinSet::new();
    for _ in 0..WORKERS {
        workers.spawn(work(db.clone(), kinds.clone(), stop.clone()));
    }
    workers
}

/// One worker: it runs every due job, rests a second, and looks again,
/// until `stop` turns true or its sender goes. A job it is running when told
/// to stop is finished first.
pub async fn work(db: PgPool, kinds: Arc<Kinds>, mut stop: watch::Receiver<bool>) {
    loop {
        while !*stop.borrow() {
            match run_next(&db, &kinds).await {
                Ok(Some(_)) => {}
                Ok(None) => break,
                Err(error) => {
                    tracing::error!(%error, "couldn't take a job");
                    break;
                }
            }
        }
        tokio::select! {
            () = tokio::time::sleep(LOOK_EVERY) => {}
            _ = stop.wait_for(|stop| *stop) => return,
        }
    }
}
