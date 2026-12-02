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
