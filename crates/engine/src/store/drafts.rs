//! Drafts written on this Device (docs/engine.md, "Drafts").
//!
//! What a person types goes in `drafts` at once. Saving builds the raw message and queues a
//! `save_draft`, whose Message is laid over the server's until it has synced, as the rest of the
//! outbox is.

use posthouse_mime::{Draft, build_draft, read_draft};
use posthouse_protocol::{Action, Change, LabelRole, MAX_RAW_BYTES, Message, SavedAs};
use rusqlite::{Connection, OptionalExtension, Row, params};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use uuid::Uuid;

use super::outbox::{RESULT_HERE, Shown};
use super::reads::system_label;
use super::{Error, Result, Store, Writes, role_name};

/// What a person types into a draft. Recipients are people between commas, semicolons or line
/// breaks, finished or not.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DraftContent {
    pub to: String,
    pub cc: String,
    pub bcc: String,
    pub subject: String,
    pub text: String,
}

impl DraftContent {
    fn is_empty(&self) -> bool {
        *self == DraftContent::default()
    }
}

/// A draft to go on writing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpenDraft {
    /// What to call it by from now on, whatever becomes of its Message.
    pub id: Uuid,
    pub content: DraftContent,
}

/// How far a draft has got.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DraftState {
    /// The Message it is now.
    pub message_id: Uuid,
    pub place: DraftPlace,
    /// Whether it shows in the Mailbox, so that it can be opened from there again.
    pub is_listed: bool,
    pub in_trash: bool,
}

/// Where all that has been typed into a draft is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DraftPlace {
    /// On the server.
    Server,
    /// Here, on its way to the server as soon as that can be reached.
    Waiting,
    /// Here alone, until it is saved: it was never saved, it is too large, the server rejected the
    /// save, or its Mailbox has gone.
    Here,
}

/// What a draft shows that the server has yet to hear of: only its Drafts label, and it is Read, as
/// the server makes it.
pub(super) fn shown_new(conn: &Connection, mailbox_id: Uuid) -> Result<Shown> {
    Ok(Shown {
        version: 0,
        read: true,
        starred: false,
        answered: false,
        labels: system_label(conn, mailbox_id, LabelRole::Drafts)?
            .into_iter()
            .collect(),
    })
}

/// What each draft `which` picks says, given the Mailbox and `id`, in the latest save in the outbox
/// that the server's copy doesn't hold yet. It has no Labels or Flags, and its `thread_id` is where
/// it shows.
fn waiting(conn: &Connection, mailbox_id: Uuid, which: &str, id: Uuid) -> Result<Vec<Message>> {
    let mut saves = conn.prepare_cached(&format!(
        "SELECT d.message_id, d.message, m.thread_id, m.version, {RESULT_HERE}
         FROM outbox_drafts d
         JOIN outbox o ON o.position = d.position
         LEFT JOIN messages m ON m.mailbox_id = d.mailbox_id AND m.id = d.message_id
         WHERE d.mailbox_id = ?1 AND {which}
         ORDER BY d.position"
    ))?;
    let mut rows = saves.query(params![mailbox_id, id])?;
    let mut latest: HashMap<Uuid, Message> = HashMap::new();
    while let Some(row) = rows.next()? {
        let id: Uuid = row.get(0)?;
        let thread_id: Option<Uuid> = row.get(2)?;
        let (held, result): (Option<i64>, Option<i64>) = (row.get(3)?, row.get(4)?);
        // The server's copy has it already, and may have what another Device saved after it.
        if held
            .zip(result)
            .is_some_and(|(held, result)| held >= result)
        {
            latest.remove(&id);
            continue;
        }
        let mut message: Message = serde_json::from_str(&row.get::<_, String>(1)?)?;
        message.id = id;
        // The server gives a new draft a Thread with its own ID.
        message.thread_id = thread_id.unwrap_or(id);
        latest.insert(id, message);
    }
    Ok(latest.into_values().collect())
}

/// The saves waiting for any draft that shows in the Thread.
pub(super) fn waiting_in_thread(
    conn: &Connection,
    mailbox_id: Uuid,
    thread_id: Uuid,
) -> Result<Vec<Message>> {
    waiting(
        conn,
        mailbox_id,
        "coalesce(m.thread_id, d.message_id) = ?2",
        thread_id,
    )
}

