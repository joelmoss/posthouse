//! Whether the server sends, and whether a Workspace may (docs/sending-mail.md).
//! Neither does until an operator command says so. Each command takes a reason,
//! which the audit trail keeps as the actor.

use std::time::Duration;

use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use crate::audit::{self, Actor};
use crate::{deliver, history, jobs};

/// Whether sending is on in the history the database is in.
pub async fn is_on(db: &PgPool) -> sqlx::Result<bool> {
    sqlx::query_scalar!(r#"SELECT sending_is_on() AS "on!""#)
        .fetch_one(db)
        .await
}

/// Turns sending on in the history the database is in, for this reason, and
/// brings every waiting Delivery forward to now. Their 5 days begin now too,
/// since sending was off for as long as they have waited. Returns how many
/// there are, or nothing if it was on already.
pub async fn turn_on(db: &PgPool, reason: &str) -> sqlx::Result<Option<usize>> {
    // If the database was just restored, this makes its older Deliveries
    // uncertain first.
    let history = history::current(&mut *db.acquire().await?).await?;
    let mut tx = audit::begin(db, &Actor::Operator(reason.to_owned()).into()).await?;
    let turned = sqlx::query!(
        "INSERT INTO sending_histories (history_id) VALUES ($1) ON CONFLICT DO NOTHING",
        history
    )
    .execute(&mut *tx)
    .await?;
    if turned.rows_affected() == 0 {
        return Ok(None);
    }
    let waiting =
        sqlx::query_scalar!("SELECT id FROM deliveries WHERE state = 'waiting' ORDER BY id")
            .fetch_all(&mut *tx)
            .await?;
    // Before the Deliveries are locked, as in `allow`.
    bring_forward(&mut tx, &waiting).await?;
    sqlx::query!("UPDATE deliveries SET trying_since = now() WHERE state = 'waiting'")
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(Some(waiting.len()))
}

/// Makes these Deliveries' jobs due now. Each waits for a run of its job, which
/// may be waiting to write to the Delivery, or to share its Domain's row. So
/// the transaction must hold neither.
pub(crate) async fn bring_forward(
    conn: &mut PgConnection,
    deliveries: &[Uuid],
) -> sqlx::Result<()> {
    for &delivery_id in deliveries {
        jobs::queue_or_bring_forward(conn, deliver::job(delivery_id, Duration::ZERO)).await?;
    }
    Ok(())
}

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
    bring_forward(&mut tx, &waiting).await?;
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
