//! Which history the database is in (docs/specs/sync-protocol.md, section 4,
//! and docs/adr/0026).
//!
//! A database restored from a backup goes back to an earlier version of each
//! Mailbox, and then uses the same version numbers again for other changes.
//! So a version means something only within one history, and a restore begins
//! a new one.
//!
//! Nobody has to say that a restore happened. Postgres begins a new timeline
//! at the end of every recovery, so a database whose timeline has no row in
//! `histories` has just been restored, and gets a new, random history.

use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

/// The history the database is in, beginning one if it has just been
/// restored. `conn` may be in a read-only transaction: a new history is
/// written through `db`.
pub async fn current(conn: &mut PgConnection, db: &PgPool) -> sqlx::Result<Uuid> {
    match find(conn).await? {
        Some(history) => Ok(history),
        None => begin(db).await,
    }
}

async fn find(conn: &mut PgConnection) -> sqlx::Result<Option<Uuid>> {
    sqlx::query_scalar!(
        "SELECT h.id FROM histories h JOIN database_timeline() t
         ON h.system_identifier = t.system_identifier AND h.timeline = t.timeline"
    )
    .fetch_optional(conn)
    .await
}

/// Begins a history for the database's timeline. When several requests are
/// first to find it has none, they all get the one that was written.
async fn begin(db: &PgPool) -> sqlx::Result<Uuid> {
    let mut conn = db.acquire().await?;
    let begun = sqlx::query_scalar!(
        "INSERT INTO histories (system_identifier, timeline)
         SELECT system_identifier, timeline FROM database_timeline()
         ON CONFLICT DO NOTHING
         RETURNING id"
    )
    .fetch_optional(&mut *conn)
    .await?;
    if let Some(history) = begun {
        tracing::info!(%history, "a new history begins: the database is new or was restored");
        return Ok(history);
    }
    find(&mut conn).await?.ok_or(sqlx::Error::RowNotFound)
}
