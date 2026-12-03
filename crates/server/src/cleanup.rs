//! The hourly clean-up: expired sign-in records, and Devices that can no
//! longer refresh (docs/specs/sync-protocol.md, section 2).

use sqlx::PgPool;
use std::time::Duration;
use uuid::Uuid;

use crate::state::AppState;

/// Deletes what has expired. A Device without an unexpired refresh token can
/// never refresh again, so it goes too, and its tokens with it.
pub async fn run(db: &PgPool) -> sqlx::Result<()> {
    let devices = sqlx::query_scalar!(
        r#"SELECT device_id AS "id!" FROM access_tokens WHERE expires_at <= now()
           UNION SELECT device_id FROM refresh_tokens WHERE expires_at <= now()
           UNION SELECT d.id FROM devices d WHERE NOT EXISTS (
               SELECT 1 FROM refresh_tokens r WHERE r.device_id = d.id AND r.expires_at > now()
           )"#
    )
    .fetch_all(db)
    .await?;
    for device_id in devices {
        clean_device(db, device_id).await?;
    }
    sqlx::query!("DELETE FROM auth_challenges WHERE expires_at <= now()")
        .execute(db)
        .await?;
    Ok(())
}

/// Cleans one Device, holding it first, in the order signing out and
/// refreshing take their locks, so none of them waits on another.
async fn clean_device(db: &PgPool, device_id: Uuid) -> sqlx::Result<()> {
    let mut tx = db.begin().await?;
    let held = sqlx::query_scalar!("SELECT id FROM devices WHERE id = $1 FOR UPDATE", device_id)
        .fetch_optional(&mut *tx)
        .await?;
    if held.is_none() {
        return Ok(());
    }
    let can_refresh = sqlx::query_scalar!(
        r#"SELECT EXISTS (
               SELECT 1 FROM refresh_tokens WHERE device_id = $1 AND expires_at > now()
           ) AS "exists!""#,
        device_id
    )
    .fetch_one(&mut *tx)
    .await?;
    if can_refresh {
        sqlx::query!(
            "DELETE FROM access_tokens WHERE device_id = $1 AND expires_at <= now()",
            device_id
        )
        .execute(&mut *tx)
        .await?;
        sqlx::query!(
            "DELETE FROM refresh_tokens WHERE device_id = $1 AND expires_at <= now()",
            device_id
        )
        .execute(&mut *tx)
        .await?;
    } else {
        sqlx::query!("DELETE FROM devices WHERE id = $1", device_id)
            .execute(&mut *tx)
            .await?;
    }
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
