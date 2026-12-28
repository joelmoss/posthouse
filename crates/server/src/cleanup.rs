//! The hourly clean-up: expired sign-in records and Website sessions, Devices
//! that can no longer refresh (docs/specs/sync-protocol.md, section 2),
//! deletion markers past the 30 days they are kept (section 4), and sign-ups
//! whose Domain was never verified (docs/build-plan.md, step 4). It also
//! adds the audit trail's coming months and drops those past 12 months
//! (step 5), deletes jobs that died over 30 days ago and Actions' results
//! over 90 days old (sync-protocol.md, section 9), and queues DKIM keys
//! for any Domain past Unverified left without them (step 6), and a job for
//! any Delivery left without one, and tells Joel again of any first tried
//! before a restore (docs/sending-mail.md). Last, it queues the
//! job that removes stored messages nothing needs (`storage::clean_up`). It
//! also drops the uploads that were never finished (`storage::partials`).

use sqlx::PgPool;
use std::time::Duration;
use uuid::Uuid;

use crate::audit::{self, Actor, Event, Via};
use crate::heartbeat;
use crate::state::AppState;

/// How long deletion markers are kept (docs/specs/sync-protocol.md, section 4).
const DELETION_MARKER_DAYS: i32 = 30;

/// Deletes what has expired. A Device without an unexpired refresh token can
/// never refresh again, so it goes too, and its tokens with it.
pub async fn run(db: &PgPool) -> sqlx::Result<()> {
    // First, so nothing else that fails here can keep mail waiting.
    crate::deliver::queue_missing(db).await?;
    crate::deliver::remind_of_doubtful(db).await?;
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
    crate::web::session::end_expired(db).await?;
    crate::sign_up::delete_unverified(db).await?;
    crate::jobs::delete_dead(db).await?;
    crate::actions::forget_old(db).await?;
    crate::dkim::queue_missing(db).await?;
    let mailboxes = sqlx::query_scalar!(
        "SELECT DISTINCT mailbox_id FROM deletion_markers
         WHERE deleted_at < now() - make_interval(days => $1)",
        DELETION_MARKER_DAYS
    )
    .fetch_all(db)
    .await?;
    for mailbox_id in mailboxes {
        prune_deletion_markers(db, mailbox_id).await?;
    }
    // Last, since it waits for a run of that job to finish.
    crate::storage::clean_up::queue(db).await
}

/// Deletes the Mailbox's deletion markers older than 30 days, and records the
/// highest version deleted: a Device asking for changes since an older one
/// would miss those deletions, so it must Resync. Holds the Mailbox's row, as
/// every write to it does.
async fn prune_deletion_markers(db: &PgPool, mailbox_id: Uuid) -> sqlx::Result<()> {
    let mut tx = audit::begin(db, &Actor::CleanUp.into()).await?;
    sqlx::query!(
        "SELECT id FROM mailboxes WHERE id = $1 FOR UPDATE",
        mailbox_id
    )
    .fetch_optional(&mut *tx)
    .await?;
    sqlx::query!(
        "WITH pruned AS (
             DELETE FROM deletion_markers
             WHERE mailbox_id = $1 AND deleted_at < now() - make_interval(days => $2)
             RETURNING version
         )
         UPDATE mailboxes SET pruned_through = greatest(pruned_through, pruned.version)
         FROM (SELECT max(version) AS version FROM pruned) pruned
         WHERE id = $1 AND pruned.version IS NOT NULL",
        mailbox_id,
        DELETION_MARKER_DAYS
    )
    .execute(&mut *tx)
    .await?;
    tx.commit().await
}

/// Cleans one Device, holding it first, in the order signing out and
/// refreshing take their locks, so none of them waits on another.
async fn clean_device(db: &PgPool, device_id: Uuid) -> sqlx::Result<()> {
    let mut tx = audit::begin(db, &Actor::CleanUp.into()).await?;
    let held = sqlx::query_scalar!(
        "SELECT user_id FROM devices WHERE id = $1 FOR UPDATE",
        device_id
    )
    .fetch_optional(&mut *tx)
    .await?;
    let Some(user_id) = held else {
        return Ok(());
    };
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
        let event = Event::SignOut {
            user_id,
            via: Via::Device(device_id),
        };
        audit::record(&mut tx, &Actor::CleanUp.into(), event).await?;
    }
    tx.commit().await
}

/// Runs the clean-up every hour, for as long as the server runs, recording
/// its heartbeat after each run, whether it worked or not: a failure is
/// logged as an error, and the heartbeat says only that it still runs.
pub async fn every_hour(state: AppState) {
    let mut interval = tokio::time::interval(Duration::from_secs(60 * 60));
    loop {
        interval.tick().await;
        // First, since every audited write, the clean-up's included, needs
        // its month's partition.
        if let Err(error) = audit::keep_months(&state.audit_db).await {
            tracing::error!("keeping the audit trail's months failed: {error}");
        }
        if let Err(error) = run(&state.db).await {
            tracing::error!("clean-up failed: {error}");
        }
        state.limiter.prune();
        let partials = state.partials.clone();
        match tokio::task::spawn_blocking(move || partials.remove_old()).await {
            Ok(Ok(0)) => {}
            Ok(Ok(removed)) => tracing::info!(removed, "dropped unfinished uploads a day old"),
            Ok(Err(error)) => tracing::error!("dropping unfinished uploads failed: {error}"),
            Err(error) => tracing::error!("dropping unfinished uploads failed: {error}"),
        }
        if let Err(error) = heartbeat::beat(&state.db, heartbeat::CLEAN_UP).await {
            tracing::warn!(%error, "couldn't record the clean-up's heartbeat");
        }
    }
}
