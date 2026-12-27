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
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool, Postgres, Transaction};
use std::any::Any;
use std::collections::HashMap;
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::sync::watch;
use tokio::task::JoinSet;
use tokio::time::Instant;
use uuid::Uuid;

use crate::audit::{self, Acting, Actor};
use crate::checks::Checks;
use crate::heartbeat;
use crate::storage::Storage;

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

/// Queues a job as [`queue`] does, but if one with its key is pending
/// already, brings that one forward to when this one would be due, if that
/// is sooner. The same caution about locks applies.
pub async fn queue_or_bring_forward(conn: &mut PgConnection, job: NewJob) -> sqlx::Result<()> {
    sqlx::query!(
        "INSERT INTO jobs (kind, payload, key, run_at)
         VALUES ($1, $2, $3, now() + make_interval(secs => $4))
         ON CONFLICT (key) WHERE dead_at IS NULL
         DO UPDATE SET run_at = least(jobs.run_at, EXCLUDED.run_at)",
        job.kind,
        job.payload,
        job.key,
        job.after.as_secs_f64()
    )
    .execute(conn)
    .await?;
    Ok(())
}

/// Why a job failed.
pub type Error = Box<dyn std::error::Error + Send + Sync>;

/// A boxed future, borrowing the job and its transaction.
pub type Running<'a> = Pin<Box<dyn Future<Output = Result<(), Error>> + Send + 'a>>;

type Run = Arc<dyn for<'a> Fn(&'a mut PgConnection, &'a Job) -> Running<'a> + Send + Sync>;

type Died =
    Arc<dyn for<'a> Fn(&'a mut PgConnection, &'a Job, &'a str) -> Running<'a> + Send + Sync>;

/// The kinds of job the workers can run, how to run each, what to do when
/// one dies, how long a job may take, and how often a worker records the
/// job queue's heartbeat.
#[derive(Clone)]
pub struct Kinds {
    runs: HashMap<&'static str, Run>,
    deaths: HashMap<&'static str, Died>,
    time_limit: Duration,
    heartbeat_every: Duration,
    /// Whether the workers sharing these kinds can't take jobs, such as
    /// while the database is out of reach, so only the first failure is
    /// logged as an error.
    cant_take: Arc<AtomicBool>,
}

/// The longest a job may run before it counts as failed. Each job should
/// limit its own slow calls well within this: it is a backstop, so a stuck
/// job can't hold its connection and its key, or hold up a shutdown, for
/// ever.
const TIME_LIMIT: Duration = Duration::from_secs(5 * 60);

/// How often each worker records the job queue's heartbeat: every minute.
const HEARTBEAT_EVERY: Duration = Duration::from_secs(60);

