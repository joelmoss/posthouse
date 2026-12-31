//! Connecting to Postgres and migrating it.

use sqlx::migrate::{MigrateError, Migrator};
use sqlx::pool::PoolConnection;
use sqlx::postgres::PgPoolOptions;
use sqlx::{PgPool, Postgres};
use std::time::Duration;
use tokio::time::Instant;

/// How long a request waits for a connection, less than an app waits for its answer.
const WAIT: Duration = Duration::from_secs(2);

/// How long [`acquire_patiently`] waits for one.
const PATIENCE: Duration = Duration::from_secs(30);

/// The migrations in the repository's top-level `migrations/` folder. They only
/// go forward (see docs/adr/0011), and are named by the time they were
/// written (docs/adr/0020).
pub static MIGRATOR: Migrator = sqlx::migrate!("../../migrations");

/// Brings the database up to date. With `ignore_missing`, a migration the
/// database has but this code doesn't, as another branch's on the local
/// stack's shared database, is passed over rather than refused. Only the
/// local stack sets it: anywhere else, such a migration means the wrong code
/// is running.
pub async fn migrate(db: &PgPool, ignore_missing: bool) -> Result<(), MigrateError> {
    let mut migrator = sqlx::migrate!("../../migrations");
    migrator.set_ignore_missing(ignore_missing);
    migrator.run(db).await
}

/// Connects to the database named by `DATABASE_URL`.
pub async fn connect() -> Result<PgPool, Box<dyn std::error::Error>> {
    Ok(PgPool::connect(&url()?).await?)
}

/// The pool of the server, whose requests fail soon when they can't have a connection. Its jobs
/// share the pool, and one that fails for that is tried again.
pub fn serving() -> PgPoolOptions {
    PgPoolOptions::new().acquire_timeout(WAIT)
}

/// As [`connect`], for the server.
pub async fn connect_to_serve() -> Result<PgPool, Box<dyn std::error::Error>> {
    let db = serving().connect_lazy(&url()?)?;
    // Postgres may still be starting, as after a reboot.
    drop(acquire_patiently(&db).await?);
    Ok(db)
}

fn url() -> Result<String, &'static str> {
    std::env::var("DATABASE_URL").map_err(|_| "DATABASE_URL is not set")
}

/// A connection, waited for longer than a request would: for what can't just be tried again.
pub async fn acquire_patiently(db: &PgPool) -> sqlx::Result<PoolConnection<Postgres>> {
    let until = Instant::now() + PATIENCE;
    loop {
        match db.acquire().await {
            Err(error) if is_unreachable(&error) && Instant::now() < until => {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            done => return done,
        }
    }
}

/// Whether this is about the connection, not what was asked: there was none to be had, or it was
/// lost, as while Postgres stops or starts.
pub fn is_unreachable(error: &sqlx::Error) -> bool {
    match error {
        sqlx::Error::Io(_) | sqlx::Error::PoolTimedOut => true,
        sqlx::Error::Database(error) => error.code().is_some_and(|code| {
            // Connection exceptions, too many connections, then Postgres stopping, having crashed
            // and starting.
            code.starts_with("08") || ["53300", "57P01", "57P02", "57P03"].contains(&code.as_ref())
        }),
        _ => false,
    }
}

/// Connects as `posthouse_audit_prune`, through `POSTHOUSE_AUDIT_DATABASE_URL`,
/// for the audit trail's month partitions. Without it, `db` is used, which
/// only works for a superuser, as on the local stack.
pub async fn connect_audit(db: &PgPool) -> Result<PgPool, Box<dyn std::error::Error>> {
    match std::env::var("POSTHOUSE_AUDIT_DATABASE_URL") {
        // One connection, for an hourly job.
        Ok(url) => Ok(PgPoolOptions::new()
            .max_connections(1)
            .connect(&url)
            .await?),
        Err(_) => {
            tracing::warn!(
                "POSTHOUSE_AUDIT_DATABASE_URL is not set: keeping the audit trail's months through DATABASE_URL"
            );
            Ok(db.clone())
        }
    }
}
