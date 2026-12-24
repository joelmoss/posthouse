//! Mailboxes and their versions (docs/specs/sync-protocol.md, section 4).

use sqlx::{PgConnection, PgPool, Postgres, Transaction};

use crate::audit::{self, Actor};
use std::ops::{Deref, DerefMut};
use uuid::Uuid;

/// A transaction that writes to one Mailbox, and the version it stamps on
/// everything it changes.
///
/// Every write to a Mailbox goes through one, or through a [`HeldMailbox`].
/// Beginning it takes the Mailbox's next version and locks the Mailbox's row
/// until it commits or is dropped, so versions are used in the order their
/// writes commit: a Device that has seen version 6 can never later be missing a
/// change made at 5. A write has exactly one version, since everything one
/// transaction changes shares one.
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

/// A Mailbox held for a write that may turn out to change nothing, such as an
/// Action the server has seen before.
///
/// It locks the Mailbox's row as a [`MailboxWrite`] does, but takes the next
/// version only once asked for one, so a write that changes no mail nudges
/// nobody. Statements run on it as a connection, and dropping it without
/// committing undoes everything.
pub struct HeldMailbox {
    tx: Transaction<'static, Postgres>,
    mailbox_id: Uuid,
    version: i64,
    /// Whether `version` is this write's own.
    taken: bool,
}

impl HeldMailbox {
    /// Holds the Mailbox for `actor`, or returns `None` if there is no such
    /// Mailbox. Waits while another write to the same Mailbox is open.
    pub async fn begin(db: &PgPool, mailbox_id: Uuid, actor: &Actor) -> sqlx::Result<Option<Self>> {
        let mut tx = audit::begin(db, &actor.clone().into()).await?;
        let version = sqlx::query_scalar!(
            "SELECT version FROM mailboxes WHERE id = $1 FOR UPDATE",
            mailbox_id
        )
        .fetch_optional(&mut *tx)
        .await?;
        Ok(version.map(|version| Self {
            tx,
            mailbox_id,
            version,
            taken: false,
        }))
    }

    pub fn mailbox_id(&self) -> Uuid {
        self.mailbox_id
    }

    /// The Mailbox's version, as this write leaves it.
    pub fn version(&self) -> i64 {
        self.version
    }

    /// The version to stamp on everything this write changes, which the first
    /// call takes.
    pub async fn take_version(&mut self) -> sqlx::Result<i64> {
        if !self.taken {
            self.version = sqlx::query_scalar!(
                "UPDATE mailboxes SET version = version + 1 WHERE id = $1 RETURNING version",
                self.mailbox_id
            )
            .fetch_one(&mut *self.tx)
            .await?;
            self.taken = true;
        }
        Ok(self.version)
    }

    pub async fn commit(self) -> sqlx::Result<()> {
        self.tx.commit().await
    }
}

impl Deref for HeldMailbox {
    type Target = PgConnection;

    fn deref(&self) -> &PgConnection {
        &self.tx
    }
}

impl DerefMut for HeldMailbox {
    fn deref_mut(&mut self) -> &mut PgConnection {
        &mut self.tx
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