impl Default for Kinds {
    fn default() -> Self {
        Self {
            runs: HashMap::new(),
            deaths: HashMap::new(),
            time_limit: TIME_LIMIT,
            heartbeat_every: HEARTBEAT_EVERY,
            cant_take: Arc::new(AtomicBool::new(false)),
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

    /// What to do when a job of this kind dies, such as record that its
    /// work never got done. `died` gets a transaction acting as the job, the
    /// job, and its last error. It commits with the job's death, and if it
    /// fails, the job dies without it.
    pub fn on_death<F>(mut self, kind: &'static str, died: F) -> Self
    where
        F: for<'a> Fn(&'a mut PgConnection, &'a Job, &'a str) -> Running<'a>
            + Send
            + Sync
            + 'static,
    {
        check_kind(kind);
        self.deaths.insert(kind, Arc::new(died));
        self
    }

    /// How long a job may run before it counts as failed, in place of the
    /// usual 5 minutes.
    pub fn time_limit(mut self, limit: Duration) -> Self {
        self.time_limit = limit;
        self
    }

    /// How often each worker records the job queue's heartbeat, in place of
    /// every minute.
    pub fn heartbeat_every(mut self, every: Duration) -> Self {
        self.heartbeat_every = every;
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

/// The kinds whose dead jobs are never run again. As a `deliver` job dies, its Delivery is settled
/// as failed or uncertain, and the job does nothing for one in either state. If settling it failed,
/// the clean-up queues a new job (`deliver::queue_missing`).
const NEVER_RUN_AGAIN: &[&str] = &[crate::deliver::DELIVER_JOB];

/// Whether a dead job of this kind can be run again.
pub fn can_run_again(kind: &str) -> bool {
    !NEVER_RUN_AGAIN.contains(&kind)
}

/// What [`run_again`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunAgain {
    /// The job is due now, with all its tries again.
    Queued,
    /// Another job with its key was waiting to do the same work, and that one is due now.
    BroughtForward,
    /// No dead job has this ID. Someone else may have run it again first.
    NotDead,
    /// Its kind is never run again ([`can_run_again`]). Nothing was changed.
    NotThisKind,
    /// Someone else is running this job again at this moment. Nothing was changed.
    SomeoneElse,
    /// Another job with its key is due already. Nothing was changed.
    AlreadyDue,
    /// A job with its key is running, or one finished or was queued while this waited. Nothing was
    /// changed.
    Busy,
}

/// Gives a dead job another go, due now. When another job with its key is pending, such as the
/// fresh one a `domain-check` queues as it dies, that one is brought forward to now instead, since
/// two pending jobs can't have one key.
///
/// The dead job is then left as it was. It is the only record of why it failed, and the pending job
/// does its work, so nothing about it has changed.
///
/// The change is recorded in the audit trail as `acting` says, against the job that is now due,
/// since the jobs table itself isn't audited. The dead job's row is locked first, so of two calls at
/// once only one changes anything. The other doesn't wait for it: by the time it could go on, the
/// work may be done, and the next run queued, which it would then bring forward.
pub async fn run_again(db: &PgPool, id: Uuid, acting: &Acting<'_>) -> sqlx::Result<RunAgain> {
    match try_run_again(db, id, acting).await {
        // Another job took the key after this looked for one.
        Err(sqlx::Error::Database(error)) if error.is_unique_violation() => Ok(RunAgain::Busy),
        Err(error) if is_locked(&error) => Ok(RunAgain::Busy),
        done => done,
    }
}

/// Whether a statement failed because another transaction holds a lock it needs.
fn is_locked(error: &sqlx::Error) -> bool {
    // lock_not_available
    error
        .as_database_error()
        .is_some_and(|error| error.code().as_deref() == Some("55P03"))
}

async fn try_run_again(db: &PgPool, id: Uuid, acting: &Acting<'_>) -> sqlx::Result<RunAgain> {
    let mut tx = db.begin().await?;
    // A running job holds its key until it finishes, which can take minutes.
    sqlx::query!("SET LOCAL lock_timeout = '5s'")
        .execute(&mut *tx)
        .await?;
    let dead = sqlx::query!(
        r#"SELECT kind, key, attempts, to_jsonb(dead_at) AS "dead_at!", to_jsonb(run_at) AS "run_at!"
           FROM jobs
           WHERE id = $1 AND dead_at IS NOT NULL
           FOR UPDATE NOWAIT"#,
        id
    )
    .fetch_optional(&mut *tx)
    .await;
    let dead = match dead {
        Ok(Some(dead)) => dead,
        Ok(None) => return Ok(RunAgain::NotDead),
        Err(error) if is_locked(&error) => return Ok(RunAgain::SomeoneElse),
        Err(error) => return Err(error),
    };
    if !can_run_again(&dead.kind) {
        return Ok(RunAgain::NotThisKind);
    }
    let twin = sqlx::query_scalar!(
        "SELECT id FROM jobs WHERE key = $1 AND dead_at IS NULL",
        dead.key
    )
    .fetch_optional(&mut *tx)
    .await?;
    if let Some(twin) = twin {
        return bring_forward(tx, twin, acting).await;
    }
    let run_at = sqlx::query_scalar!(
        r#"UPDATE jobs SET dead_at = NULL, attempts = 0, run_at = now() WHERE id = $1
           RETURNING to_jsonb(run_at) AS "run_at!""#,
        id
    )
    .fetch_one(&mut *tx)
    .await?;
    // With its kind, since the job's row goes once it finishes.
    audit::record_change(
        &mut tx,
        acting,
        None,
        "jobs",
        &id.to_string(),
        json!({
            "kind": dead.kind,
            "attempts": dead.attempts,
            "dead_at": dead.dead_at,
            "run_at": dead.run_at,
        }),
        json!({ "kind": dead.kind, "attempts": 0, "dead_at": null, "run_at": run_at }),
    )
    .await?;
    tx.commit().await?;
    Ok(RunAgain::Queued)
}

/// Makes a pending job due now, unless it is already, and commits.
async fn bring_forward(
    mut tx: Transaction<'_, Postgres>,
    id: Uuid,
    acting: &Acting<'_>,
) -> sqlx::Result<RunAgain> {
    // By the clock, not now(), which is when this transaction began: other work may have brought
    // the job forward to a later time than that while this waited for it.
    let waiting = sqlx::query!(
        r#"SELECT kind, to_jsonb(run_at) AS "run_at!", run_at <= clock_timestamp() AS "due!"
           FROM jobs
           WHERE id = $1 AND dead_at IS NULL
           FOR UPDATE"#,
        id
    )
    .fetch_optional(&mut *tx)
    .await?;
    let Some(waiting) = waiting else {
        // It was running, and has finished or died since.
        return Ok(RunAgain::Busy);
    };
    if waiting.due {
        return Ok(RunAgain::AlreadyDue);
    }
    let run_at = sqlx::query_scalar!(
        r#"UPDATE jobs SET run_at = now() WHERE id = $1 RETURNING to_jsonb(run_at) AS "run_at!""#,
        id
    )
    .fetch_one(&mut *tx)
    .await?;
    audit::record_change(
        &mut tx,
        acting,
        None,
        "jobs",
        &id.to_string(),
        json!({ "kind": waiting.kind, "run_at": waiting.run_at }),
        json!({ "kind": waiting.kind, "run_at": run_at }),
    )
    .await?;
    tx.commit().await?;
    Ok(RunAgain::BroughtForward)
}

/// Every kind of job the server runs but `deliver`, `report-failure` and
/// `raw-clean-up`, which `serve` adds: the domain checks (docs/build-plan.md, step 6), and removing a
/// deleted Workspace's stored mail (step 7).
pub fn every_kind(checks: &Checks, storage: &Storage) -> Kinds {
    crate::storage::kinds(crate::checks::kinds(Kinds::default(), checks), storage)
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
    record_failure(db, kinds, &job, &error).await.map(Some)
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
/// `job.attempts` counts, should another worker have taken it since. A job
/// that dies here has its kind's death run in the same transaction.
async fn record_failure(db: &PgPool, kinds: &Kinds, job: &Job, error: &str) -> sqlx::Result<Ran> {
    let error = &recordable(error);
    let (id, kind) = (job.id, &job.kind);
    let died = kinds.deaths.get(kind.as_str());
    let recorded = match died {
        None => count_failure(db, job, error, None).await?,
        Some(died) => match count_failure(db, job, error, Some((kinds, died))).await? {
            Ok(recorded) => Ok(recorded),
            Err(death_error) => {
                // The death's writes rolled back, and the failure wasn't
                // counted, so count it again without them: the job still
                // dies, rather than running again straight away.
                tracing::error!(%id, kind, error = %death_error, "a dead job's follow-up failed");
                count_failure(db, job, error, None).await?
            }
        },
    };
    let Ok(Some((attempts, dead))) = recorded else {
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
    if dead {
        tracing::error!(%id, kind, attempts, error, "a job failed too often and is dead");
    } else {
        // Not a problem yet: only a dead job is, so only that one reaches
        // Sentry.
        tracing::info!(%id, kind, attempts, error, "a job failed, and will be tried again");
    }
    Ok(Ran::Failed { id, attempts, dead })
}

/// Counts the failed try, and runs `died` if the job is now dead.
///
/// It returns the job's attempts and whether it is dead. It returns nothing
/// when another worker has taken the job since. If `died` fails, the inner
/// result is its error, and the try is not counted.
async fn count_failure(
    db: &PgPool,
    job: &Job,
    error: &str,
    died: Option<(&Kinds, &Died)>,
) -> sqlx::Result<Result<Option<(i32, bool)>, Error>> {
    let mut tx = db.begin().await?;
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
    .fetch_optional(&mut *tx)
    .await?;
    let Some(row) = recorded else {
        return Ok(Ok(None));
    };
    if let (true, Some((kinds, died))) = (row.dead, died) {
        audit::act(&mut tx, &job.actor().into()).await?;
        let outcome = match kinds.guarded(&mut tx, |conn| died(conn, job, error)).await {
            Ok(()) => still_open(&mut tx).await.map_err(Error::from),
            Err(error) => Err(error),
        };
        if let Err(error) = outcome {
            // Dropping the transaction rolls it back.
            return Ok(Err(error));
        }
    }
    tx.commit().await?;
    Ok(Ok(Some((row.attempts, row.dead))))
}

impl Kinds {
    /// Runs the job as its kind says. A kind that doesn't exist, a job that
    /// panics, and one that runs past the time limit fail like any other.
    async fn run(&self, conn: &mut PgConnection, job: &Job) -> Result<(), Error> {
        let Some(run) = self.runs.get(job.kind.as_str()) else {
            return Err(format!("no kind of job called {}", job.kind).into());
        };
        self.guarded(conn, |conn| run(conn, job)).await
    }

    /// Runs `work` within the time limit, as a failure if it panics.
    async fn guarded<'a, F>(&self, conn: &'a mut PgConnection, work: F) -> Result<(), Error>
    where
        F: FnOnce(&'a mut PgConnection) -> Running<'a>,
    {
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
        let running = AssertUnwindSafe(async { work(conn).await }).catch_unwind();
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
/// to stop is finished first. Before each job, and each look for one, it
/// records the job queue's heartbeat if a minute has passed since its last,
/// so the heartbeat stops only when every worker is stuck.
pub async fn work(db: PgPool, kinds: Arc<Kinds>, mut stop: watch::Receiver<bool>) {
    let mut beat_at: Option<Instant> = None;
    loop {
        while !*stop.borrow() {
            if beat_at.is_none_or(|at| at.elapsed() >= kinds.heartbeat_every) {
                // A beat that fails isn't logged: the stale heartbeat is the
                // signal, and the database's trouble shows in the jobs.
                if heartbeat::beat(&db, heartbeat::JOB_QUEUE).await.is_ok() {
                    beat_at = Some(Instant::now());
                }
            }
            match run_next(&db, &kinds).await {
                Ok(ran) => {
                    if kinds.cant_take.swap(false, Ordering::Relaxed) {
                        tracing::info!("taking jobs again");
                    }
                    if ran.is_none() {
                        break;
                    }
                }
                Err(error) => {
                    // Once per outage, not every second from every worker,
                    // which would fill Sentry's quota.
                    if kinds.cant_take.swap(true, Ordering::Relaxed) {
                        tracing::debug!(%error, "still couldn't take a job");
                    } else {
                        tracing::error!(%error, "couldn't take a job");
                    }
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
