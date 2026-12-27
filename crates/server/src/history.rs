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
//!
//! Sending is off in a new history until it is turned on, and any Delivery the
//! backup had yet to send becomes uncertain, since it may have gone since the
//! backup was made (docs/sending-mail.md).

use sqlx::{Connection, PgConnection};
use uuid::Uuid;

use crate::deliver;

/// The history the database is in, beginning one if it has just been restored.
///
/// `conn` must not be in a transaction, or a new history would wait for that to commit, and go if
/// it doesn't. It takes no other connection: if each request held one as it waited for another, as
/// many at once as the pool has would all wait until they gave up.
pub async fn current(conn: &mut PgConnection) -> sqlx::Result<Uuid> {
    match find(conn).await? {
        Some(history) => Ok(history),
        None => begin(conn).await,
    }
}

/// The history the database is in, or `None` if it has just been restored and
/// has yet to begin one.
pub(crate) async fn find(conn: &mut PgConnection) -> sqlx::Result<Option<Uuid>> {
    sqlx::query_scalar!(
        "SELECT h.id FROM histories h JOIN database_timeline() t
         ON h.system_identifier = t.system_identifier AND h.timeline = t.timeline"
    )
    .fetch_optional(conn)
    .await
}

/// Begins a history for the database's timeline. When several requests are
/// first to find it has none, they all get the one that was written, and only
/// once the Deliveries from before it are uncertain.
async fn begin(conn: &mut PgConnection) -> sqlx::Result<Uuid> {
    let mut tx = conn.begin().await?;
    let begun = sqlx::query_scalar!(
        "INSERT INTO histories (system_identifier, timeline)
         SELECT system_identifier, timeline FROM database_timeline()
         ON CONFLICT DO NOTHING
         RETURNING id"
    )
    .fetch_optional(&mut *tx)
    .await?;
    let Some(history) = begun else {
        return find(&mut tx).await?.ok_or(sqlx::Error::RowNotFound);
    };
    let restored = sqlx::query_scalar!(
        r#"SELECT EXISTS (SELECT 1 FROM histories WHERE id <> $1) AS "restored!""#,
        history
    )
    .fetch_one(&mut *tx)
    .await?;
    let uncertain = deliver::doubt_all(&mut tx).await?;
    tx.commit().await?;
    if restored {
        // An error, since Sentry emails Joel about nothing less.
        tracing::error!(
            %history,
            uncertain,
            "the database was restored: sending is off until it is turned on, and Deliveries that \
             hadn't gone by the backup are uncertain"
        );
    } else {
        tracing::info!(%history, "the database is new: sending is off until it is turned on");
    }
    Ok(history)
}