/// The save waiting for this draft, if there is one.
pub(super) fn waiting_for(
    conn: &Connection,
    mailbox_id: Uuid,
    message_id: Uuid,
) -> Result<Option<Message>> {
    Ok(waiting(conn, mailbox_id, "d.message_id = ?2", message_id)?.pop())
}

/// A row of `drafts`.
struct Written {
    id: Uuid,
    mailbox_id: Uuid,
    message_id: Uuid,
    draft: Draft,
    raw: Option<String>,
    edited: bool,
    /// Whether another Device has saved it since `raw`.
    outdated: bool,
}

const WRITTEN: &str = r#"SELECT id, mailbox_id, message_id, "from", "to", cc, bcc, subject, text,
    date, message_id_header, raw, edited, outdated FROM drafts"#;

impl Written {
    fn read(row: &Row<'_>) -> rusqlite::Result<Written> {
        Ok(Written {
            id: row.get(0)?,
            mailbox_id: row.get(1)?,
            message_id: row.get(2)?,
            draft: Draft {
                from: row.get(3)?,
                to: row.get(4)?,
                cc: row.get(5)?,
                bcc: row.get(6)?,
                subject: row.get(7)?,
                text: row.get(8)?,
                date: row.get(9)?,
                message_id: row.get(10)?,
            },
            raw: row.get(11)?,
            edited: row.get(12)?,
            outdated: row.get(13)?,
        })
    }

    fn by_id(conn: &Connection, mailbox_id: Uuid, id: Uuid) -> Result<Option<Written>> {
        Ok(conn
            .prepare_cached(&format!("{WRITTEN} WHERE id = ?1 AND mailbox_id = ?2"))?
            .query_row(params![id, mailbox_id], Written::read)
            .optional()?)
    }

    fn by_message(conn: &Connection, mailbox_id: Uuid, id: Uuid) -> Result<Option<Written>> {
        Ok(conn
            .prepare_cached(&format!(
                "{WRITTEN} WHERE mailbox_id = ?1 AND message_id = ?2
                 ORDER BY edited DESC, rowid DESC LIMIT 1"
            ))?
            .query_row(params![mailbox_id, id], Written::read)
            .optional()?)
    }

    fn content(&self) -> DraftContent {
        content(&self.draft)
    }

    /// Whether it is still what the draft holds: nothing newer has come from the server.
    fn is_current(&self, conn: &Connection) -> Result<bool> {
        if self.edited || waiting_for(conn, self.mailbox_id, self.message_id)?.is_some() {
            return Ok(true);
        }
        let current = conn
            .prepare_cached(
                "SELECT 1 FROM messages WHERE mailbox_id = ?1 AND id = ?2 AND raw = ?3",
            )?
            .exists(params![self.mailbox_id, self.message_id, self.raw])?;
        Ok(current)
    }
}

/// Whether the Message can be written on: it shows as a draft, and isn't in Trash.
fn is_open_draft(conn: &Connection, mailbox_id: Uuid, message_id: Uuid) -> Result<bool> {
    let Some(shown) = super::outbox::shown(conn, mailbox_id, message_id)? else {
        return Ok(false);
    };
    let has = |role| -> Result<bool> {
        let label = system_label(conn, mailbox_id, role)?;
        Ok(label.is_some_and(|label| shown.labels.contains(&label)))
    };
    Ok(has(LabelRole::Drafts)? && !has(LabelRole::Trash)?)
}

fn content(draft: &Draft) -> DraftContent {
    DraftContent {
        to: draft.to.clone(),
        cc: draft.cc.clone(),
        bcc: draft.bcc.clone(),
        subject: draft.subject.clone(),
        text: draft.text.clone(),
    }
}

