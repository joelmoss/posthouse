//! The hourly clean-up: expired sign-in records, and Devices that can no
//! longer refresh (docs/specs/sync-protocol.md, section 2).

use sqlx::PgPool;
use std::time::Duration;

use crate::state::AppState;

/// Deletes what has expired. A Device without an unexpired refresh token can
/// never refresh again, so it goes too, and its tokens with it.
pub async fn run(db: &PgPool) -> sqlx::Result<()> {
    let mut tx = db.begin().await?;
    sqlx::query!("DELETE FROM access_tokens WHERE expires_at <= now()")
        .execute(&mut *tx)
        .await?;
    sqlx::query!(
        "DELETE FROM devices d WHERE NOT EXISTS (
             SELECT 1 FROM refresh_tokens r WHERE r.device_id = d.id AND r.expires_at > now()
         )"
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query!("DELETE FROM refresh_tokens WHERE expires_at <= now()")
        .execute(&mut *tx)
        .await?;
    sqlx::query!("DELETE FROM auth_challenges WHERE expires_at <= now()")
        .execute(&mut *tx)
        .await?;
    tx.commit().await
}

/// Runs the clean-up every hour, for as long as the server runs.
pub async fn every_hour(state: AppState) {
    let mut interval = tokio::time::interval(Duration::from_secs(60 * 60));
    loop {
        interval.tick().await;
        if let Err(error) = run(&state.db).await {
            tracing::error!("clean-up failed: {error}");
        }
        state.limiter.prune();
    }
}
