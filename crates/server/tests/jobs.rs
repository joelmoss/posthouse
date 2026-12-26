//! The job queue (docs/build-plan.md, step 6): queueing, running a due job
//! inside the transaction that claims it, retries, dead jobs, and the
//! workers.

use posthouse_server::db::MIGRATOR;
use posthouse_server::jobs::{self, Job, Kinds, NewJob, Ran};
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Notify;
use uuid::Uuid;

/// A kind of job that names a Workspace after its payload's `name`, an
/// audited write, and then fails if the payload says to.
fn kinds() -> Kinds {
    Kinds::default().add("name-workspace", |conn: &mut PgConnection, job: &Job| {
        Box::pin(async move {
            sqlx::query("INSERT INTO workspaces (name) VALUES ($1)")
                .bind(job.payload["name"].as_str())
                .execute(&mut *conn)
                .await?;
            if job.payload["fail"] == true {
                return Err("it went wrong".into());
            }
            Ok(())
        })
    })
}

async fn queue(db: &PgPool, job: NewJob) -> Option<Uuid> {
    let mut conn = db.acquire().await.unwrap();
    jobs::queue(&mut conn, job).await.unwrap()
}

fn naming(name: &str) -> NewJob {
    NewJob::new("name-workspace").payload(json!({ "name": name }))
}

async fn workspaces(db: &PgPool) -> Vec<String> {
    sqlx::query_scalar("SELECT name FROM workspaces ORDER BY name")
        .fetch_all(db)
        .await
        .unwrap()
}