fn hash_of(raw: &[u8]) -> String {
    let hash = Sha256::digest(raw);
    hash.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// A new `Message-ID`, at the sender's domain.
fn new_header(from: &str) -> String {
    let domain = from.rsplit_once('@').map(|(_, domain)| domain);
    let domain = domain.unwrap_or("posthouse.email").trim_end_matches('>');
    // Random: every recipient sees it, and it says nothing of when the draft was begun.
    format!("{}@{domain}", Uuid::new_v4())
}

/// What the server will say of the raw message.
fn message_of(raw: &[u8], hash: &str, message_id: Uuid, now: i64) -> Message {
    let parsed = posthouse_mime::parse(raw);
    let now = std::time::Duration::from_secs(u64::try_from(now).unwrap_or(0));
    let received_at = humantime::format_rfc3339_seconds(std::time::SystemTime::UNIX_EPOCH + now);
    Message {
        id: message_id,
        thread_id: message_id,
        version: 0,
        raw: hash.to_owned(),
        size: i64::try_from(raw.len()).unwrap_or(i64::MAX),
        received_at: received_at.to_string(),
        date: parsed.date,
        from: parsed.from,
        to: parsed.to,
        cc: parsed.cc,
        reply_to: parsed.reply_to,
        subject: parsed.subject,
        message_id: parsed.message_id,
        snippet: parsed.snippet,
        attachments: parsed.attachments,
        labels: Vec::new(),
        flags: Vec::new(),
    }
}

impl Store {
    /// What a draft being written here is called by, if its Message is this one.
    pub fn draft_of(&self, mailbox_id: Uuid, message_id: Uuid) -> Result<Option<Uuid>> {
        self.readers.read(|conn| {
            Ok(Written::by_message(conn, mailbox_id, message_id)?.map(|written| written.id))
        })
    }

    /// The draft as it was last written here, or `None` if it wasn't, or if another Device has
    /// changed it since.
    pub(crate) fn kept_draft(
        &self,
        mailbox_id: Uuid,
        message_id: Uuid,
    ) -> Result<Option<OpenDraft>> {
        self.readers.read(|conn| {
            let conn = conn.unchecked_transaction()?;
            let Some(written) = Written::by_message(&conn, mailbox_id, message_id)? else {
                return Ok(None);
            };
            Ok(written.is_current(&conn)?.then(|| OpenDraft {
                id: written.id,
                content: written.content(),
            }))
        })
    }

    /// How far the draft has got, or `None` if nothing of it has been kept.
    pub fn draft_state(&self, mailbox_id: Uuid, id: Uuid) -> Result<Option<DraftState>> {
        self.readers.read(|conn| {
            let conn = conn.unchecked_transaction()?;
            let Some(written) = Written::by_id(&conn, mailbox_id, id)? else {
                return Ok(None);
            };
            let message_id = written.message_id;
            let unsent = conn
                .prepare_cached(
                    "SELECT 1 FROM outbox_drafts d JOIN outbox o ON o.position = d.position
                     WHERE d.mailbox_id = ?1 AND d.message_id = ?2 AND o.result_version IS NULL",
                )?
                .exists(params![mailbox_id, message_id])?;
            let trash = system_label(&conn, mailbox_id, LabelRole::Trash)?;
            let shown = super::outbox::shown(&conn, mailbox_id, message_id)?;
            let place = match (written.edited, unsent) {
                (true, _) => DraftPlace::Here,
                (false, true) => DraftPlace::Waiting,
                (false, false) => DraftPlace::Server,
            };
            Ok(Some(DraftState {
                message_id,
                place,
                is_listed: shown.is_some(),
                in_trash: trash
                    .zip(shown)
                    .is_some_and(|(trash, shown)| shown.labels.contains(&trash)),
            }))
        })
    }

    /// The raw message with this hash, if it was built here and is still wanted.
    pub(crate) fn draft_raw(&self, hash: &str) -> Result<Option<Vec<u8>>> {
        self.readers.read(|conn| {
            Ok(conn
                .prepare_cached("SELECT raw FROM draft_raws WHERE hash = ?1")?
                .query_row([hash], |row| row.get(0))
                .optional()?)
        })
    }
}

impl Writes<'_> {
    /// Keeps what has been typed into the draft the app calls `id`, a new one if there is none.
    /// One with nothing in it isn't begun. Returns whether that changed it.
    ///
    /// It asks nothing of the Mailbox, which may have gone while the person was typing.
    pub fn write_draft(
        &self,
        mailbox_id: Uuid,
        id: Uuid,
        content: &DraftContent,
        now: i64,
    ) -> Result<bool> {
        match Written::by_id(self.tx, mailbox_id, id)? {
            Some(written) if written.content() == *content => return Ok(false),
            None if content.is_empty() => return Ok(false),
            Some(_) => {}
            None => {
                let from: Option<String> = self
                    .tx
                    .prepare_cached("SELECT primary_address FROM mailboxes WHERE id = ?1")?
                    .query_row([mailbox_id], |row| row.get(0))
                    .optional()?
                    .flatten();
                let from = from.unwrap_or_default();
                let draft = Draft {
                    message_id: new_header(&from),
                    from,
                    ..Draft::default()
                };
                self.begin_draft(id, mailbox_id, Uuid::now_v7(), &draft, None)?;
            }
        }
        self.tx
            .prepare_cached(
                r#"UPDATE drafts SET "to" = ?2, cc = ?3, bcc = ?4, subject = ?5, text = ?6,
                     date = ?7, edited = 1
                   WHERE id = ?1"#,
            )?
            .execute(params![
                id,
                content.to,
                content.cc,
                content.bcc,
                content.subject,
                content.text,
                now
            ])?;
        Ok(true)
    }

    /// Forgets what was typed into the draft here. What the server has of it stays.
    pub fn discard_draft(&self, mailbox_id: Uuid, id: Uuid) -> Result<()> {
        self.tx
            .prepare_cached("DELETE FROM drafts WHERE id = ?1 AND mailbox_id = ?2")?
            .execute([id, mailbox_id])?;
        self.forget_raws()
    }

    fn begin_draft(
        &self,
        id: Uuid,
        mailbox_id: Uuid,
        message_id: Uuid,
        draft: &Draft,
        raw: Option<&str>,
    ) -> Result<()> {
        self.tx
            .prepare_cached(
                r#"INSERT INTO drafts (id, mailbox_id, message_id, "from", "to", cc, bcc, subject,
                     text, date, message_id_header, raw, edited)
                   VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, 0)"#,
            )?
            .execute(params![
                id,
                mailbox_id,
                message_id,
                draft.from,
                draft.to,
                draft.cc,
                draft.bcc,
                draft.subject,
                draft.text,
                draft.date,
                draft.message_id,
                raw
            ])?;
        Ok(())
    }

    /// Opens a draft from its raw message, to go on writing it. `None` if it holds more than a
    /// draft written here can. Fails with [`Error::DraftGone`] if it is no draft any more, as when it
    /// was deleted while that was downloaded.
    pub(crate) fn open_draft(
        &self,
        mailbox_id: Uuid,
        message_id: Uuid,
        raw: &[u8],
    ) -> Result<Option<OpenDraft>> {
        if !is_open_draft(self.tx, mailbox_id, message_id)? {
            return Err(Error::DraftGone);
        }
        let Some(mut draft) = read_draft(raw) else {
            return Ok(None);
        };
        if draft.message_id.is_empty() {
            draft.message_id = new_header(&draft.from);
        }
        if let Some(written) = Written::by_message(self.tx, mailbox_id, message_id)? {
            if written.is_current(self.tx)? {
                return Ok(Some(OpenDraft {
                    id: written.id,
                    content: written.content(),
                }));
            }
            // Another Device has saved it since, and that is what the person sees.
            self.tx
                .prepare_cached("DELETE FROM drafts WHERE id = ?1")?
                .execute([written.id])?;
        }
        let (id, hash) = (Uuid::now_v7(), hash_of(raw));
        self.begin_draft(id, mailbox_id, message_id, &draft, Some(&hash))?;
        self.keep_raw(&hash, raw)?;
        self.forget_raws()?;
        Ok(Some(OpenDraft {
            id,
            content: content(&draft),
        }))
    }

    /// Queues a save of the draft, if it has changed since the last one. It takes the place of one
    /// that hasn't been tried, so the outbox holds one such for each draft. Returns whether there
    /// was anything to save. Fails with [`Error::DraftTooLarge`], and changes nothing, if the server
    /// wouldn't take it. `now` is in seconds since 1970.
    pub fn save_draft(&self, mailbox_id: Uuid, id: Uuid, now: i64) -> Result<bool> {
        let Some(written) = Written::by_id(self.tx, mailbox_id, id)?.filter(|w| w.edited) else {
            return Ok(false);
        };
        self.require_mailbox(mailbox_id)?;
        let raw = build_draft(&written.draft);
        if raw.len() > MAX_RAW_BYTES {
            return Err(Error::DraftTooLarge);
        }
        let hash = hash_of(&raw);
        if written.raw.as_ref() != Some(&hash) {
            self.queue_save(&written, &raw, &hash, now)?;
        }
        self.tx
            .prepare_cached("UPDATE drafts SET raw = ?2, edited = 0, outdated = 0 WHERE id = ?1")?
            .execute(params![id, hash])?;
        self.forget_raws()?;
        Ok(true)
    }

    fn queue_save(&self, written: &Written, raw: &[u8], hash: &str, now: i64) -> Result<()> {
        let (mailbox_id, message_id) = (written.mailbox_id, written.message_id);
        let message = message_of(raw, hash, message_id, now);
        self.keep_raw(hash, raw)?;
        if let Some((position, _)) = self.untried_save(mailbox_id, message_id)? {
            // In its place, since what was done to the draft since waits for it to be there.
            self.tx
                .prepare_cached("UPDATE outbox SET queued_at = ?2 WHERE position = ?1")?
                .execute([position, now])?;
            self.replace_save(position, &message)?;
            return self.touch_draft(mailbox_id, message_id);
        }
        self.queue_save_change(mailbox_id, written.raw.clone(), &message, now)
    }

    /// The last save of the draft, with what its Message says, if it hasn't been tried.
    fn untried_save(&self, mailbox_id: Uuid, message_id: Uuid) -> Result<Option<(i64, Message)>> {
        let last: Option<(i64, String, bool)> = self
            .tx
            .prepare_cached(
                "SELECT position, message, tried FROM outbox_drafts
                 WHERE mailbox_id = ?1 AND message_id = ?2 ORDER BY position DESC LIMIT 1",
            )?
            .query_row(params![mailbox_id, message_id], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })
            .optional()?;
        let Some((position, message, false)) = last else {
            return Ok(None);
        };
        Ok(Some((position, serde_json::from_str(&message)?)))
    }

    /// Makes the save at `position` one of what `message` says instead.
    fn replace_save(&self, position: i64, message: &Message) -> Result<()> {
        self.tx
            .prepare_cached(
                "UPDATE outbox SET action = json_set(action, '$.raw', ?2) WHERE position = ?1",
            )?
            .execute(params![position, message.raw])?;
        self.tx
            .prepare_cached("UPDATE outbox_drafts SET raw = ?2, message = ?3 WHERE position = ?1")?
            .execute(params![
                position,
                message.raw,
                serde_json::to_string(message)?
            ])?;
        Ok(())
    }

    /// Puts a save at the end of the outbox, of the draft that `message` is, with what that says.
    fn queue_save_change(
        &self,
        mailbox_id: Uuid,
        base_raw: Option<String>,
        message: &Message,
        now: i64,
    ) -> Result<()> {
        let message_id = message.id;
        let change = Change::SaveDraft {
            message_id,
            base_raw,
            raw: message.raw.clone(),
        };
        let position = self.queue(mailbox_id, change, now)?;
        self.tx
            .prepare_cached(
                "INSERT INTO outbox_drafts (position, mailbox_id, message_id, raw, message)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
            )?
            .execute(params![
                position,
                mailbox_id,
                message_id,
                message.raw,
                serde_json::to_string(message)?
            ])?;
        self.touch_draft(mailbox_id, message_id)
    }

    /// Notes the Threads the draft shows in: the server's, and the one it has until it is there.
    pub(super) fn touch_draft(&self, mailbox_id: Uuid, message_id: Uuid) -> Result<()> {
        self.touch(mailbox_id, message_id);
        let thread: Option<Uuid> = self
            .tx
            .prepare_cached("SELECT thread_id FROM messages WHERE mailbox_id = ?1 AND id = ?2")?
            .query_row(params![mailbox_id, message_id], |row| row.get(0))
            .optional()?;
        if let Some(thread) = thread {
            self.touch(mailbox_id, thread);
        }
        Ok(())
    }

    /// Notes the Thread that a draft with a save waiting has here, as its Message comes or goes.
    pub(super) fn touch_if_waiting(&self, mailbox_id: Uuid, message_id: Uuid) -> Result<()> {
        let waits = self
            .tx
            .prepare_cached(
                "SELECT 1 FROM outbox_drafts WHERE mailbox_id = ?1 AND message_id = ?2",
            )?
            .exists(params![mailbox_id, message_id])?;
        if waits {
            self.touch(mailbox_id, message_id);
        }
        Ok(())
    }

    fn keep_raw(&self, hash: &str, raw: &[u8]) -> Result<()> {
        self.tx
            .prepare_cached("INSERT OR IGNORE INTO draft_raws (hash, raw) VALUES (?1, ?2)")?
            .execute(params![hash, raw])?;
        Ok(())
    }

    /// Forgets the raw messages that no save and no draft names any more.
    pub(super) fn forget_raws(&self) -> Result<()> {
        self.tx
            .prepare_cached(
                "DELETE FROM draft_raws
                 WHERE hash NOT IN (SELECT raw FROM outbox_drafts)
                   AND hash NOT IN (SELECT raw FROM drafts WHERE raw IS NOT NULL)",
            )?
            .execute([])?;
        Ok(())
    }

    /// Marks these saves as tried: from now on the server may have them.
    pub(super) fn mark_tried(&self, actions: &[Action]) -> Result<()> {
        let mut mark = self.tx.prepare_cached(
            "UPDATE outbox_drafts SET tried = 1
             WHERE position = (SELECT position FROM outbox WHERE id = ?1)",
        )?;
        for action in actions {
            if let Change::SaveDraft { .. } = action.change {
                mark.execute([action.id])?;
            }
        }
        Ok(())
    }

    /// Gives the Action at `position` a new ID, as if it had just been taken: the server either has
    /// answered under the old one, or may have forgotten it. Only for a save, which is safe to apply
    /// twice: the server knows the draft has it by its hash.
    pub(super) fn queue_save_again(&self, position: i64, now: Option<i64>) -> Result<()> {
        let action: String = self
            .tx
            .prepare_cached("SELECT action FROM outbox WHERE position = ?1")?
            .query_row([position], |row| row.get(0))?;
        let mut action: Action = serde_json::from_str(&action)?;
        action.id = Uuid::now_v7();
        self.tx
            .prepare_cached(
                "UPDATE outbox SET id = ?2, action = ?3, queued_at = coalesce(?4, queued_at)
                 WHERE position = ?1",
            )?
            .execute(params![
                position,
                action.id,
                serde_json::to_string(&action)?,
                now
            ])?;
        Ok(())
    }

    /// Gives a new ID to each save that has waited since before `then`, rather than let the text go.
    pub(super) fn renew_old_saves(&self, mailbox_id: Uuid, then: i64, now: i64) -> Result<()> {
        let old = self
            .tx
            .prepare_cached(
                "SELECT o.position FROM outbox_drafts d JOIN outbox o ON o.position = d.position
                 WHERE o.mailbox_id = ?1 AND o.queued_at < ?2 AND o.result_version IS NULL",
            )?
            .query_map(params![mailbox_id, then], |row| row.get(0))?
            .collect::<rusqlite::Result<Vec<i64>>>()?;
        for position in old {
            self.queue_save_again(position, Some(now))?;
        }
        Ok(())
    }

    /// The save at `position` is given up, so the draft still has all of it to save.
    pub(super) fn unsave_draft(
        &self,
        mailbox_id: Uuid,
        message_id: Uuid,
        base_raw: Option<&str>,
        raw: &str,
    ) -> Result<()> {
        // Unless a later save has it, which is written from this one.
        self.tx
            .prepare_cached(
                "UPDATE drafts SET raw = ?3, edited = 1
                 WHERE mailbox_id = ?1 AND message_id = ?2 AND raw = ?4",
            )?
            .execute(params![mailbox_id, message_id, base_raw, raw])?;
        Ok(())
    }

    /// The server kept the save with this Action ID as a draft of its own. Everything here that
    /// names the old one after it is for that: the later Actions, and the draft being written.
    pub(super) fn draft_saved_as(&self, action_id: Uuid, saved: SavedAs) -> Result<()> {
        let new = saved.saved_as;
        let found: Option<(i64, Uuid, Uuid)> = self
            .tx
            .prepare_cached(
                "SELECT d.position, d.mailbox_id, d.message_id FROM outbox_drafts d
                 JOIN outbox o ON o.position = d.position WHERE o.id = ?1",
            )?
            .query_row([action_id], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })
            .optional()?;
        let Some((first, mailbox_id, old)) = found.filter(|(_, _, old)| *old != new) else {
            return Ok(());
        };
        self.touch_draft(mailbox_id, old)?;
        let named = self
            .tx
            .prepare_cached(
                "SELECT o.position, o.action FROM outbox_messages n
                 JOIN outbox o ON o.position = n.position
                 WHERE n.mailbox_id = ?1 AND n.message_id = ?2 AND n.position >= ?3",
            )?
            .query_map(params![mailbox_id, old, first], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })?
            .collect::<rusqlite::Result<Vec<(i64, String)>>>()?;
        for (position, action) in named {
            let mut action: Action = serde_json::from_str(&action)?;
            match &mut action.change {
                Change::SaveDraft {
                    message_id,
                    base_raw,
                    ..
                } => {
                    *message_id = new;
                    if position == first {
                        // Sent again after a restore that lost it, it makes this draft again.
                        *base_raw = None;
                    }
                }
                Change::ChangeLabels { message_ids, .. }
                | Change::ChangeFlags { message_ids, .. } => {
                    for id in message_ids.iter_mut().filter(|id| **id == old) {
                        *id = new;
                    }
                }
                Change::CreateLabel { .. }
                | Change::RenameLabel { .. }
                | Change::DeleteLabel { .. } => {}
            }
            self.tx
                .prepare_cached("UPDATE outbox SET action = ?2 WHERE position = ?1")?
                .execute(params![position, serde_json::to_string(&action)?])?;
        }
        for table in ["outbox_messages", "outbox_drafts"] {
            self.tx
                .prepare_cached(&format!(
                    "UPDATE OR REPLACE {table} SET message_id = ?3
                     WHERE mailbox_id = ?1 AND message_id = ?2 AND position >= ?4"
                ))?
                .execute(params![mailbox_id, old, new, first])?;
        }
        let written = Written::by_message(self.tx, mailbox_id, old)?;
        if let Some(written) = written {
            // Its next save is of another message, not a second one with this Message-ID.
            let header = new_header(&written.draft.from);
            self.tx
                .prepare_cached(
                    "UPDATE drafts SET message_id = ?2, message_id_header = ?3 WHERE id = ?1",
                )?
                .execute(params![written.id, new, header])?;
            self.rebuild_untried_save(mailbox_id, new, header)?;
        }
        self.touch_draft(mailbox_id, new)
    }

    /// Gives a save built before its draft became another this `Message-ID` too.
    fn rebuild_untried_save(
        &self,
        mailbox_id: Uuid,
        message_id: Uuid,
        header: String,
    ) -> Result<()> {
        let Some((position, before)) = self.untried_save(mailbox_id, message_id)? else {
            return Ok(());
        };
        let raw = self.raw_built_here(&before.raw)?;
        let Some(mut draft) = raw.and_then(|raw| read_draft(&raw)) else {
            return Ok(());
        };
        draft.message_id = header;
        let raw = build_draft(&draft);
        let hash = hash_of(&raw);
        self.keep_raw(&hash, &raw)?;
        let after = Message {
            received_at: before.received_at,
            ..message_of(&raw, &hash, message_id, 0)
        };
        self.replace_save(position, &after)?;
        self.tx
            .prepare_cached(
                "UPDATE drafts SET raw = ?4 WHERE mailbox_id = ?1 AND message_id = ?2 AND raw = ?3",
            )?
            .execute(params![mailbox_id, message_id, before.raw, hash])?;
        Ok(())
    }

    fn raw_built_here(&self, hash: &str) -> Result<Option<Vec<u8>>> {
        Ok(self
            .tx
            .prepare_cached("SELECT raw FROM draft_raws WHERE hash = ?1")?
            .query_row([hash], |row| row.get(0))
            .optional()?)
    }

    /// Notes the drafts that another Device has saved since this one did. Called once the store is
    /// up to date with the server.
    pub(crate) fn note_outdated_drafts(&self, mailbox_id: Uuid) -> Result<()> {
        self.tx
            .prepare_cached(
                "UPDATE drafts AS d SET outdated = 1
                 WHERE mailbox_id = ?1 AND NOT edited AND NOT outdated
                   AND NOT EXISTS (SELECT 1 FROM outbox_drafts o
                                   WHERE o.mailbox_id = ?1 AND o.message_id = d.message_id)
                   AND EXISTS (SELECT 1 FROM messages m
                               WHERE m.mailbox_id = ?1 AND m.id = d.message_id AND m.raw <> d.raw)",
            )?
            .execute([mailbox_id])?;
        Ok(())
    }

    /// Keeps the text of each draft written here that a restore of the server has lost, for a server
    /// that has the draft with an older text: it is saved beside that one. Called in a Resync into
    /// another History with each page of Messages, in the write that puts them in place of the
    /// store's and before it does. After that nothing else would say that this text is the newer.
    ///
    /// A Resync that is cut off begins again. The save waiting by then says that the text is kept.
    pub(crate) fn keep_overtaken_drafts(
        &self,
        mailbox_id: Uuid,
        history: Uuid,
        page: &[Message],
        now: i64,
    ) -> Result<()> {
        for written in self.saved_before(mailbox_id, history)? {
            let listed = page.iter().find(|m| m.id == written.message_id);
            // Of a draft another Device has saved since, that Device has the newer text.
            if listed.is_some_and(|m| written.raw.as_ref() != Some(&m.raw)) && !written.outdated {
                // With a base, the server never puts this in the draft itself.
                let base = written.raw.clone();
                self.save_once_more(&written, base, now)?;
            }
        }
        Ok(())
    }

    /// Saves again each draft written here that a restore of the server has lost altogether. Called
    /// as a Resync into another History ends, with the Messages the server lists, before those it
    /// doesn't go.
    ///
    /// If another Device had saved one after this one did, the draft is for that Device to bring
    /// back, and what this one has is kept as another.
    pub(crate) fn keep_lost_drafts(
        &self,
        mailbox_id: Uuid,
        history: Uuid,
        listed: &[Uuid],
        now: i64,
    ) -> Result<()> {
        for written in self.saved_before(mailbox_id, history)? {
            if !listed.contains(&written.message_id) {
                let base = written.raw.clone().filter(|_| written.outdated);
                self.save_once_more(&written, base, now)?;
            }
        }
        Ok(())
    }

    /// The drafts with nothing waiting to be saved, if the store's copy is of another History than
    /// this.
    fn saved_before(&self, mailbox_id: Uuid, history: Uuid) -> Result<Vec<Written>> {
        let same = self
            .tx
            .prepare_cached("SELECT 1 FROM mailboxes WHERE id = ?1 AND synced_history = ?2")?
            .exists(params![mailbox_id, history])?;
        if same {
            return Ok(Vec::new());
        }
        Ok(self
            .tx
            .prepare_cached(&format!(
                "{WRITTEN} d WHERE mailbox_id = ?1 AND NOT edited AND raw IS NOT NULL
                   AND NOT EXISTS (SELECT 1 FROM outbox_drafts o
                                   WHERE o.mailbox_id = ?1 AND o.message_id = d.message_id)"
            ))?
            .query_map([mailbox_id], Written::read)?
            .collect::<rusqlite::Result<_>>()?)
    }

    /// Queues what was last saved of the draft once more, unless it was deleted here.
    fn save_once_more(&self, written: &Written, base_raw: Option<String>, now: i64) -> Result<()> {
        let (mailbox_id, message_id) = (written.mailbox_id, written.message_id);
        let Some(hash) = &written.raw else {
            return Ok(());
        };
        if !is_open_draft(self.tx, mailbox_id, message_id)? {
            return Ok(());
        }
        let Some(raw) = self.raw_built_here(hash)? else {
            return Ok(());
        };
        let message = message_of(&raw, hash, message_id, now);
        self.queue_save_change(mailbox_id, base_raw, &message, now)
    }

    /// What a launch does with the drafts the last one left: saves what was typed and never saved,
    /// as when the app was killed, and forgets those whose drafts have gone.
    pub(crate) fn recover_drafts(&self, now: i64) -> Result<()> {
        let written = self
            .tx
            .prepare_cached("SELECT id, mailbox_id FROM drafts WHERE edited")?
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<Vec<(Uuid, Uuid)>>>()?;
        for (id, mailbox_id) in written {
            match self.save_draft(mailbox_id, id, now) {
                // It stays here, for when it can be saved.
                Ok(_) | Err(Error::DraftTooLarge | Error::UnknownMailbox(_)) => {}
                Err(error) => return Err(error),
            }
        }
        self.tx
            .prepare_cached(
                "DELETE FROM drafts AS d
                 WHERE NOT edited
                   AND NOT EXISTS (SELECT 1 FROM outbox_drafts o
                                   WHERE o.mailbox_id = d.mailbox_id AND o.message_id = d.message_id)
                   AND NOT EXISTS (
                     SELECT 1 FROM message_labels c
                     JOIN labels l ON l.mailbox_id = c.mailbox_id AND l.id = c.label_id
                     WHERE c.mailbox_id = d.mailbox_id AND c.message_id = d.message_id
                       AND l.role = ?1)",
            )?
            .execute([role_name(LabelRole::Drafts)])?;
        self.forget_raws()
    }

    /// Forgets every draft, whose store is now another User's.
    pub(super) fn forget_drafts_of_others(&self, user_id: Uuid) -> Result<()> {
        self.tx
            .prepare_cached(
                "DELETE FROM drafts WHERE EXISTS (SELECT 1 FROM last_me WHERE user_id <> ?1)",
            )?
            .execute([user_id])?;
        self.forget_raws()
    }
}
