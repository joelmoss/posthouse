//! Which text of a draft a change of its Labels is for (docs/engine.md, "Drafts").
//!
//! Two Macs, or two windows, can each have a text of their own for one Message. A change of Labels
//! names the raw message that it was meant for, and the server passes over the draft if it has
//! another. So nothing done to one of them lands on the other, whatever order the server hears it
//! all in.

use rusqlite::{Connection, OptionalExtension, params};
use uuid::Uuid;

use super::drafts::messages_now;
use super::outbox::{Position, RESULT_HERE};
use super::{Result, Writes};

/// How many changes to drafts are remembered, for an undo.
const MEANT_KEPT: i64 = 1000;

/// A Message that a change of Labels is for.
pub(super) struct Meant {
    pub(super) message_id: Uuid,
    /// The raw message it is to have. If this isn't known, a draft is to say what it showed.
    pub(super) raw: Option<String>,
}

/// A save that the store's copy of the draft doesn't hold yet.
struct Save {
    position: Position,
    base: Option<String>,
    raw: String,
}

/// The raw messages that a draft has here, by their hashes.
pub(super) struct Texts {
    /// The store's copy of the server's, and where the outbox stood when another Device's came.
    held: Option<(String, Position)>,
    /// In order.
    saves: Vec<Save>,
}

