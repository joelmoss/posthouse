//! Whether a Workspace may send (docs/sending-mail.md). It can't until an
//! operator command allows it, and another pauses it again. Each takes a
//! reason, which the audit trail keeps as the actor.

use std::time::Duration;

use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use crate::audit::{self, Actor};
use crate::{deliver, jobs};

/// The Workspace with this ID, or with this Domain, once its ownership is
/// proven: until then, several can have the same one.
pub async fn find_workspace(conn: &mut PgConnection, name: &str) -> sqlx::Result<Option<Uuid>> {
    sqlx::query_scalar!(
        r#"SELECT id AS "id!" FROM workspaces WHERE id = $1
           UNION
           SELECT workspace_id FROM domains WHERE name = $2 AND stage <> 'unverified'"#,
        name.parse::<Uuid>().ok(),
        name.to_lowercase()
    )
    .fetch_optional(conn)
    .await
}

/// Lets the Workspace send, for this reason, and brings its waiting
/// Deliveries forward to now. The time it was paused doesn't count towards
/// their 5 days. Returns how many there are, or nothing if it may send
/// already. The first time it was allowed is kept for good.
pub async fn allow(db: &PgPool, workspace_id: Uuid, reason: &str) -> sqlx::Result<Option<usize>> {
    let mut tx = audit::begin(db, &Actor::Operator(reason.to_owned()).into()).await?;
    let changed = sqlx::query!(
        "UPDATE workspaces
         SET sending_allowed = true,
             sending_first_allowed_at = coalesce(sending_first_allowed_at, now())
         WHERE id = $1 AND NOT sending_allowed",
        workspace_id
    )
    .execute(&mut *tx)
    .await?;
    if changed.rows_affected() == 0 {
        return Ok(None);
    }
    let waiting = sqlx::query_scalar!(
        "SELECT id FROM deliveries WHERE workspace_id = $1 AND state = 'waiting' ORDER BY id",
        workspace_id
    )
    .fetch_all(&mut *tx)
    .await?;
    // This waits for a job that is running now, which may be holding its
    // Delivery, having seen the Workspace before this commits. The job locks
    // nothing this holds, so the two can't deadlock.
    for &delivery_id in &waiting {
        jobs::queue_or_bring_forward(&mut tx, deliver::job(delivery_id, Duration::ZERO)).await?;
    }
    // Only now, since a job that is running may be waiting to write to its
    // Delivery, which this locks. One being handed over may yet go back to
    // waiting. One made or resent during the pause was held only since then.
    sqlx::query!(
        "UPDATE deliveries d
         SET trying_since = d.trying_since
                            + (now() - greatest(d.trying_since, w.sending_paused_at))
         FROM workspaces w
         WHERE w.id = $1 AND d.workspace_id = w.id AND d.state IN ('waiting', 'handing_over')",
        workspace_id
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query!(
        "UPDATE workspaces SET sending_paused_at = NULL
         WHERE id = $1 AND sending_paused_at IS NOT NULL",
        workspace_id
    )
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Some(waiting.len()))
}

/// Pauses the Workspace's sending, for this reason: new sends are refused,
/// and waiting Deliveries are held. Returns whether it could send until now.
pub async fn pause(db: &PgPool, workspace_id: Uuid, reason: &str) -> sqlx::Result<bool> {
    let mut tx = audit::begin(db, &Actor::Operator(reason.to_owned()).into()).await?;
    let changed = sqlx::query!(
        "UPDATE workspaces SET sending_allowed = false, sending_paused_at = now()
         WHERE id = $1 AND sending_allowed",
        workspace_id
    )
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(changed.rows_affected() > 0)
}
