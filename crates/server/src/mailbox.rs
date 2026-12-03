//! Mailboxes and their versions (docs/specs/sync-protocol.md, section 4).

use sqlx::{PgConnection, PgPool, Postgres, Transaction};

use crate::audit::{self, Actor};
use std::ops::{Deref, DerefMut};
use uuid::Uuid;

/// A transaction that writes to one Mailbox, and the version it stamps on
/// everything it changes.
///
/// Every write to a Mailbox goes through one. Beginning it takes the Mailbox's
/// next version and locks the Mailbox's row until it commits or is dropped, so
/// versions are used in the order their writes commit: a Device that has seen
/// version 6 can never later be missing a change made at 5. A write has exactly
/// one version, since everything one transaction changes shares one.
///
/// Statements run on it as a connection (`.execute(&mut *write)`). Dropping it
/// without committing undoes everything, the version included.
pub struct MailboxWrite {
    tx: Transaction<'static, Postgres>,
    mailbox_id: Uuid,
    version: i64,
}

impl MailboxWrite {
    /// Begins a write to the Mailbox by `actor`, or returns `None` if there is
    /// no such Mailbox. Waits while another write to the same Mailbox is open.
    pub async fn begin(db: &PgPool, mailbox_id: Uuid, actor: &Actor) -> sqlx::Result<Option<Self>> {
        let mut tx = audit::begin(db, &actor.clone().into()).await?;
        let version = sqlx::query_scalar!(
            "UPDATE mailboxes SET version = version + 1 WHERE id = $1 RETURNING version",
            mailbox_id
        )
        .fetch_optional(&mut *tx)
        .await?;
        Ok(version.map(|version| Self {
            tx,
            mailbox_id,
            version,
        }))
    }

    pub fn mailbox_id(&self) -> Uuid {
        self.mailbox_id
    }

    /// The version to stamp on everything this write changes.
    pub fn version(&self) -> i64 {
        self.version
    }

    pub async fn commit(self) -> sqlx::Result<()> {
        self.tx.commit().await
    }
}

impl Deref for MailboxWrite {
    type Target = PgConnection;

    fn deref(&self) -> &PgConnection {
        &self.tx
    }
}

impl DerefMut for MailboxWrite {
    fn deref_mut(&mut self) -> &mut PgConnection {
        &mut self.tx
    }
}
