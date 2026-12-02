//! Mailboxes and their versions (docs/specs/sync-protocol.md, section 4).

use sqlx::PgConnection;
use uuid::Uuid;

/// Takes the Mailbox's next version for the transaction `conn` is in, or
/// `None` if there is no such Mailbox.
///
/// Every write to a Mailbox calls this, and stamps everything it changes with
/// the version returned. Everything one transaction writes shares one version,
/// so asking again in the same transaction returns the same one.
///
/// It locks the Mailbox's row until the transaction ends, so versions are used
/// in the order their transactions commit: a Device that has seen version 6
/// can never later be missing a change made at 5.
pub async fn next_version(conn: &mut PgConnection, mailbox_id: Uuid) -> sqlx::Result<Option<i64>> {
    sqlx::query_scalar!(
        "UPDATE mailboxes
         SET version = CASE WHEN version_xact = pg_current_xact_id() THEN version
                            ELSE version + 1 END,
             version_xact = pg_current_xact_id()
         WHERE id = $1
         RETURNING version",
        mailbox_id
    )
    .fetch_optional(conn)
    .await
}
