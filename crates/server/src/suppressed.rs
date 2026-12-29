//! The addresses a Workspace can't send to, since our own outbound Postfix reported that they
//! don't exist (docs/sending-mail.md, "Suppressed addresses").
//!
//! Only filing a report that came by Postfix's own way adds one (`delivery_report`), and only an
//! operator clears one. Case is ignored, by the rule that a message's recipients are told apart by
//! ([`ignoring_case`]), and never by Postgres's.

use std::collections::HashSet;
use std::fmt;

use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use crate::address::ignoring_case;
use crate::audit::{self, Acting};

/// Whether another server's refusal of a recipient by name says that the address doesn't exist. Our
/// own port 25 is another server to Postfix. A reason of Postfix's own, with no reply to go by,
/// says nothing of the address, and nor does a 5.0.0 or a full mailbox.
pub(crate) fn doesnt_exist(status: &str, reply_code: Option<i16>) -> bool {
    matches!(status, "5.1.1" | "5.1.10")
        && reply_code.is_some_and(|code| (500..600).contains(&code))
}

/// Adds these to the Workspace's, but for any that is there already, in the transaction that files
/// the report. It waits for every send of the Workspace that has begun ([`among`]), and one that
/// begins later waits for this. So once this commits, no new Delivery goes to them.
pub(crate) async fn add(
    conn: &mut PgConnection,
    workspace_id: Uuid,
    addresses: &[String],
) -> sqlx::Result<()> {
    sqlx::query!(
        "SELECT 1 AS one FROM workspaces WHERE id = $1 FOR NO KEY UPDATE",
        workspace_id
    )
    .fetch_optional(&mut *conn)
    .await?;
    let addresses: Vec<String> = addresses.iter().map(|a| ignoring_case(a)).collect();
    sqlx::query!(
        "INSERT INTO suppressed_addresses (workspace_id, address)
         SELECT $1, address FROM unnest($2::text[]) AS address
         ON CONFLICT DO NOTHING",
        workspace_id,
        &addresses
    )
    .execute(conn)
    .await?;
    Ok(())
}

/// Which of these the Workspace can't send to, in their order and as they are here. Whoever makes a
/// Delivery by the answer takes the Workspace's row first, in a statement of its own, since this
/// sees only what had been committed as it began.
pub(crate) async fn among(
    conn: &mut PgConnection,
    workspace_id: Uuid,
    recipients: &[String],
) -> sqlx::Result<Vec<String>> {
    let lower: Vec<String> = recipients.iter().map(|r| ignoring_case(r)).collect();
    let found: HashSet<String> = sqlx::query_scalar!(
        "SELECT address FROM suppressed_addresses WHERE workspace_id = $1 AND address = ANY($2)",
        workspace_id,
        &lower
    )
    .fetch_all(conn)
    .await?
    .into_iter()
    .collect();
    let both = recipients.iter().zip(&lower);
    Ok(both
        .filter(|(_, lower)| found.contains(*lower))
        .map(|(recipient, _)| recipient.clone())
        .collect())
}

/// One of a Workspace's, for the operator's screen and nowhere else.
pub struct Suppressed {
    pub id: Uuid,
    pub address: String,
    /// In UTC.
    pub since: String,
}

/// As `list-suppressed` lists it.
impl fmt::Display for Suppressed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}  since {} UTC", self.address, self.since)
    }
}

/// The Workspace's, the oldest first.
pub async fn list(db: &PgPool, workspace_id: Uuid) -> sqlx::Result<Vec<Suppressed>> {
    let mut conn = db.acquire().await?;
    page(&mut conn, workspace_id, None, 0, "YYYY-MM-DD HH24:MI:SS").await
}

/// Up to `limit` of the Workspace's, the oldest first. `times` is how to write a time, as
/// Postgres's `to_char` takes it.
pub(crate) async fn page(
    conn: &mut PgConnection,
    workspace_id: Uuid,
    limit: Option<i64>,
    offset: i64,
    times: &str,
) -> sqlx::Result<Vec<Suppressed>> {
    sqlx::query_as!(
        Suppressed,
        r#"SELECT id, address, to_char(suppressed_at AT TIME ZONE 'UTC', $4) AS "since!"
           FROM suppressed_addresses WHERE workspace_id = $1 ORDER BY suppressed_at, address
           LIMIT $2 OFFSET $3"#,
        workspace_id,
        limit,
        offset,
        times
    )
    .fetch_all(conn)
    .await
}

/// How many of the Workspace's come before this one in [`page`], or nothing if it isn't there.
pub(crate) async fn position(
    conn: &mut PgConnection,
    workspace_id: Uuid,
    id: Uuid,
) -> sqlx::Result<Option<i64>> {
    sqlx::query_scalar!(
        r#"SELECT (SELECT count(*) FROM suppressed_addresses b
                   WHERE b.workspace_id = a.workspace_id
                     AND (b.suppressed_at, b.address) < (a.suppressed_at, a.address)) AS "before!"
           FROM suppressed_addresses a WHERE a.workspace_id = $1 AND a.id = $2"#,
        workspace_id,
        id
    )
    .fetch_optional(conn)
    .await
}

/// Which of a Workspace's to clear.
#[derive(Clone, Copy)]
pub enum Which<'a> {
    Address(&'a str),
    /// The one with this ID. An address that is suppressed again once it was cleared has another.
    Id(Uuid),
}

/// Lets the Workspace send to this address again, as `acting` says, which gives the reason. The
/// audit trail keeps that without the address. Returns whether it was one of the Workspace's.
pub async fn clear(
    db: &PgPool,
    workspace_id: Uuid,
    which: Which<'_>,
    acting: &Acting<'_>,
) -> sqlx::Result<bool> {
    let (address, id) = match which {
        Which::Address(address) => (Some(ignoring_case(address)), None),
        Which::Id(id) => (None, Some(id)),
    };
    let mut tx = audit::begin(db, acting).await?;
    let cleared = sqlx::query!(
        "DELETE FROM suppressed_addresses WHERE workspace_id = $1 AND (address = $2 OR id = $3)",
        workspace_id,
        address,
        id
    )
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(cleared.rows_affected() > 0)
}

#[cfg(test)]
mod tests {
    use super::doesnt_exist;

    #[test]
    fn only_another_servers_word_that_it_doesnt_exist_counts() {
        for (status, reply_code) in [("5.1.1", 550), ("5.1.1", 554), ("5.1.10", 556)] {
            assert!(doesnt_exist(status, Some(reply_code)), "{status}");
        }
        for (status, reply_code) in [
            // Postfix's own, with no reply.
            ("5.1.1", None),
            ("5.1.10", None),
            // For now.
            ("5.1.1", Some(450)),
            ("4.1.1", Some(450)),
            ("4.4.1", None),
            // A full mailbox, one turned off, spam, no reason given, and no way there.
            ("5.2.2", Some(552)),
            ("5.2.1", Some(550)),
            ("5.7.1", Some(550)),
            ("5.0.0", Some(550)),
            ("5.4.4", None),
            ("5.4.1", Some(550)),
            // Its domain, and what only begins the same.
            ("5.1.2", Some(550)),
            ("5.1.11", Some(550)),
            ("5.1.100", Some(550)),
        ] {
            assert!(!doesnt_exist(status, reply_code), "{status} {reply_code:?}");
        }
    }
}