async fn job_rows(db: &PgPool) -> Vec<Value> {
    sqlx::query_scalar(
        "SELECT jsonb_build_object('kind', kind, 'key', key, 'attempts', attempts,
                                   'last_error', last_error, 'dead', dead_at IS NOT NULL)
         FROM jobs ORDER BY created_at, id",
    )
    .fetch_all(db)
    .await
    .unwrap()
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_due_job_runs_once_as_itself_and_its_row_goes(db: PgPool) {
    let id = queue(&db, naming("Moss family")).await.unwrap();

    let ran = jobs::run_next(&db, &kinds()).await.unwrap();

    assert_eq!(ran, Some(Ran::Finished(id)));
    assert_eq!(workspaces(&db).await, ["Moss family"]);
    let actors: Vec<String> = sqlx::query_scalar("SELECT actor FROM audit_entries")
        .fetch_all(&db)
        .await
        .unwrap();
    assert_eq!(actors, [format!("job: name-workspace {id}")]);
    assert!(job_rows(&db).await.is_empty());
    assert_eq!(jobs::run_next(&db, &kinds()).await.unwrap(), None);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_job_whose_key_is_already_pending_is_not_queued_again(db: PgPool) {
    let first = queue(&db, naming("First").key("domain-check:1")).await;
    let again = queue(&db, naming("Again").key("domain-check:1")).await;
    let other = queue(&db, naming("Other").key("domain-check:2")).await;
    let unkeyed = queue(&db, naming("Unkeyed")).await;

    assert!(first.is_some());
    assert_eq!(again, None);
    assert!(other.is_some());
    assert!(unkeyed.is_some());
    assert_eq!(job_rows(&db).await.len(), 3);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_dead_job_does_not_hold_its_key(db: PgPool) {
    queue(&db, naming("Dead").key("domain-check:1")).await;
    sqlx::query("UPDATE jobs SET dead_at = now()")
        .execute(&db)
        .await
        .unwrap();

    let again = queue(&db, naming("Again").key("domain-check:1")).await;

    assert!(again.is_some());
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_job_can_queue_its_own_next_run_under_its_key(db: PgPool) {
    let kinds = Kinds::default().add("recheck", |conn: &mut PgConnection, _: &Job| {
        Box::pin(async move {
            let next = NewJob::new("recheck")
                .key("recheck")
                .after(std::time::Duration::from_secs(3600));
            jobs::queue(conn, next).await?.ok_or("not queued")?;
            Ok(())
        })
    });
    let first = queue(&db, NewJob::new("recheck").key("recheck"))
        .await
        .unwrap();

    let ran = jobs::run_next(&db, &kinds).await.unwrap();

    assert_eq!(ran, Some(Ran::Finished(first)));
    let waiting: Vec<(Uuid, bool)> =
        sqlx::query_as("SELECT id, run_at > now() + interval '59 minutes' FROM jobs")
            .fetch_all(&db)
            .await
            .unwrap();
    assert_eq!(waiting.len(), 1);
    assert_ne!(waiting[0].0, first);
    assert!(waiting[0].1, "the next run isn't an hour away");
}

fn failing(name: &str) -> NewJob {
    NewJob::new("name-workspace").payload(json!({ "name": name, "fail": true }))
}

/// Brings every waiting job's next run forward to now.
async fn make_due(db: &PgPool) {
    sqlx::query("UPDATE jobs SET run_at = now()")
        .execute(db)
        .await
        .unwrap();
}

/// How long until the job runs again, to the nearest minute.
async fn wait_in_minutes(db: &PgPool) -> f64 {
    sqlx::query_scalar("SELECT round(extract(epoch FROM run_at - now()) / 60)::float8 FROM jobs")
        .fetch_one(db)
        .await
        .unwrap()
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_failed_job_rolls_back_and_keeps_its_attempt_and_error(db: PgPool) {
    let id = queue(&db, failing("Never named")).await.unwrap();

    let ran = jobs::run_next(&db, &kinds()).await.unwrap();

    assert_eq!(
        ran,
        Some(Ran::Failed {
            id,
            attempts: 1,
            dead: false
        })
    );
    assert!(workspaces(&db).await.is_empty());
    let audited: i64 = sqlx::query_scalar("SELECT count(*) FROM audit_entries")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(audited, 0);
    assert_eq!(
        job_rows(&db).await,
        [
            json!({ "kind": "name-workspace", "key": null, "attempts": 1,
                 "last_error": "it went wrong", "dead": false })
        ]
    );
    assert_eq!(wait_in_minutes(&db).await, 1.0);
    assert_eq!(jobs::run_next(&db, &kinds()).await.unwrap(), None);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_failing_job_waits_twice_as_long_each_time_up_to_an_hour_then_dies(db: PgPool) {
    let id = queue(&db, failing("Never named")).await.unwrap();
    let mut waits = vec![];
    for attempt in 1..=7 {
        let ran = jobs::run_next(&db, &kinds()).await.unwrap();
        assert_eq!(
            ran,
            Some(Ran::Failed {
                id,
                attempts: attempt,
                dead: false
            })
        );
        waits.push(wait_in_minutes(&db).await);
        make_due(&db).await;
    }
    assert_eq!(waits, [1.0, 2.0, 4.0, 8.0, 16.0, 32.0, 60.0]);

    let last = jobs::run_next(&db, &kinds()).await.unwrap();

    assert_eq!(
        last,
        Some(Ran::Failed {
            id,
            attempts: 8,
            dead: true
        })
    );
    make_due(&db).await;
    assert_eq!(jobs::run_next(&db, &kinds()).await.unwrap(), None);
    assert_eq!(job_rows(&db).await[0]["dead"], true);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_job_of_an_unknown_kind_fails(db: PgPool) {
    let id = queue(&db, NewJob::new("no-such-kind")).await.unwrap();

    let ran = jobs::run_next(&db, &kinds()).await.unwrap();

    assert_eq!(
        ran,
        Some(Ran::Failed {
            id,
            attempts: 1,
            dead: false
        })
    );
    assert_eq!(
        job_rows(&db).await[0]["last_error"],
        "no kind of job called no-such-kind"
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_job_that_panics_fails_like_any_other(db: PgPool) {
    let kinds = Kinds::default().add("panics", |_: &mut PgConnection, _: &Job| {
        Box::pin(async move { panic!("out of cheese") })
    });
    let id = queue(&db, NewJob::new("panics")).await.unwrap();

    let ran = jobs::run_next(&db, &kinds).await.unwrap();

    assert_eq!(
        ran,
        Some(Ran::Failed {
            id,
            attempts: 1,
            dead: false
        })
    );
    assert_eq!(
        job_rows(&db).await[0]["last_error"],
        "panicked: out of cheese"
    );
}

/// A kind of job that holds until it is let go, so a test can look at the
/// queue while it runs.
fn held(release: Arc<Notify>, started: Arc<Notify>) -> Kinds {
    Kinds::default().add("held", move |_: &mut PgConnection, _: &Job| {
        let (release, started) = (release.clone(), started.clone());
        Box::pin(async move {
            started.notify_one();
            release.notified().await;
            Ok(())
        })
    })
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_job_one_worker_is_running_is_not_run_by_another(db: PgPool) {
    let id = queue(&db, NewJob::new("held")).await.unwrap();
    let (release, started) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let kinds = held(release.clone(), started.clone());
    let first = tokio::spawn({
        let (db, kinds) = (db.clone(), kinds.clone());
        async move { jobs::run_next(&db, &kinds).await }
    });
    started.notified().await;

    let second = jobs::run_next(&db, &kinds).await.unwrap();

    assert_eq!(second, None);
    release.notify_one();
    assert_eq!(first.await.unwrap().unwrap(), Some(Ran::Finished(id)));
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_job_left_by_a_crashed_worker_runs_again(db: PgPool) {
    let id = queue(&db, naming("Moss family")).await.unwrap();
    // A worker claims the job and names a Workspace, then dies before
    // committing.
    let mut crashed = db.begin().await.unwrap();
    sqlx::query("SELECT id FROM jobs FOR UPDATE")
        .execute(&mut *crashed)
        .await
        .unwrap();
    sqlx::query("DELETE FROM jobs")
        .execute(&mut *crashed)
        .await
        .unwrap();
    assert_eq!(jobs::run_next(&db, &kinds()).await.unwrap(), None);
    // Its connection is gone, so Postgres rolls the transaction back.
    crashed.rollback().await.unwrap();

    let ran = jobs::run_next(&db, &kinds()).await.unwrap();

    assert_eq!(ran, Some(Ran::Finished(id)));
    assert_eq!(workspaces(&db).await, ["Moss family"]);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn the_workers_run_jobs_as_they_fall_due(db: PgPool) {
    let (stop, stopping) = tokio::sync::watch::channel(false);
    let mut workers = jobs::start(db.clone(), kinds(), stopping);
    queue(&db, naming("Now")).await;
    queue(&db, naming("Soon").after(std::time::Duration::from_secs(1))).await;

    for _ in 0..100 {
        if job_rows(&db).await.is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }

    assert_eq!(workspaces(&db).await, ["Now", "Soon"]);
    stop.send(true).unwrap();
    while let Some(worker) = workers.join_next().await {
        worker.unwrap();
    }
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn on_shutdown_a_worker_finishes_its_job_and_stops(db: PgPool) {
    queue(&db, NewJob::new("held")).await;
    queue(&db, NewJob::new("held")).await;
    let (release, started) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let (stop, stopping) = tokio::sync::watch::channel(false);
    let worker = tokio::spawn(jobs::work(
        db.clone(),
        Arc::new(held(release.clone(), started.clone())),
        stopping,
    ));
    started.notified().await;

    stop.send(true).unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert!(!worker.is_finished(), "stopped in the middle of a job");
    release.notify_one();
    worker.await.unwrap();

    assert_eq!(job_rows(&db).await.len(), 1, "not one job finished");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_job_that_ignores_a_database_error_fails(db: PgPool) {
    let kinds = Kinds::default().add("ignores-errors", |conn: &mut PgConnection, _: &Job| {
        Box::pin(async move {
            // Postgres aborts the transaction, so nothing after this can
            // be saved, the deletion of the job's row included.
            let _ = sqlx::query("SELECT 1 / 0").execute(&mut *conn).await;
            Ok(())
        })
    });
    let id = queue(&db, NewJob::new("ignores-errors")).await.unwrap();

    let ran = jobs::run_next(&db, &kinds).await.unwrap();

    assert_eq!(
        ran,
        Some(Ran::Failed {
            id,
            attempts: 1,
            dead: false
        })
    );
    let error = job_rows(&db).await[0]["last_error"].to_string();
    assert!(error.contains("aborted"), "{error}");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_job_that_panics_before_it_starts_fails_like_any_other(db: PgPool) {
    let kinds = Kinds::default().add(
        "panics-early",
        |_: &mut PgConnection, _: &Job| -> jobs::Running<'_> { panic!("bad payload") },
    );
    let id = queue(&db, NewJob::new("panics-early")).await.unwrap();

    let ran = jobs::run_next(&db, &kinds).await.unwrap();

    assert_eq!(
        ran,
        Some(Ran::Failed {
            id,
            attempts: 1,
            dead: false
        })
    );
    assert_eq!(
        job_rows(&db).await[0]["last_error"],
        "panicked: bad payload"
    );
}

/// A kind that fails with the error in its payload.
fn fails_with() -> Kinds {
    Kinds::default().add("fails-with", |_: &mut PgConnection, job: &Job| {
        let error = job.payload["error"].as_str().unwrap().to_owned();
        Box::pin(async move { Err(error.into()) })
    })
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn an_error_postgres_cannot_store_as_text_is_still_recorded(db: PgPool) {
    // Not in the payload, since jsonb can't hold a NUL either.
    let kinds = Kinds::default().add("fails-with-nul", |_: &mut PgConnection, _: &Job| {
        Box::pin(async move { Err("TXT \u{0} record".into()) })
    });
    let id = queue(&db, NewJob::new("fails-with-nul")).await.unwrap();

    let ran = jobs::run_next(&db, &kinds).await.unwrap();

    assert_eq!(
        ran,
        Some(Ran::Failed {
            id,
            attempts: 1,
            dead: false
        })
    );
    assert_eq!(job_rows(&db).await[0]["last_error"], "TXT \\0 record");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_long_error_is_shortened(db: PgPool) {
    let job = NewJob::new("fails-with").payload(json!({ "error": "é".repeat(5000) }));
    queue(&db, job).await;

    jobs::run_next(&db, &fails_with()).await.unwrap();

    let error = job_rows(&db).await[0]["last_error"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(error.chars().count(), 2000);
    assert!(error.ends_with('…'));
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_job_that_runs_too_long_fails(db: PgPool) {
    let kinds = Kinds::default()
        .add("slow", |_: &mut PgConnection, _: &Job| {
            Box::pin(async move {
                tokio::time::sleep(std::time::Duration::from_secs(60)).await;
                Ok(())
            })
        })
        .time_limit(std::time::Duration::from_millis(100));
    let id = queue(&db, NewJob::new("slow")).await.unwrap();

    let ran = jobs::run_next(&db, &kinds).await.unwrap();

    assert_eq!(
        ran,
        Some(Ran::Failed {
            id,
            attempts: 1,
            dead: false
        })
    );
    assert_eq!(
        job_rows(&db).await[0]["last_error"],
        "took longer than its time limit of 0.1 seconds"
    );
}

#[test]
#[should_panic(expected = "a job's kind")]
fn a_kind_that_the_audit_trail_cannot_name_is_refused_when_queued() {
    NewJob::new("domainCheck2");
}

#[test]
#[should_panic(expected = "a job's kind")]
fn a_kind_that_the_audit_trail_cannot_name_is_refused_when_added() {
    let _ = Kinds::default().add("domain check", |_: &mut PgConnection, _: &Job| {
        Box::pin(async move { Ok(()) })
    });
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_job_stuck_in_the_database_is_stopped_at_its_time_limit(db: PgPool) {
    let kinds = Kinds::default()
        .add("slow-query", |conn: &mut PgConnection, _: &Job| {
            Box::pin(async move {
                sqlx::query("SELECT pg_sleep(60)")
                    .execute(&mut *conn)
                    .await?;
                Ok(())
            })
        })
        .time_limit(std::time::Duration::from_millis(500));
    let id = queue(&db, NewJob::new("slow-query")).await.unwrap();

    let ran = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        jobs::run_next(&db, &kinds),
    )
    .await
    .expect("still waiting on the database long after the time limit")
    .unwrap();

    assert_eq!(
        ran,
        Some(Ran::Failed {
            id,
            attempts: 1,
            dead: false
        })
    );
}

/// The failing kind, which names a Workspace after the job's last error
/// when it dies, or fails at that too if the payload says to.
fn mourned() -> Kinds {
    kinds().on_death(
        "name-workspace",
        |conn: &mut PgConnection, job: &Job, error: &str| {
            Box::pin(async move {
                sqlx::query("INSERT INTO workspaces (name) VALUES ($1)")
                    .bind(format!("died: {error}"))
                    .execute(&mut *conn)
                    .await?;
                if job.payload["death_fails"] == true {
                    return Err("the death went wrong".into());
                }
                Ok(())
            })
        },
    )
}

/// Fails the job's first tries, leaving it one try from dead.
async fn one_try_left(db: &PgPool) {
    sqlx::query("UPDATE jobs SET attempts = $1 - 1")
        .bind(jobs::MAX_ATTEMPTS)
        .execute(db)
        .await
        .unwrap();
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_job_that_dies_runs_its_kinds_death_as_itself(db: PgPool) {
    let id = queue(&db, failing("Never named")).await.unwrap();
    jobs::run_next(&db, &mourned()).await.unwrap();
    assert!(workspaces(&db).await.is_empty(), "a failure isn't a death");
    make_due(&db).await;
    one_try_left(&db).await;

    let ran = jobs::run_next(&db, &mourned()).await.unwrap();

    assert_eq!(
        ran,
        Some(Ran::Failed {
            id,
            attempts: jobs::MAX_ATTEMPTS,
            dead: true
        })
    );
    assert_eq!(workspaces(&db).await, ["died: it went wrong"]);
    let actors: Vec<String> = sqlx::query_scalar("SELECT actor FROM audit_entries")
        .fetch_all(&db)
        .await
        .unwrap();
    assert_eq!(actors, [format!("job: name-workspace {id}")]);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_job_whose_death_fails_still_dies(db: PgPool) {
    let job = NewJob::new("name-workspace")
        .payload(json!({ "name": "Never named", "fail": true, "death_fails": true }));
    let id = queue(&db, job).await.unwrap();
    one_try_left(&db).await;

    let ran = jobs::run_next(&db, &mourned()).await.unwrap();

    assert_eq!(
        ran,
        Some(Ran::Failed {
            id,
            attempts: jobs::MAX_ATTEMPTS,
            dead: true
        })
    );
    assert!(workspaces(&db).await.is_empty());
    assert_eq!(job_rows(&db).await[0]["last_error"], "it went wrong");
}

/// When the job queue last recorded its heartbeat, in seconds since 1970.
async fn job_queue_beat(db: &PgPool) -> Option<f64> {
    sqlx::query_scalar(
        "SELECT extract(epoch FROM beat_at)::float8 FROM heartbeats WHERE name = 'job-queue'",
    )
    .fetch_optional(db)
    .await
    .unwrap()
}

/// The job queue's first heartbeat after `last`, waited for, since a busy machine can be slow.
async fn beat_after(db: &PgPool, last: f64) -> f64 {
    let beat = async {
        loop {
            match job_queue_beat(db).await {
                Some(at) if at > last => return at,
                _ => tokio::time::sleep(Duration::from_millis(20)).await,
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(30), beat)
        .await
        .expect("the heartbeat didn't move on")
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn an_idle_worker_keeps_recording_the_job_queues_heartbeat(db: PgPool) {
    let (stop, stopping) = tokio::sync::watch::channel(false);
    let kinds = Kinds::default().heartbeat_every(Duration::from_millis(50));
    let worker = tokio::spawn(jobs::work(db.clone(), Arc::new(kinds), stopping));

    let first = beat_after(&db, 0.0).await;
    beat_after(&db, first).await;

    stop.send(true).unwrap();
    worker.await.unwrap();
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_stalled_job_queues_heartbeat_goes_stale(db: PgPool) {
    queue(&db, NewJob::new("held")).await;
    let (release, started) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let kinds = held(release.clone(), started.clone()).heartbeat_every(Duration::from_millis(50));
    let (stop, stopping) = tokio::sync::watch::channel(false);
    let worker = tokio::spawn(jobs::work(db.clone(), Arc::new(kinds), stopping));
    started.notified().await;

    let stuck = job_queue_beat(&db).await.expect("no heartbeat");
    tokio::time::sleep(Duration::from_millis(500)).await;

    assert_eq!(job_queue_beat(&db).await, Some(stuck));
    release.notify_one();
    stop.send(true).unwrap();
    worker.await.unwrap();
}