impl Texts {
    pub(super) fn of(conn: &Connection, mailbox_id: Uuid, message_id: Uuid) -> Result<Texts> {
        let held = conn
            .prepare_cached(
                "SELECT raw, raw_since FROM messages WHERE mailbox_id = ?1 AND id = ?2",
            )?
            .query_row(params![mailbox_id, message_id], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .optional()?;
        let saves = conn
            .prepare_cached(&format!(
                "SELECT d.position, o.action ->> 'base_raw', d.raw
                 FROM outbox_drafts d JOIN outbox o ON o.position = d.position
                 LEFT JOIN messages m ON m.mailbox_id = d.mailbox_id AND m.id = d.message_id
                 WHERE d.mailbox_id = ?1 AND d.message_id = ?2 AND d.draft IS NULL
                   AND coalesce({RESULT_HERE} > m.version, 1)
                 ORDER BY d.position"
            ))?
            .query_map(params![mailbox_id, message_id], |row| {
                Ok(Save {
                    position: row.get(0)?,
                    base: row.get(1)?,
                    raw: row.get(2)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(Texts { held, saves })
    }

    /// Whether the draft has this one, or gets it from a save that waits, and no save that waits is
    /// to take its place.
    pub(super) fn has(&self, raw: &str) -> bool {
        let saved = self.saves.iter().rposition(|save| save.raw == raw);
        let is_held = self.held.as_ref().is_some_and(|(held, _)| held == raw);
        let later = &self.saves[saved.map_or(0, |at| at + 1)..];
        (saved.is_some() || is_held)
            && !later
                .iter()
                .any(|save| save.base.as_deref() == Some(raw) && save.raw != raw)
    }

    /// What the draft showed `as_of` this position, or now, or what was saved here in its place
    /// since. `None` if another Device's text has taken its place.
    pub(super) fn chosen(&self, as_of: Option<Position>) -> Option<&str> {
        let is_before = |position: Position| as_of.is_none_or(|as_of| position <= as_of);
        let shown = self.saves.iter().rposition(|save| is_before(save.position));
        let (mut text, later) = match shown {
            Some(at) => (&self.saves[at].raw, &self.saves[at + 1..]),
            None => {
                let held = self.held.as_ref().filter(|(_, since)| is_before(*since));
                (&held?.0, &self.saves[..])
            }
        };
        for save in later {
            if save.base.as_ref() == Some(text) {
                text = &save.raw;
            }
        }
        Some(text)
    }
}

/// The Message and the text that the change named by `at` was for in this one, as they are by now.
fn meant(
    conn: &Connection,
    mailbox_id: Uuid,
    message_id: Uuid,
    at: Position,
) -> Result<Option<(Uuid, String)>> {
    Ok(conn
        .prepare_cached(
            "SELECT message_id, raw FROM drafts_meant
             WHERE at = ?1 AND mailbox_id = ?2 AND named = ?3",
        )?
        .query_row(params![at, mailbox_id, message_id], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .optional()?)
}

/// What a change of Labels to these Messages is for, if they were what the person meant `as_of` an
/// earlier position. Not those whose text has gone, since another Device's has taken its place.
pub(super) fn meant_by(
    conn: &Connection,
    mailbox_id: Uuid,
    message_ids: &[Uuid],
    as_of: Option<Position>,
) -> Result<Vec<Meant>> {
    let message_ids = message_ids.iter().copied();
    let Some(at) = as_of else {
        let now = message_ids.map(|message_id| Meant {
            message_id,
            raw: None,
        });
        return Ok(now.collect());
    };
    let mut found: Vec<Meant> = Vec::new();
    for named in message_ids {
        let one = match meant(conn, mailbox_id, named, at)? {
            Some((message_id, raw)) => {
                let has = Texts::of(conn, mailbox_id, message_id)?.has(&raw);
                has.then_some(Meant {
                    message_id,
                    raw: Some(raw),
                })
            }
            None => {
                let now = messages_now(conn, mailbox_id, &[named], at)?.pop();
                now.map(|message_id| Meant {
                    message_id,
                    raw: None,
                })
            }
        };
        // The server may have kept one as another that the change was for too.
        found.extend(one.filter(|one| found.iter().all(|f| f.message_id != one.message_id)));
    }
    Ok(found)
}

impl Writes<'_> {
    /// Notes what the change named by `at` was for in these drafts.
    pub(super) fn note_meant(
        &self,
        mailbox_id: Uuid,
        at: Position,
        drafts: &[(Uuid, String)],
    ) -> Result<()> {
        let mut note = self.tx.prepare_cached(
            "INSERT OR IGNORE INTO drafts_meant (at, mailbox_id, named, message_id, raw)
             VALUES (?1, ?2, ?3, ?3, ?4)",
        )?;
        for (message_id, raw) in drafts {
            note.execute(params![at, mailbox_id, message_id, raw])?;
        }
        let oldest: Option<Position> = self
            .tx
            .prepare_cached(
                "SELECT DISTINCT at FROM drafts_meant ORDER BY at DESC LIMIT 1 OFFSET ?1",
            )?
            .query_row([MEANT_KEPT], |row| row.get(0))
            .optional()?;
        match oldest {
            Some(oldest) => self.forget_undos("drafts_meant", "at", "at <= ?1", [oldest]),
            None => Ok(()),
        }
    }

    /// The draft was saved here as `to` in the place of `from`, so an undo of what was done to it
    /// is for that.
    pub(super) fn follow_text(
        &self,
        mailbox_id: Uuid,
        message_id: Uuid,
        from: &str,
        to: &str,
    ) -> Result<()> {
        self.tx
            .prepare_cached(
                "UPDATE drafts_meant SET raw = ?4
                 WHERE mailbox_id = ?1 AND message_id = ?2 AND raw = ?3",
            )?
            .execute(params![mailbox_id, message_id, from, to])?;
        Ok(())
    }

    /// The save of `from` at this position is of `to` instead, or it was given up and the draft is
    /// `to` still. What was done to the draft since is for that, and so is an undo.
    ///
    /// Whoever deleted it for good saw what it said, so that is for `to` only if `is_same`: it says
    /// the same, and differs in its `Message-ID` alone.
    pub(super) fn replace_text(
        &self,
        mailbox_id: Uuid,
        message_id: Uuid,
        position: Position,
        from: &str,
        to: &str,
        is_same: bool,
    ) -> Result<()> {
        let path = format!("$.drafts.\"{message_id}\"");
        self.tx
            .prepare_cached(
                "UPDATE outbox SET action = json_set(action, ?4, ?6)
                 WHERE position IN (SELECT position FROM outbox_messages
                                    WHERE mailbox_id = ?1 AND message_id = ?2 AND position > ?3)
                   AND action ->> ?4 = ?5
                   AND (?7 OR action ->> 'type' <> 'delete_forever')",
            )?
            .execute(params![
                mailbox_id, message_id, position, path, from, to, is_same
            ])?;
        self.follow_text(mailbox_id, message_id, from, to)
    }

    /// The server kept these texts of `old`, saved here, in the Message `new`.
    pub(super) fn move_texts(
        &self,
        mailbox_id: Uuid,
        old: Uuid,
        new: Uuid,
        raws: &[String],
    ) -> Result<()> {
        let mut moved = self.tx.prepare_cached(
            "UPDATE drafts_meant SET message_id = ?3
             WHERE mailbox_id = ?1 AND message_id = ?2 AND raw = ?4",
        )?;
        for raw in raws {
            moved.execute(params![mailbox_id, old, new, raw])?;
        }
        Ok(())
    }
}

/// What these Messages are by now, which the change `at` this position was for.
pub(super) fn messages_meant(
    conn: &Connection,
    mailbox_id: Uuid,
    message_ids: &[Uuid],
    at: Position,
) -> Result<Vec<Uuid>> {
    let meant = meant_by(conn, mailbox_id, message_ids, Some(at))?;
    Ok(meant.into_iter().map(|meant| meant.message_id).collect())
}
