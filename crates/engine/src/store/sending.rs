//! Sending drafts (docs/engine.md, "Sending").
//!
//! A `send` waits in the outbox behind the last save of its draft, and goes once that is answered.
//! Until its own answer has synced, a row of `drafts` holds what it sends. So whatever becomes of
//! it, the text is either sent or a draft.

use posthouse_mime::{Draft, named_in};
use posthouse_protocol::{Action, Change, LabelRole, SavedAs, SavedBecause};
use rusqlite::{Connection, OptionalExtension, Row, params};
use std::collections::HashSet;
use uuid::Uuid;

use super::drafts::{DraftContent, Written, message_of, new_header, waiting_for};
use super::files::raw_of;
use super::meant::Texts;
use super::outbox::{DropReason, Position, SMALL};
use super::reads::{synced_history, system_label};
use super::replies::FIRST_JOINS;
use super::{Error, Result, Store, Writes};

/// The most people one message may be sent to, as on the server.
const MAX_RECIPIENTS: usize = 1000;

/// How many seconds ago a draft can have been changed for its `Date` to do as when it was sent.
const JUST_NOW: i64 = 60;

/// Why a draft can't be sent, found here before anything is queued.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SendRefusal {
    /// There is nobody in To, Cc or Bcc.
    NobodyNamed,
    /// This isn't an address, or not one that mail can be sent to: as it was typed, and where.
    BadRecipient { field: RecipientField, text: String },
    /// It names this many people, and one message may be sent to 1,000.
    TooManyRecipients { count: usize },
    /// It is larger than the server takes.
    TooLarge,
    /// It is in Trash.
    InTrash,
    /// Its message went already, perhaps from another Device, so it would go twice. It goes all the
    /// same if the person agrees to that.
    AlreadySent,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecipientField {
    To,
    Cc,
    Bcc,
}

/// A `send` in the outbox.
pub(super) struct Sending {
    pub(super) position: Position,
    /// The row of `drafts` that holds what it sends.
    pub(super) draft: Uuid,
    pub(super) raw: String,
    /// The History the server was in as it was first tried, if the server may have it.
    first_tried_in: Option<Uuid>,
    pub(super) is_answered: bool,
    queued_at: i64,
    /// Whether the store knew that the draft had gone as this was queued.
    knew_gone: bool,
}

impl Sending {
    fn read(row: &Row<'_>) -> rusqlite::Result<Sending> {
        Ok(Sending {
            position: row.get(0)?,
            draft: row.get(1)?,
            raw: row.get(2)?,
            first_tried_in: row.get(3)?,
            is_answered: row.get(4)?,
            queued_at: row.get(5)?,
            knew_gone: row.get(6)?,
        })
    }

    /// Whether the server may have it.
    pub(super) fn is_tried(&self) -> bool {
        self.first_tried_in.is_some()
    }

    /// Those of the Message, in order. There is more than one only when two windows came to write
    /// one Message, each with a text of its own.
    pub(super) fn all_of(
        conn: &Connection,
        mailbox_id: Uuid,
        message_id: Uuid,
    ) -> Result<Vec<Sending>> {
        Ok(conn
            .prepare_cached(
                "SELECT d.position, d.draft, d.raw, d.first_tried_in,
                   o.result_version IS NOT NULL, o.queued_at, d.knew_gone IS NOT NULL
                 FROM outbox_drafts d JOIN outbox o ON o.position = d.position
                 WHERE d.mailbox_id = ?1 AND d.message_id = ?2 AND d.draft IS NOT NULL
                 ORDER BY d.position",
            )?
            .query_map(params![mailbox_id, message_id], Sending::read)?
            .collect::<rusqlite::Result<_>>()?)
    }

    /// Those of the Message that the server has yet to answer.
    pub(super) fn waiting(
        conn: &Connection,
        mailbox_id: Uuid,
        message_id: Uuid,
    ) -> Result<Vec<Sending>> {
        let mut sends = Sending::all_of(conn, mailbox_id, message_id)?;
        sends.retain(|send| !send.is_answered);
        Ok(sends)
    }
}

