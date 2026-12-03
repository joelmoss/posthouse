//! Connecting to Postgres and migrating it.

use sqlx::PgPool;
use sqlx::migrate::Migrator;

/// The migrations in the repository's top-level `migrations/` folder. They only
/// go forward (see docs/adr/0011).
pub static MIGRATOR: Migrator = sqlx::migrate!("../../migrations");

/// Connects to the database named by `DATABASE_URL`.
pub async fn connect() -> Result<PgPool, Box<dyn std::error::Error>> {
    let url = std::env::var("DATABASE_URL").map_err(|_| "DATABASE_URL is not set")?;
    Ok(PgPool::connect(&url).await?)
}

/// Connects as `posthouse_audit_prune`, through `POSTHOUSE_AUDIT_DATABASE_URL`,
/// for the audit trail's month partitions. Without it, `db` is used, which
/// only works for a superuser, as on the local stack.
pub async fn connect_audit(db: &PgPool) -> Result<PgPool, Box<dyn std::error::Error>> {
    match std::env::var("POSTHOUSE_AUDIT_DATABASE_URL") {
        // One connection, for an hourly job.
        Ok(url) => Ok(sqlx::postgres::PgPoolOptions::new()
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
