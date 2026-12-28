//! Which raw messages the device holds, by content hash, and which it
//! wants (docs/engine.md, "Bodies").

use posthouse_protocol::Attachment;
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
    /// Whether what its attachments hold is left out until it is asked for.
    pub is_large: bool,
}

/// The most that a Message's attachments may hold together for opening it to download them too, in
/// bytes.
const LARGE: i64 = 1024 * 1024;

impl BodySource {
    fn new(mailbox_id: Uuid, hash: String, size: i64, attachments: &[Attachment]) -> BodySource {
        let sizes = attachments.iter().map(|attachment| attachment.size);
        BodySource {
            mailbox_id,
            hash,
            size,
            is_large: sizes.fold(0, i64::saturating_add) > LARGE,
        }
    }
}

/// [`Store::body_source`], in a transaction.
pub(super) fn body_source(
    conn: &Connection,
    mailbox_id: Uuid,
    message_id: Uuid,
) -> Result<Option<BodySource>> {
    Ok(attached(conn, mailbox_id, message_id)?.map(|(source, _)| source))
}

/// [`Store::attached`], in a transaction.
fn attached(
    conn: &Connection,
    mailbox_id: Uuid,
    message_id: Uuid,
) -> Result<Option<(BodySource, Vec<Attachment>)>> {
    // Of a save too that has yet to go, but not of one made after the delete.
    if is_deleted(conn, mailbox_id, message_id, None)? {
        return Ok(None);
    }
    if let Some(draft) = waiting_for(conn, mailbox_id, message_id)? {
        let source = BodySource::new(mailbox_id, draft.raw, draft.size, &draft.attachments);
        return Ok(Some((source, draft.attachments)));
    }
    let held: Option<(String, i64, String)> = conn
        .prepare_cached(
            "SELECT raw, size, attachments FROM messages WHERE mailbox_id = ?1 AND id = ?2",
        )?
        .query_row(params![mailbox_id, message_id], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })
        .optional()?;
    let Some((hash, size, attachments)) = held else {
        return Ok(None);
    };
    let attachments: Vec<Attachment> = serde_json::from_str(&attachments)?;
    let source = BodySource::new(mailbox_id, hash, size, &attachments);
    Ok(Some((source, attachments)))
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

    /// As [`Store::body_source`], with the Message's attachments.
    pub fn attached(
        &self,
        mailbox_id: Uuid,
        message_id: Uuid,
    ) -> Result<Option<(BodySource, Vec<Attachment>)>> {
        self.readers.read(|conn| {
            let conn = conn.unchecked_transaction()?;
            attached(&conn, mailbox_id, message_id)
        })
    }

    /// Whether the raw message with this hash is cached whole, or `None` if none of it is.
    pub fn has_whole_body(&self, hash: &str) -> Result<Option<bool>> {
        self.readers.read(|conn| {
            Ok(conn
                .prepare_cached("SELECT is_whole FROM bodies WHERE hash = ?1")?
                .query_row([hash], |row| row.get(0))
                .optional()?)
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
                    "SELECT m.mailbox_id, m.raw, m.size, m.attachments,
                       max(m.received_at) AS newest
                     FROM messages m JOIN mailboxes b ON b.id = m.mailbox_id
                     WHERE b.synced_version IS NOT NULL AND m.received_at >= ?1
                       AND NOT EXISTS (SELECT 1 FROM bodies WHERE hash = m.raw)
                       AND NOT EXISTS (SELECT 1 FROM draft_raws WHERE hash = m.raw)
                     GROUP BY m.raw
                     ORDER BY newest DESC, m.raw",
                )?
                .query_map([since], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
                })?
                .map(|row| {
                    let (mailbox_id, hash, size, attachments): (_, _, _, String) = row?;
                    let attachments: Vec<Attachment> = serde_json::from_str(&attachments)?;
                    Ok(BodySource::new(mailbox_id, hash, size, &attachments))
                })
                .collect::<Result<_>>()?;
            Ok(wanted)
        })
    }
}

impl Writes<'_> {
    /// As [`Store::refers_to_body`]. No Message can come to refer to it before this write ends.
    pub(crate) fn refers_to_body(&self, hash: &str) -> Result<bool> {
        refers_to_body(self.tx, hash)
    }

    /// Records that the raw message with this hash is cached, whole or without what its
    /// attachments hold. One that was whole still is.
    pub fn put_body(&self, hash: &str, is_whole: bool) -> Result<()> {
        self.tx
            .prepare_cached(
                "INSERT INTO bodies (hash, is_whole) VALUES (?1, ?2)
                 ON CONFLICT (hash) DO UPDATE SET is_whole = max(is_whole, excluded.is_whole)",
            )?
            .execute(params![hash, is_whole])?;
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
