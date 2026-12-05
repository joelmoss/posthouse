//! Heartbeats, for the watch script (docs/build-plan.md, "Monitoring"):
//! the job queue's, recorded by each worker every minute, and the hourly
//! clean-up's, recorded each run. A stale one means that part has stalled.

use sqlx::PgPool;

/// The job queue's heartbeat.
pub const JOB_QUEUE: &str = "job-queue";

/// The hourly clean-up's heartbeat.
pub const CLEAN_UP: &str = "clean-up";

/// Records that `name` is alive now, on a connection of its own, outside
/// any transaction.
pub async fn beat(db: &PgPool, name: &str) -> sqlx::Result<()> {
    sqlx::query!(
        "INSERT INTO heartbeats (name, beat_at) VALUES ($1, now())
         ON CONFLICT (name) DO UPDATE SET beat_at = EXCLUDED.beat_at",
        name
    )
    .execute(db)
    .await?;
    Ok(())
}