/// The Messages that wait to be sent, each with the Thread it shows in.
pub(super) fn sending_in(conn: &Connection, mailbox_id: Uuid) -> Result<Vec<(Uuid, Uuid)>> {
    Ok(conn
        .prepare_cached(&format!(
            "SELECT d.message_id, coalesce(m.thread_id, j.thread_id, d.message_id)
             FROM outbox_drafts d JOIN outbox o ON o.position = d.position
             LEFT JOIN messages m ON m.mailbox_id = d.mailbox_id AND m.id = d.message_id
             LEFT JOIN messages j ON j.mailbox_id = d.mailbox_id AND j.id = {FIRST_JOINS}
             WHERE d.mailbox_id = ?1 AND d.draft IS NOT NULL AND o.result_version IS NULL"
        ))?
        .query_map([mailbox_id], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?)
}

/// Why what is typed can't be sent to those it names, if it can't. [`Writes::send_draft`] asks this
/// too, and more.
pub fn send_refusal(content: &DraftContent) -> Option<SendRefusal> {
    check_recipients(&content.to, &content.cc, &content.bcc).err()
}

/// Whether a draft can go to everyone it names, as the server will ask.
fn check_recipients(to: &str, cc: &str, bcc: &str) -> Result<(), SendRefusal> {
    let mut people = HashSet::new();
    for (field, list) in [
        (RecipientField::To, to),
        (RecipientField::Cc, cc),
        (RecipientField::Bcc, bcc),
    ] {
        for named in named_in(list) {
            match named {
                Ok(address) => people.insert(address.to_lowercase()),
                Err(text) => return Err(SendRefusal::BadRecipient { field, text }),
            };
        }
    }
    match people.len() {
        0 => Err(SendRefusal::NobodyNamed),
        count if count > MAX_RECIPIENTS => Err(SendRefusal::TooManyRecipients { count }),
        _ => Ok(()),
    }
}

/// Whether the server refused a `send` since the draft isn't the one to send any more. Then its
/// text is to be a draft of its own.
fn has_parted(reason: &DropReason) -> bool {
    matches!(reason, DropReason::Rejected(problem)
        if matches!(problem.name(), Some("already-sent" | "draft-changed")))
}

impl Store {
    /// The Messages of the Mailbox that wait to be sent.
    pub fn sending(&self, mailbox_id: Uuid) -> Result<Vec<Uuid>> {
        self.readers.read(|conn| {
            let sending = sending_in(conn, mailbox_id)?.into_iter();
            Ok(sending.map(|(message_id, _)| message_id).collect())
        })
    }
}

impl Writes<'_> {
    /// Queues the sending of the draft, with its last save if that is needed, or fails with
    /// [`Error::SendRefused`] and changes nothing. Returns whether that changed the outbox: a draft
    /// that waits to be sent already isn't sent again. `now` is in seconds since 1970.
    ///
    /// A message is dated when the person sends it. So a draft last changed a while ago is saved
    /// again with that `Date`, though it says the same.
    ///
    /// One whose message went already fails with [`SendRefusal::AlreadySent`], unless the person has
    /// agreed that it `may_repeat`. Nothing else asks: the draft is another by now, so the server
    /// would send it, and whoever pressed Send may have read what was said before the answer came.
    ///
    /// That the person agreed goes with a save, since the text outlasts the `send`, and not every
    /// `send` reaches the server.
    pub fn send_draft(
        &self,
        mailbox_id: Uuid,
        id: Uuid,
        may_repeat: bool,
        now: i64,
    ) -> Result<bool> {
        self.require_mailbox(mailbox_id)?;
        if Written::by_id(self.tx, mailbox_id, id)?.is_none()
            && Written::begun(self.tx, mailbox_id, id)?.is_some()
        {
            // A reply or a forward that says nothing more than what it quotes.
            self.write_on(mailbox_id, id)?;
            self.has_changed(id, now)?;
        }
        let Some(written) = Written::by_id(self.tx, mailbox_id, id)? else {
            // Nothing was typed into it.
            return Err(Error::SendRefused(SendRefusal::NobodyNamed));
        };
        let sends = Sending::all_of(self.tx, mailbox_id, written.message_id)?;
        for send in &sends {
            // In another window, it may differ in its `Date` alone.
            let is_same = written.raw.as_ref() == Some(&send.raw)
                || Written::by_id(self.tx, mailbox_id, send.draft)?
                    .is_some_and(|sent| sent.says_same(&written));
            if is_same {
                return Ok(false);
            }
        }
        let Draft { to, cc, bcc, .. } = &written.draft;
        check_recipients(to, cc, bcc).map_err(Error::SendRefused)?;
        let trash = system_label(self.tx, mailbox_id, LabelRole::Trash)?;
        let shown = self.shown(mailbox_id, written.message_id)?;
        if trash
            .zip(shown)
            .is_some_and(|(trash, shown)| shown.labels.contains(&trash))
            && !written.is_replaced(self.tx)?
        {
            return Err(Error::SendRefused(SendRefusal::InTrash));
        }
        if written.needs_a_yes() && !may_repeat {
            return Err(Error::SendRefused(SendRefusal::AlreadySent));
        }
        let has_agreed = may_repeat && !written.may_repeat;
        if has_agreed {
            self.set_marks(id, written.was_sent, true)?;
        }
        // The Mailbox may have been named since it was saved.
        let is_as_built_now = match &written.raw {
            Some(raw) => raw_of(self.tx, raw)?
                .and_then(|raw| raw.as_draft())
                .is_some_and(|saved| {
                    saved.message_id == written.draft.message_id && saved.from == written.draft.from
                }),
            None => true,
        };
        let is_dated = (0..=JUST_NOW).contains(&(now - written.draft.date));
        if !is_dated {
            self.tx
                .prepare_cached("UPDATE drafts SET date = ?2 WHERE id = ?1")?
                .execute(params![id, now])?;
        }
        // One that has gone is saved first, for the server to say if it was sent.
        let is_gone = self.is_gone(&written)?;
        if !is_dated || !is_as_built_now || is_gone || has_agreed {
            self.unsave(id)?;
        }
        self.take_back_upload(&written)?;
        let saved = if written.raw.is_some() {
            // Nothing was typed, so it is still the draft it was, though another window has sent
            // that. The server says so.
            self.save_text(mailbox_id, id, now)
        } else {
            self.save_draft(mailbox_id, id, now)
        };
        match saved {
            Err(Error::DraftTooLarge) => return Err(Error::SendRefused(SendRefusal::TooLarge)),
            saved => saved?,
        };
        let knew_gone = is_gone || self.has_save_of_gone(mailbox_id, written.message_id)?;
        let may_repeat = may_repeat || written.may_repeat;
        self.queue_send(mailbox_id, id, now, knew_gone, may_repeat)?;
        // Whoever was told that it wasn't sent has seen to it.
        self.tx
            .prepare_cached("DELETE FROM dropped_actions WHERE draft = ?1")?
            .execute([id])?;
        Ok(true)
    }

    /// Lets what is being sent take the place of a large save of the draft that is only being
    /// uploaded, or both would be uploaded whole before it goes. The server knows nothing of that
    /// save yet but some of its bytes.
    fn take_back_upload(&self, written: &Written) -> Result<()> {
        self.tx
            .prepare_cached(
                "UPDATE outbox_drafts SET tried = 0
                 WHERE mailbox_id = ?1 AND message_id = ?2 AND raw = ?3 AND tried = 1
                   AND draft IS NULL AND message ->> 'size' > ?4",
            )?
            .execute(params![
                written.mailbox_id,
                written.message_id,
                written.base_raw,
                SMALL
            ])?;
        Ok(())
    }

    /// Whether a save waits that was queued once the store knew that this draft had gone.
    fn has_save_of_gone(&self, mailbox_id: Uuid, message_id: Uuid) -> Result<bool> {
        Ok(self
            .tx
            .prepare_cached(
                "SELECT 1 FROM outbox_drafts d JOIN outbox o ON o.position = d.position
                 WHERE d.mailbox_id = ?1 AND d.message_id = ?2 AND d.knew_gone IS NOT NULL
                   AND o.result_version IS NULL",
            )?
            .exists([mailbox_id, message_id])?)
    }

    /// Whether the raw message has the `Message-ID` the draft is to be sent with. One that the
    /// server kept as another draft has that of the first until it is saved again, and two messages
    /// with one `Message-ID` can be taken for one by whoever gets both.
    fn has_own_header(&self, written: &Written, raw: &str) -> Result<bool> {
        let saved = raw_of(self.tx, raw)?.and_then(|raw| raw.as_draft());
        Ok(saved.is_some_and(|saved| saved.message_id == written.draft.message_id))
    }

    /// The draft is to be saved again, from what it was saved as last.
    fn unsave(&self, id: Uuid) -> Result<()> {
        self.tx
            .prepare_cached("UPDATE drafts SET raw = NULL, history = NULL WHERE id = ?1")?
            .execute([id])?;
        Ok(())
    }

    /// Puts a `send` of what the draft was last saved as at the end of the outbox. `knew_gone` says
    /// that the store knows its Message has gone, and `may_repeat` that the person has agreed that
    /// it goes though its message went already.
    fn queue_send(
        &self,
        mailbox_id: Uuid,
        id: Uuid,
        now: i64,
        knew_gone: bool,
        may_repeat: bool,
    ) -> Result<()> {
        let written = Written::by_id(self.tx, mailbox_id, id)?.ok_or(Error::DraftGone)?;
        let message_id = written.message_id;
        let hash = written.raw.clone().ok_or(Error::DraftGone)?;
        let raw = raw_of(self.tx, &hash)?.ok_or(Error::DraftGone)?;
        let mut message = message_of(&raw, &hash, message_id, now);
        // Sending it moves it nowhere in a list, as on the server.
        let held: Option<String> = self
            .tx
            .prepare_cached("SELECT received_at FROM messages WHERE mailbox_id = ?1 AND id = ?2")?
            .query_row([mailbox_id, message_id], |row| row.get(0))
            .optional()?;
        let saved = waiting_for(self.tx, mailbox_id, message_id)?.map(|saved| saved.received_at);
        if let Some(received_at) = saved.or(held) {
            message.received_at = received_at;
        }
        let change = Change::Send {
            message_id,
            raw: hash,
            answers: self.answered_by(mailbox_id, id)?,
            // Said as it is first tried.
            first_tried_in: Uuid::nil(),
            may_repeat: Some(may_repeat),
        };
        let position = self.queue(mailbox_id, change, now)?;
        self.tx
            .prepare_cached(
                "INSERT INTO outbox_drafts
                   (position, mailbox_id, message_id, raw, message, draft, knew_gone, joins)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            )?
            .execute(params![
                position,
                mailbox_id,
                message_id,
                message.raw,
                serde_json::to_string(&message)?,
                id,
                knew_gone.then_some(1),
                self.joins(&written, &message)?
            ])?;
        self.touch_draft(mailbox_id, message_id)
    }

    /// Notes that the send at `position` is about to be tried, with the server in `history`, if
    /// nobody noted a first try before. Returns the Action, and whether this is its first try, or
    /// `None` if it has been withdrawn, or is for another raw message than `raw` by now.
    pub(crate) fn begin_send(
        &self,
        position: Position,
        raw: &str,
        history: Uuid,
    ) -> Result<Option<(Action, bool)>> {
        let noted: Option<Option<Uuid>> = self
            .tx
            .prepare_cached(
                "SELECT first_tried_in FROM outbox_drafts WHERE position = ?1 AND raw = ?2",
            )?
            .query_row(params![position, raw], |row| row.get(0))
            .optional()?;
        let Some(before) = noted else {
            return Ok(None);
        };
        let first = before.unwrap_or(history);
        self.note_first_try(position, Some(first))?;
        let action: String = self
            .tx
            .prepare_cached("SELECT action FROM outbox WHERE position = ?1")?
            .query_row([position], |row| row.get(0))?;
        Ok(Some((serde_json::from_str(&action)?, before.is_none())))
    }

    /// Notes that the server is about to be asked to apply the save at `position`, so nothing takes
    /// its place from now on. Returns the Action, or `None` if it has been withdrawn, or is of
    /// another raw message than `raw` by now.
    pub(crate) fn begin_applying(
        &self,
        mailbox_id: Uuid,
        position: Position,
        raw: &str,
    ) -> Result<Option<Action>> {
        let is_there = self
            .tx
            .prepare_cached("UPDATE outbox_drafts SET tried = 2 WHERE position = ?1 AND raw = ?2")?
            .execute(params![position, raw])?;
        if is_there == 0 {
            return Ok(None);
        }
        let action: String = self
            .tx
            .prepare_cached("SELECT action FROM outbox WHERE position = ?1")?
            .query_row([position], |row| row.get(0))?;
        let mut action: Action = serde_json::from_str(&action)?;
        self.say_marks(mailbox_id, &mut action.change)?;
        Ok(Some(action))
    }

    /// Sets when the send at `position` was first tried, in its Action too, which has the nil UUID
    /// until then.
    fn note_first_try(&self, position: Position, first: Option<Uuid>) -> Result<()> {
        self.tx
            .prepare_cached("UPDATE outbox_drafts SET first_tried_in = ?2 WHERE position = ?1")?
            .execute(params![position, first])?;
        self.tx
            .prepare_cached(
                "UPDATE outbox SET action = json_set(action, '$.first_tried_in', ?2)
                 WHERE position = ?1",
            )?
            .execute(params![position, first.unwrap_or_default().to_string()])?;
        Ok(())
    }

    /// The server refused the first try of the send at `position` since it is in another History
    /// than `history`, so it has never had it, and the send is one that was never tried.
    pub(crate) fn forget_first_try(&self, position: Position, history: Uuid) -> Result<()> {
        let send: Option<(Uuid, Uuid, String, i64)> = self
            .tx
            .prepare_cached(
                "SELECT d.mailbox_id, d.draft, d.raw, o.queued_at
                 FROM outbox_drafts d JOIN outbox o ON o.position = d.position
                 WHERE d.position = ?1 AND d.first_tried_in = ?2",
            )?
            .query_row(params![position, history], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })
            .optional()?;
        let Some((mailbox_id, draft, raw, queued_at)) = send else {
            return Ok(());
        };
        self.note_first_try(position, None)?;
        // A Resync that got ahead of the answer left the draft as it was, since the server makes
        // the Message of a send that was tried.
        match Written::by_id(self.tx, mailbox_id, draft)? {
            Some(written) => self.save_if_lost_since(&written, &raw, history, queued_at),
            None => Ok(()),
        }
    }

    /// Takes a send out of the outbox that the server can't have. Its draft is a draft again.
    pub(super) fn withdraw_send(
        &self,
        mailbox_id: Uuid,
        message_id: Uuid,
        at: Position,
    ) -> Result<()> {
        self.touch_draft(mailbox_id, message_id)?;
        self.tx
            .prepare_cached("DELETE FROM outbox WHERE position = ?1")?
            .execute([at])?;
        Ok(())
    }

    /// What is typed into a draft once it is being sent is a draft of its own, as it is once it has
    /// been sent. So it can't change what goes out, and isn't lost. What was sent stays in a row of
    /// its own. A window whose own save of the same Message waits keeps to that save.
    pub(super) fn part_from_sent(&self, written: &Written) -> Result<bool> {
        let (mailbox_id, message_id) = (written.mailbox_id, written.message_id);
        let sends = Sending::all_of(self.tx, mailbox_id, message_id)?;
        if sends.is_empty() {
            return Ok(false);
        }
        let is_sent = |send: &Sending| written.base_raw.as_ref() == Some(&send.raw);
        if !sends.iter().any(is_sent) && self.untried_or_waiting(written)? {
            return Ok(false);
        }
        if sends.iter().any(|send| send.draft == written.id) {
            let spare = Uuid::now_v7();
            self.begin_draft(
                spare,
                mailbox_id,
                message_id,
                &written.draft,
                written.base_raw.as_deref(),
            )?;
            self.copy_files(written.id, spare)?;
            self.copy_reply(written.id, spare)?;
            // What the person agreed to is for what they sent.
            self.tx
                .prepare_cached(
                    "UPDATE drafts SET (was_sent, may_repeat)
                       = (SELECT was_sent, may_repeat FROM drafts WHERE id = ?1)
                     WHERE id = ?2",
                )?
                .execute([written.id, spare])?;
            self.set_marks(written.id, false, false)?;
            self.tx
                .prepare_cached("UPDATE outbox_drafts SET draft = ?2 WHERE draft = ?1")?
                .execute([written.id, spare])?;
        }
        self.begin_again(written)?;
        Ok(true)
    }

    /// Whether the last save of what was written has yet to be answered.
    fn untried_or_waiting(&self, written: &Written) -> Result<bool> {
        Ok(self
            .tx
            .prepare_cached(
                "SELECT 1 FROM outbox_drafts d JOIN outbox o ON o.position = d.position
                 WHERE d.mailbox_id = ?1 AND d.message_id = ?2 AND d.raw = ?3 AND d.draft IS NULL
                   AND o.result_version IS NULL",
            )?
            .exists(params![
                written.mailbox_id,
                written.message_id,
                written.base_raw
            ])?)
    }

    /// Makes what was written a new draft, to be saved, which nobody has heard of.
    fn begin_again(&self, written: &Written) -> Result<()> {
        self.tx
            .prepare_cached(
                "UPDATE drafts SET message_id = ?2, message_id_header = ?3, raw = NULL,
                   base_raw = NULL, history = NULL
                 WHERE id = ?1",
            )?
            .execute(params![
                written.id,
                Uuid::now_v7(),
                new_header(&written.draft.from)
            ])?;
        Ok(())
    }

    /// Sees that the text of the send at `position`, which is being given up, is a draft. It stays
    /// the draft it was, unless that isn't one to send any more, or isn't there. Returns what the
    /// draft is called by.
    pub(super) fn keep_unsent(
        &self,
        mailbox_id: Uuid,
        message_id: Uuid,
        position: Position,
        reason: &DropReason,
    ) -> Result<Option<Uuid>> {
        let sends = Sending::all_of(self.tx, mailbox_id, message_id)?;
        let Some(send) = sends.into_iter().find(|send| send.position == position) else {
            return Ok(None);
        };
        let Some(written) = Written::by_id(self.tx, mailbox_id, send.draft)? else {
            return Ok(None);
        };
        if let DropReason::Rejected(problem) = reason {
            match problem.name() {
                Some("already-sent") => self.set_marks(written.id, true, false)?,
                // It stays the draft it was, which another Mac may have been asked about since.
                Some("repeat-not-agreed") => {
                    let version = problem.version.unwrap_or(i64::MAX);
                    self.note_sent_already(mailbox_id, message_id, version)?;
                }
                _ => {}
            }
        }
        // Its save was given up too, so it is to be saved as it is.
        if written.raw.as_ref() != Some(&send.raw) {
            return Ok(Some(written.id));
        }
        if has_parted(reason) {
            self.begin_again(&written)?;
            match self.save_text(mailbox_id, written.id, send.queued_at) {
                Ok(_) => {}
                Err(error) if error.is_of_one_draft() => {}
                Err(error) => return Err(error),
            }
            if let Some(now) = Written::by_id(self.tx, mailbox_id, written.id)? {
                let at = send.queued_at;
                self.move_flags(mailbox_id, message_id, now.message_id, position, at)?;
            }
            return Ok(Some(written.id));
        }
        // Another Device may have sent it, which only the server can say. So it stays the draft it
        // was until that has answered a save.
        if *reason == DropReason::MailboxGone {
            // Once the Mailbox is back.
            self.unsave(written.id)?;
        } else if (!self.is_kept_as(&written, &send.raw)?
            || self.may_be_outdated(mailbox_id, &send, reason)?)
            && !self.untried_or_waiting(&written)?
        {
            self.save_again(&written, &send.raw, true, send.queued_at)?;
        }
        Ok(Some(written.id))
    }

    /// Whether the draft may have become another Device's, or gone, with the store yet to hear. Not
    /// if the server has just looked at it, which it doesn't for a send first tried before a
    /// restore.
    fn may_be_outdated(
        &self,
        mailbox_id: Uuid,
        send: &Sending,
        reason: &DropReason,
    ) -> Result<bool> {
        Ok(match reason {
            DropReason::Rejected(_) => send.first_tried_in != synced_history(self.tx, mailbox_id)?,
            DropReason::TooOld => true,
            DropReason::MailboxGone | DropReason::SentElsewhere | DropReason::DeletedElsewhere => {
                false
            }
        })
    }

    /// Whether the Message is a draft with this text, here or once a save that waits is there.
    fn is_kept_as(&self, written: &Written, raw: &str) -> Result<bool> {
        let (mailbox_id, message_id) = (written.mailbox_id, written.message_id);
        let drafts = system_label(self.tx, mailbox_id, LabelRole::Drafts)?;
        let shown = self.shown(mailbox_id, message_id)?;
        Ok(Texts::of(self.tx, mailbox_id, message_id)?.has(raw)
            && drafts
                .zip(shown)
                .is_some_and(|(drafts, shown)| shown.labels.contains(&drafts)))
    }

    /// What was done to the Message `old` from this position on, with the text of a send showing,
    /// is for `new`, which has that now. Only its Flags can have been changed.
    fn move_flags(
        &self,
        mailbox_id: Uuid,
        old: Uuid,
        new: Uuid,
        from: Position,
        queued_at: i64,
    ) -> Result<()> {
        let later = self
            .tx
            .prepare_cached(
                "SELECT o.position, o.action
                 FROM outbox_messages n JOIN outbox o ON o.position = n.position
                 WHERE n.mailbox_id = ?1 AND n.message_id = ?2
                   AND coalesce(o.aimed_at, o.position) > ?3
                   AND o.action ->> 'type' = 'change_flags'",
            )?
            .query_map(params![mailbox_id, old, from], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })?
            .collect::<rusqlite::Result<Vec<(Position, String)>>>()?;
        for (position, action) in later {
            let mut action: Action = serde_json::from_str(&action)?;
            let Change::ChangeFlags {
                message_ids,
                add,
                remove,
            } = &mut action.change
            else {
                continue;
            };
            message_ids.retain(|id| *id != old);
            let change = Change::ChangeFlags {
                message_ids: vec![new],
                add: add.clone(),
                remove: remove.clone(),
            };
            if message_ids.is_empty() {
                self.tx
                    .prepare_cached("DELETE FROM outbox WHERE position = ?1")?
                    .execute([position])?;
            } else {
                self.tx
                    .prepare_cached("UPDATE outbox SET action = ?2 WHERE position = ?1")?
                    .execute(params![position, serde_json::to_string(&action)?])?;
                self.tx
                    .prepare_cached(
                        "DELETE FROM outbox_messages WHERE position = ?1 AND message_id = ?2",
                    )?
                    .execute(params![position, old])?;
            }
            // Behind the save that makes the draft.
            self.queue(mailbox_id, change, queued_at)?;
        }
        self.note_saved_as(mailbox_id, old, new, vec![(from, Position::END)])
    }

    /// The sends of one Mailbox behind a save of `raw` that is given up are given up with it.
    /// Returns whether there were any.
    pub(super) fn drop_sends_of(
        &self,
        mailbox_id: Uuid,
        message_id: Uuid,
        raw: &str,
        reason: &DropReason,
    ) -> Result<bool> {
        let mut any = false;
        for send in Sending::waiting(self.tx, mailbox_id, message_id)? {
            if send.raw == raw {
                any |= self.drop_actions(reason, "position = ?1", [send.position])?;
            }
        }
        Ok(any)
    }

    /// The server kept a save as the draft `message_id`, and these sends were behind it. If it did
    /// since the draft had been sent, they aren't to go: the message would go out twice. Nor are
    /// they if it had been deleted for good, perhaps by someone who didn't want it sent, unless the
    /// store knew that as the person sent it. Otherwise they go for that draft, once it has a
    /// `Message-ID` of its own.
    ///
    /// One that was tried before a restore may have gone out already. So it is given up only if
    /// the draft was sent, and otherwise goes as it is, for the server to have it looked into.
    pub(super) fn follow_saved_as(
        &self,
        mailbox_id: Uuid,
        message_id: Uuid,
        moved: &[Position],
        because: SavedBecause,
    ) -> Result<bool> {
        let mut any = false;
        for send in Sending::waiting(self.tx, mailbox_id, message_id)? {
            if !moved.contains(&send.position) || (send.is_tried() && because != SavedBecause::Sent)
            {
                continue;
            }
            let given_up = match because {
                SavedBecause::Sent => Some(DropReason::SentElsewhere),
                SavedBecause::Deleted if !send.knew_gone => Some(DropReason::DeletedElsewhere),
                SavedBecause::Deleted | SavedBecause::Changed => None,
            };
            let written = Written::by_id(self.tx, mailbox_id, send.draft)?;
            let has_header = match written {
                Some(written) => self.has_own_header(&written, &send.raw)?,
                None => true,
            };
            if let Some(reason) = &given_up {
                any |= self.drop_actions(reason, "position = ?1", [send.position])?;
            }
            if has_header {
                continue;
            }
            self.unsave(send.draft)?;
            match self.save_text(mailbox_id, send.draft, send.queued_at) {
                Err(error) if error.is_of_one_draft() => continue,
                saved => saved?,
            };
            if given_up.is_none() {
                self.send_later(mailbox_id, message_id, &send)?;
            }
        }
        Ok(any)
    }

    /// Puts a send that hasn't been tried at the end of the outbox, behind a save just queued of
    /// its draft, for what that says.
    fn send_later(&self, mailbox_id: Uuid, message_id: Uuid, send: &Sending) -> Result<()> {
        let may_repeat: Option<bool> = self
            .tx
            .prepare_cached("SELECT action ->> '$.may_repeat' FROM outbox WHERE position = ?1")?
            .query_row([send.position], |row| row.get(0))?;
        self.withdraw_send(mailbox_id, message_id, send.position)?;
        // Its draft is another by now, or one made again, and nothing is known of that.
        let may_repeat = may_repeat == Some(true);
        self.queue_send(mailbox_id, send.draft, send.queued_at, false, may_repeat)
    }

    /// [`Writes::send_later`], for a draft that a restore lost and that was saved again as `raw`.
    pub(super) fn send_once_saved_again(
        &self,
        mailbox_id: Uuid,
        message_id: Uuid,
        raw: &str,
    ) -> Result<()> {
        for send in Sending::waiting(self.tx, mailbox_id, message_id)? {
            if send.raw == raw && !send.is_tried() {
                self.send_later(mailbox_id, message_id, &send)?;
            }
        }
        Ok(())
    }

    /// Forgets the rows of `drafts` that hold what the sends `which` picks have sent, given the
    /// Mailbox: that is a sent Message now.
    pub(super) fn forget_sent(&self, which: &str, mailbox_id: Uuid) -> Result<()> {
        self.tx
            .prepare_cached(&format!(
                "DELETE FROM drafts WHERE id IN (
                   SELECT draft FROM outbox_drafts
                   WHERE position IN (SELECT position FROM outbox WHERE {which}))"
            ))?
            .execute([mailbox_id])?;
        Ok(())
    }

    /// The server took the send with this Action ID, if it is one, and may have made another
    /// Message of it after a restore: the draft had another text by then, which stays, or was gone.
    /// Returns whether it is one.
    pub(super) fn note_sent(&self, action_id: Uuid, saved: Option<SavedAs>) -> Result<bool> {
        let send: Option<(Position, Uuid, Uuid, Uuid, i64)> = self
            .tx
            .prepare_cached(
                "SELECT d.position, d.mailbox_id, d.message_id, d.draft, o.queued_at
                 FROM outbox_drafts d
                 JOIN outbox o ON o.position = d.position
                 WHERE o.id = ?1 AND d.draft IS NOT NULL",
            )?
            .query_row([action_id], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            })
            .optional()?;
        let Some((position, mailbox_id, old, draft, queued_at)) = send else {
            return Ok(false);
        };
        self.touch_draft(mailbox_id, old)?;
        let Some(new) = saved.map(|saved| saved.saved_as).filter(|new| *new != old) else {
            return Ok(true);
        };
        self.tx
            .prepare_cached(
                "UPDATE outbox SET action = json_set(action, '$.message_id', ?2)
                 WHERE position = ?1",
            )?
            .execute(params![position, new.to_string()])?;
        for table in ["outbox_messages", "outbox_drafts"] {
            self.tx
                .prepare_cached(&format!(
                    "UPDATE {table} SET message_id = ?2 WHERE position = ?1"
                ))?
                .execute(params![position, new])?;
        }
        self.tx
            .prepare_cached("UPDATE drafts SET message_id = ?2 WHERE id = ?1")?
            .execute([draft, new])?;
        self.move_flags(mailbox_id, old, new, position, queued_at)?;
        self.touch_draft(mailbox_id, new)?;
        Ok(true)
    }
}
