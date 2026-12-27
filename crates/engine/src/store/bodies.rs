//! Which raw messages the device holds, by content hash, and which it
//! wants (docs/engine.md, "Bodies").

use rusqlite::{Connection, OptionalExtension, params};
use uuid::Uuid;

use super::drafts::waiting_for;
use super::outbox::is_deleted;
use super::{Result, Store, Writes};

/// Where a Message's raw message comes from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BodySource {
    pub mailbox_id: Uuid,
    /// The content hash of the raw message.
    pub hash: String,
    /// The raw message's size, in bytes.
    pub size: i64,
}

/// [`Store::body_source`], in a transaction.
pub(super) fn body_source(
    conn: &Connection,
    mailbox_id: Uuid,
    message_id: Uuid,
) -> Result<Option<BodySource>> {
    // Of a save too that has yet to go, but not of one made after the delete.
    if is_deleted(conn, mailbox_id, message_id, None)? {
        return Ok(None);
    }
    if let Some(draft) = waiting_for(conn, mailbox_id, message_id)? {
        return Ok(Some(BodySource {
            mailbox_id,
            hash: draft.raw,
            size: draft.size,
        }));
    }
    Ok(conn
        .prepare_cached("SELECT raw, size FROM messages WHERE mailbox_id = ?1 AND id = ?2")?
        .query_row(params![mailbox_id, message_id], |row| {
            Ok(BodySource {
                mailbox_id,
                hash: row.get(0)?,
                size: row.get(1)?,
            })
        })
        .optional()?)
}

fn refers_to_body(conn: &Connection, hash: &str) -> Result<bool> {
    Ok(conn
        .prepare_cached("SELECT 1 FROM messages WHERE raw = ?1 LIMIT 1")?
        .exists([hash])?)
}

impl Store {
    /// Where the Message's raw message comes from, or `None` if the Mailbox has no Message with
    /// this ID, or it was deleted for good here. A Device chooses the ID of a draft, so another
    /// Mailbox may have one too. For a draft with a save waiting, that is the save's, which
    /// [`Store::draft_raw`] holds.
    pub fn body_source(&self, mailbox_id: Uuid, message_id: Uuid) -> Result<Option<BodySource>> {
        self.readers.read(|conn| {
            let conn = conn.unchecked_transaction()?;
            body_source(&conn, mailbox_id, message_id)
        })
    }

    /// Whether the raw message with this hash is cached.
    pub fn has_body(&self, hash: &str) -> Result<bool> {
        self.readers.read(|conn| {
            let found = conn
                .prepare_cached("SELECT 1 FROM bodies WHERE hash = ?1")?
                .query_row([hash], |_| Ok(()))
                .optional()?;
            Ok(found.is_some())
        })
    }

    /// Whether any Message refers to this hash.
    pub fn refers_to_body(&self, hash: &str) -> Result<bool> {
        self.readers.read(|conn| refers_to_body(conn, hash))
    }

    /// The raw messages not cached of Messages received at or after
    /// `since`, in Mailboxes whose first sync has finished: newest first,
    /// each hash once.
    pub fn bodies_wanted(&self, since: &str) -> Result<Vec<BodySource>> {
        self.readers.read(|conn| {
            // With max(), SQLite takes the other columns from the newest row.
            let wanted = conn
                .prepare_cached(
                    "SELECT m.mailbox_id, m.raw, m.size, max(m.received_at) AS newest
                     FROM messages m JOIN mailboxes b ON b.id = m.mailbox_id
                     WHERE b.synced_version IS NOT NULL AND m.received_at >= ?1
                       AND NOT EXISTS (SELECT 1 FROM bodies WHERE hash = m.raw)
                       AND NOT EXISTS (SELECT 1 FROM draft_raws WHERE hash = m.raw)
                     GROUP BY m.raw
                     ORDER BY newest DESC, m.raw",
                )?
                .query_map([since], |row| {
                    Ok(BodySource {
                        mailbox_id: row.get(0)?,
                        hash: row.get(1)?,
                        size: row.get(2)?,
                    })
                })?
                .collect::<rusqlite::Result<_>>()?;
            Ok(wanted)
        })
    }
}

impl Writes<'_> {
    /// As [`Store::refers_to_body`]. No Message can come to refer to it before this write ends.
    pub(crate) fn refers_to_body(&self, hash: &str) -> Result<bool> {
        refers_to_body(self.tx, hash)
    }

    /// Records that the raw message with this hash is cached.
    pub fn put_body(&self, hash: &str) -> Result<()> {
        self.tx
            .prepare_cached("INSERT OR IGNORE INTO bodies (hash) VALUES (?1)")?
            .execute([hash])?;
        Ok(())
    }

    /// Forgets every cached raw message no Message refers to, and returns
    /// their hashes, so their files can be deleted.
    pub fn remove_unreferenced_bodies(&self) -> Result<Vec<String>> {
        let hashes = self
            .tx
            .prepare_cached(
                "SELECT hash FROM bodies b
                 WHERE NOT EXISTS (SELECT 1 FROM messages WHERE raw = b.hash)",
            )?
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<Vec<String>>>()?;
        for hash in &hashes {
            self.tx
                .prepare_cached("DELETE FROM bodies WHERE hash = ?1")?
                .execute(params![hash])?;
        }
        Ok(hashes)
    }
}
