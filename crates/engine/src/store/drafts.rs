//! Drafts written on this Device (docs/engine.md, "Drafts").
//!
//! What a person types goes in `drafts` at once. Saving builds the raw message and queues a
//! `save_draft`, whose Message is laid over the server's until it has synced, as the rest of the
//! outbox is.
//!
//! Whether a draft's text is safe is never noted. [`Written::place`] works it out from what the
//! store holds: the server's copy of the Message, and the saves in the outbox.

use posthouse_mime::Draft;
use posthouse_protocol::{
    Action, Change, LabelRole, MAX_RAW_BYTES, Message, SavedAs, SavedBecause,
};
use rusqlite::{Connection, OptionalExtension, Row, params};
use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use uuid::Uuid;

use super::bodies::body_source;
use super::files::{
    AttachedFile, Kept, Opened, Raw, begun_files_of, files_of, raw_of, room_beside,
};
use super::meant::{Meant, Texts};
use super::outbox::{DropReason, LabelsDone, Position, RESULT_HERE, Shown};
use super::reads::{synced_history, system_label};
use super::replies::{FIRST_JOINS, LeftOut, Own, Quote, Reply, threads_joined};
use super::sending::Sending;
use super::{Error, Result, Store, Writes, role_name};

/// How many times the server kept a save as another draft are remembered, for an undo. One from
/// before those does nothing.
const SAVED_AS_KEPT: i64 = 1000;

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

/// A draft to go on writing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpenDraft {
    /// What to call it by from now on, whatever becomes of its Message.
    pub id: Uuid,
    pub content: DraftContent,
    /// Those attached to it, in order.
    pub files: Vec<AttachedFile>,
    /// What it answers or forwards, if it does.
    pub quote: Option<Quote>,
    /// The files of what it forwards that it was begun without, since the message would be too large
    /// to send with them. The person is to be told. It isn't in the message, so for a forward opened
    /// from that there are none.
    pub left_out: Vec<LeftOut>,
}

/// What a draft says that is too large to save, which the person has agreed to lose.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GivenUp {
    pub content: DraftContent,
    /// What each file it has is called, in order.
    pub files: Vec<Uuid>,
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
    /// Whether the Message is what another Device or window made of the draft, or has gone. It is
    /// so until something written here is saved, whatever `place` says.
    pub is_replaced: bool,
    /// How long its raw message is with all it has now, in bytes.
    pub length: u64,
    /// The size of the largest file there is still room for, or `None` if it is too large already
    /// to be saved or sent.
    pub room: Option<u64>,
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
    /// Here alone too, but the server had it once, and another Device has replaced or deleted it.
    Replaced,
}

/// For each text typed in a store whose Mailboxes have gone, the History that the server had it in,
/// or `None` if it was never saved.
pub(crate) struct TextsLeft(Vec<Option<Uuid>>);

impl TextsLeft {
    /// Whether any may be nowhere else, with the server in `history` now.
    pub(crate) fn may_be_only_here(&self, history: Uuid) -> bool {
        self.0.iter().any(|had| *had != Some(history))
    }
}

/// What a draft shows that the server has yet to hear of: only its Drafts label, and it is Read, as
/// the server makes it.
pub(super) fn shown_new(conn: &Connection, mailbox_id: Uuid) -> Result<Shown> {
    Ok(Shown {
        version: 0,
        // What the save says is laid over it.
        raw: String::new(),
        read: true,
        starred: false,
        answered: false,
        labels: system_label(conn, mailbox_id, LabelRole::Drafts)?
            .into_iter()
            .collect(),
        is_deleted: false,
    })
}

/// What each draft `which` picks says, given the Mailbox and `id`, in the latest save in the outbox
/// that the server's copy doesn't hold yet. It has no Labels or Flags, its `thread_id` is where it
/// shows, and its version is that of the server's answer, or 0 before there is one.
fn waiting(conn: &Connection, mailbox_id: Uuid, which: &str, id: Uuid) -> Result<Vec<Message>> {
    let mut saves = conn.prepare_cached(&format!(
        "SELECT d.message_id, d.message, coalesce(m.thread_id, j.thread_id), m.version,
           {RESULT_HERE}
         FROM outbox_drafts d
         JOIN outbox o ON o.position = d.position
         LEFT JOIN messages m ON m.mailbox_id = d.mailbox_id AND m.id = d.message_id
         LEFT JOIN messages j ON j.mailbox_id = d.mailbox_id AND j.id = {FIRST_JOINS}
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
        message.version = result.unwrap_or(0);
        // The server gives a new draft that joins no other a Thread with its own ID.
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
        "coalesce(m.thread_id, j.thread_id, d.message_id) = ?2",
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
pub(super) struct Written {
    pub(super) id: Uuid,
    pub(super) mailbox_id: Uuid,
    pub(super) message_id: Uuid,
    pub(super) draft: Draft,
    /// What holds all of it. `None` if it is to be saved.
    pub(super) raw: Option<String>,
    /// What it was written from.
    pub(super) base_raw: Option<String>,
    /// The History the server had `raw` in as its Mailbox went, until a sync says what it has now.
    history: Option<Uuid>,
    length: Option<u64>,
    /// Those attached to it, in order.
    pub(super) files: Vec<Kept>,
    /// What each picture of its quote holds, in order.
    pub(super) pictures: Vec<Kept>,
    /// Whether some of what it answers was left out of its quote for its size.
    is_shortened: bool,
    /// The files of what it forwards that were left out for their size.
    left_out: Vec<LeftOut>,
    /// Whether its message went already, so that sending this is sending it twice.
    pub(super) was_sent: bool,
    /// Whether the person has agreed to that, and the server has yet to say that it knows.
    pub(super) may_repeat: bool,
}

const WRITTEN: &str = r#"SELECT id, mailbox_id, message_id, "from", "to", cc, bcc, subject, text,
    date, message_id_header, raw, base_raw, history, length, was_sent, may_repeat FROM drafts"#;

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
                ..Draft::default()
            },
            raw: row.get(11)?,
            base_raw: row.get(12)?,
            history: row.get(13)?,
            length: row.get(14)?,
            files: Vec::new(),
            pictures: Vec::new(),
            is_shortened: false,
            left_out: Vec::new(),
            was_sent: row.get(15)?,
            may_repeat: row.get(16)?,
        })
    }

    /// Those that `which` picks, with their files and what each is a reply to.
    fn find(conn: &Connection, which: &str, params: impl rusqlite::Params) -> Result<Vec<Written>> {
        let mut found = conn
            .prepare_cached(&format!("{WRITTEN} {which}"))?
            .query_map(params, Written::read)?
            .collect::<rusqlite::Result<Vec<Written>>>()?;
        for written in &mut found {
            written.files = files_of(conn, written.id)?;
            // Whatever it was called when it was last built, it is built with the name of now.
            let own = Own::of(conn, written.mailbox_id)?;
            if let Some(from) = own.named(&written.draft.from) {
                written.draft.from = from;
            }
            if let Some(reply) = Reply::by_id(conn, written.mailbox_id, written.id)? {
                written.draft.in_reply_to = reply.in_reply_to;
                written.draft.references = reply.references;
                written.draft.quote = reply.quote;
                written.pictures = reply.pictures;
                written.is_shortened = reply.is_shortened;
                written.left_out = reply.left_out;
            }
        }
        Ok(found)
    }

    /// The draft that the app calls `id`, or the reply or forward begun as that.
    pub(super) fn here(conn: &Connection, mailbox_id: Uuid, id: Uuid) -> Result<Option<Written>> {
        match Written::by_id(conn, mailbox_id, id)? {
            None => Written::begun(conn, mailbox_id, id),
            written => Ok(written),
        }
    }

    /// The reply or forward begun as `id`, as the draft that it will be once something in it changes.
    pub(super) fn begun(conn: &Connection, mailbox_id: Uuid, id: Uuid) -> Result<Option<Written>> {
        let Some(reply) = Reply::by_id(conn, mailbox_id, id)? else {
            return Ok(None);
        };
        let is_shortened = reply.is_shortened;
        let left_out = reply.left_out.clone();
        let (draft, pictures) = reply.draft(Own::of(conn, mailbox_id)?.sender());
        Ok(Some(Written {
            id,
            mailbox_id,
            message_id: Uuid::now_v7(),
            draft,
            raw: None,
            base_raw: None,
            history: None,
            length: None,
            files: begun_files_of(conn, id)?,
            pictures,
            is_shortened,
            left_out,
            was_sent: false,
            may_repeat: false,
        }))
    }

    /// Whether the person is to be asked before this goes, since its message went already.
    pub(super) fn needs_a_yes(&self) -> bool {
        self.was_sent && !self.may_repeat
    }

    pub(super) fn by_id(conn: &Connection, mailbox_id: Uuid, id: Uuid) -> Result<Option<Written>> {
        Ok(Written::find(conn, "WHERE id = ?1 AND mailbox_id = ?2", [id, mailbox_id])?.pop())
    }

    fn by_message(conn: &Connection, mailbox_id: Uuid, id: Uuid) -> Result<Option<Written>> {
        let which = "WHERE mailbox_id = ?1 AND message_id = ?2
                     ORDER BY raw IS NULL DESC, rowid DESC LIMIT 1";
        Ok(Written::find(conn, which, [mailbox_id, id])?.pop())
    }

    fn all(conn: &Connection) -> Result<Vec<Written>> {
        Written::find(conn, "ORDER BY rowid", [])
    }

    fn all_in(conn: &Connection, mailbox_id: Uuid) -> Result<Vec<Written>> {
        Written::find(conn, "WHERE mailbox_id = ?1", [mailbox_id])
    }

    /// Two may be of one Message, when the server kept a save of one as the draft the other is.
    pub(super) fn all_of_message(
        conn: &Connection,
        mailbox_id: Uuid,
        id: Uuid,
    ) -> Result<Vec<Written>> {
        let which = "WHERE mailbox_id = ?1 AND message_id = ?2";
        Written::find(conn, which, [mailbox_id, id])
    }

    /// Those with something to be saved.
    fn to_save(conn: &Connection) -> Result<Vec<Written>> {
        Written::find(conn, "WHERE raw IS NULL ORDER BY rowid", [])
    }

    /// The raw message of all it has.
    pub(super) fn build(&self, dir: &Path) -> Raw {
        Raw::build(dir, &self.draft, &self.pictures, &self.files)
    }

    /// How long the raw message of all it has is.
    pub(super) fn length(&self) -> u64 {
        let measure = || self.build(Path::new("")).len();
        // Not noted of one that was last written by an engine from before files.
        self.length.unwrap_or_else(measure)
    }

    /// Whether the two have the same text and the same files, and answer the same.
    pub(super) fn says_same(&self, other: &Written) -> bool {
        let files = |written: &Written| -> Vec<_> {
            let files = written.files.iter();
            files
                .map(|kept| (kept.hash.clone(), kept.file.clone()))
                .collect()
        };
        let answers = |written: &Written| -> (String, Vec<String>, Option<posthouse_mime::Quote>) {
            let draft = written.draft.clone();
            (draft.in_reply_to, draft.references, draft.quote)
        };
        self.content() == other.content()
            && files(self) == files(other)
            && answers(self) == answers(other)
    }

    pub(super) fn content(&self) -> DraftContent {
        content(&self.draft)
    }

    pub(super) fn open(&self) -> OpenDraft {
        OpenDraft {
            id: self.id,
            content: content(&self.draft),
            files: self.files.iter().map(Kept::attached).collect(),
            quote: self
                .draft
                .quote
                .as_ref()
                .map(|quote| Quote::of(quote, self.id, self.is_shortened)),
            left_out: self.left_out.clone(),
        }
    }

    /// Where its text is. Everything that would forget it, save it or say that it is safe asks
    /// this.
    fn place(&self, conn: &Connection) -> Result<DraftPlace> {
        let Some(raw) = &self.raw else {
            return Ok(DraftPlace::Here);
        };
        // The server may have it yet, or be about to, but not for long.
        if self.is_deleted(conn, raw)? {
            return Ok(DraftPlace::Replaced);
        }
        if self.is_waiting(conn, raw)? {
            return Ok(DraftPlace::Waiting);
        }
        let Some(history) = self.held_in(conn, raw)? else {
            return Ok(DraftPlace::Replaced);
        };
        let (is_of_now, has_mailbox): (bool, bool) = conn
            .prepare_cached(
                "SELECT ?1 IS NULL OR NOT EXISTS (SELECT 1 FROM last_me WHERE history <> ?1),
                        EXISTS (SELECT 1 FROM mailboxes WHERE id = ?2)",
            )?
            .query_row(params![history, self.mailbox_id], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })?;
        Ok(if is_of_now {
            DraftPlace::Server
        } else if has_mailbox {
            // A copy from before a restore of the server doesn't say what it has now. The next sync
            // does, and saves the text again if it must.
            DraftPlace::Waiting
        } else {
            DraftPlace::Here
        })
    }

    /// Whether the server has yet to answer the save of this raw message.
    fn is_waiting(&self, conn: &Connection, raw: &str) -> Result<bool> {
        let answered: Option<bool> = conn
            .prepare_cached(
                "SELECT o.result_version IS NOT NULL FROM outbox_drafts d
                 JOIN outbox o ON o.position = d.position
                 WHERE d.mailbox_id = ?1 AND d.message_id = ?2 AND d.raw = ?3
                 ORDER BY d.position DESC LIMIT 1",
            )?
            .query_row(params![self.mailbox_id, self.message_id, raw], |row| {
                row.get(0)
            })
            .optional()?;
        Ok(answered == Some(false))
    }

    /// Whether its Message was deleted for good here as it said this, and nothing has been saved
    /// since.
    fn is_deleted(&self, conn: &Connection, raw: &str) -> Result<bool> {
        super::outbox::is_deleted(conn, self.mailbox_id, self.message_id, Some(raw))
    }

    /// Whether its Message is what another Device or another window made of the draft, or has gone.
    /// Then what is done to that isn't for this one. It asks for what this was written from, so
    /// that text typed since changes nothing until it is saved.
    pub(super) fn is_replaced(&self, conn: &Connection) -> Result<bool> {
        let Some(base) = self.base_raw.as_ref().filter(|_| self.history.is_none()) else {
            return Ok(false);
        };
        Ok(
            !Texts::of(conn, self.mailbox_id, self.message_id)?.has(base)
                || self.is_deleted(conn, base)?,
        )
    }

    /// The History the server was last known to hold this raw message of it in, or `None` if it
    /// holds something else by now, or nothing. The inner one is `None` if nobody noted which it
    /// was.
    fn held_in(&self, conn: &Connection, raw: &str) -> Result<Option<Option<Uuid>>> {
        let message = params![self.mailbox_id, self.message_id, raw];
        let of_message: Option<(bool, Option<i64>, Option<Uuid>)> = conn
            .prepare_cached(
                "SELECT m.raw = ?3, m.version, coalesce(m.history, b.synced_history)
                 FROM messages m JOIN mailboxes b ON b.id = m.mailbox_id
                 WHERE m.mailbox_id = ?1 AND m.id = ?2",
            )?
            .query_row(message, |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .optional()?;
        if let Some((true, _, history)) = of_message {
            return Ok(Some(history));
        }
        // The server has said that it took the save, and the store's copy is from before it did.
        let version = of_message.and_then(|(_, version, _)| version);
        let of_save: Option<Option<Uuid>> = conn
            .prepare_cached(
                "SELECT o.result_history FROM outbox_drafts d
                 JOIN outbox o ON o.position = d.position
                 WHERE d.mailbox_id = ?1 AND d.message_id = ?2 AND d.raw = ?3
                   AND (?4 IS NULL OR o.result_version > ?4)",
            )?
            .query_row(
                params![self.mailbox_id, self.message_id, raw, version],
                |row| row.get(0),
            )
            .optional()?;
        let of_mailbox = || {
            let history = self.history.filter(|_| of_message.is_none());
            history.map(Some)
        };
        Ok(of_save.or_else(of_mailbox))
    }
}

/// Which Messages hold by now what these showed `at` this position in the outbox. None of them, if
/// that has been forgotten: one may be another Device's by now.
pub(super) fn messages_now(
    conn: &Connection,
    mailbox_id: Uuid,
    message_ids: &[Uuid],
    at: Position,
) -> Result<Vec<Uuid>> {
    let is_forgotten = conn
        .prepare_cached("SELECT 1 FROM drafts_forgotten WHERE to_position >= ?1")?
        .exists([at])?;
    if is_forgotten {
        return Ok(Vec::new());
    }
    let mut message_ids = message_ids.to_vec();
    let mut saved = conn.prepare_cached(
        "SELECT old, new FROM drafts_saved_as
         WHERE mailbox_id = ?1 AND ?2 BETWEEN first_position AND last_position ORDER BY id",
    )?;
    let mut rows = saved.query(params![mailbox_id, at])?;
    while let Some(row) = rows.next()? {
        let (old, new): (Uuid, Uuid) = (row.get(0)?, row.get(1)?);
        if let Some(named) = message_ids.iter().position(|id| *id == old) {
            // The server may have kept it as another that the change was for too.
            if message_ids.contains(&new) {
                message_ids.remove(named);
            } else {
                message_ids[named] = new;
            }
        }
    }
    Ok(message_ids)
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

/// A new `Message-ID`, at the sender's domain.
pub(super) fn new_header(from: &str) -> String {
    let domain = from.rsplit_once('@').map(|(_, domain)| domain);
    let domain = domain.unwrap_or("posthouse.email").trim_end_matches('>');
    // Random: every recipient sees it, and it says nothing of when the draft was begun.
    format!("{}@{domain}", Uuid::new_v4())
}

/// What the server will say of the raw message.
pub(super) fn message_of(raw: &Raw, hash: &str, message_id: Uuid, now: i64) -> Message {
    // What is round its files says all but how large they are.
    let mut parsed = posthouse_mime::parse(raw.frame());
    let attachments = parsed.attachments.iter_mut();
    for (attachment, span) in attachments.zip(&parsed.attachment_spans) {
        if let Some(size) = raw.size_at(span.start) {
            attachment.size = i64::try_from(size).unwrap_or(i64::MAX);
        }
    }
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
        was_sent: None,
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
    /// changed it since. Fails with [`Error::DraftGone`] if it can't be written on, as
    /// [`Writes::open_draft`] does, and with [`Error::DraftSending`] if it waits to be sent.
    pub(crate) fn kept_draft(
        &self,
        mailbox_id: Uuid,
        message_id: Uuid,
    ) -> Result<Option<OpenDraft>> {
        self.readers.read(|conn| {
            let conn = conn.unchecked_transaction()?;
            if !Sending::waiting(&conn, mailbox_id, message_id)?.is_empty() {
                return Err(Error::DraftSending);
            }
            let Some(written) = Written::by_message(&conn, mailbox_id, message_id)? else {
                return Ok(None);
            };
            if written.place(&conn)? == DraftPlace::Replaced {
                return Ok(None);
            }
            if !is_open_draft(&conn, mailbox_id, message_id)? {
                return Err(Error::DraftGone);
            }
            Ok(Some(written.open()))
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
            let trash = system_label(&conn, mailbox_id, LabelRole::Trash)?;
            let shown = super::outbox::shown(&conn, mailbox_id, message_id)?;
            Ok(Some(DraftState {
                message_id,
                place: written.place(&conn)?,
                is_replaced: written.is_replaced(&conn)?,
                is_listed: shown.is_some(),
                length: written.length(),
                room: room_beside(written.length()),
                in_trash: trash
                    .zip(shown)
                    .is_some_and(|(trash, shown)| shown.labels.contains(&trash)),
            }))
        })
    }

    /// The drafts whose text is here alone and that show nowhere, each with its Mailbox.
    pub fn stranded_drafts(&self) -> Result<Vec<(Uuid, OpenDraft)>> {
        self.readers.read(|conn| {
            let conn = conn.unchecked_transaction()?;
            let mut stranded = Vec::new();
            for written in Written::all(&conn)? {
                if written.place(&conn)? != DraftPlace::Here {
                    continue;
                }
                let shown = super::outbox::shown(&conn, written.mailbox_id, written.message_id)?;
                if shown.is_none() {
                    stranded.push((written.mailbox_id, written.open()));
                }
            }
            Ok(stranded)
        })
    }

    /// How many drafts have text that the server may not have, and no save in the outbox to count
    /// in their place.
    pub(super) fn unsaved_drafts(conn: &Connection) -> Result<u32> {
        let mut unsaved = 0;
        for written in Written::all(conn)? {
            let is_safe = matches!(
                written.place(conn)?,
                DraftPlace::Server | DraftPlace::Replaced
            );
            let save = waiting_for(conn, written.mailbox_id, written.message_id)?;
            if !is_safe && save.is_none_or(|save| save.version > 0) {
                unsaved += 1;
            }
        }
        Ok(unsaved)
    }
}

impl Writes<'_> {
    /// Keeps what has been typed into the draft the app calls `id`, a new one if there is none.
    /// One with nothing in it isn't begun, nor is a reply or a forward that is as it began. Returns
    /// whether that changed it.
    ///
    /// It asks nothing of the Mailbox, which may have gone while the person was typing. If the draft
    /// has been sent from here, what is typed is a new one from then on.
    pub fn write_draft(
        &self,
        mailbox_id: Uuid,
        id: Uuid,
        content: &DraftContent,
        now: i64,
    ) -> Result<bool> {
        match Written::by_id(self.tx, mailbox_id, id)? {
            Some(written) if written.content() == *content => return Ok(false),
            None if self.is_as_begun(mailbox_id, id, content)? => return Ok(false),
            _ => self.write_on(mailbox_id, id)?,
        }
        self.tx
            .prepare_cached(
                r#"UPDATE drafts SET "to" = ?2, cc = ?3, bcc = ?4, subject = ?5, text = ?6
                   WHERE id = ?1"#,
            )?
            .execute(params![
                id,
                content.to,
                content.cc,
                content.bcc,
                content.subject,
                content.text
            ])?;
        self.has_changed(id, now)?;
        Ok(true)
    }

    /// Whether this is what the draft that the app calls `id` has before anything is typed.
    fn is_as_begun(&self, mailbox_id: Uuid, id: Uuid, content: &DraftContent) -> Result<bool> {
        let reply = Reply::by_id(self.tx, mailbox_id, id)?;
        Ok(*content == reply.map_or_else(DraftContent::default, |reply| reply.as_begun))
    }

    /// Sees that there is a draft the app calls `id` that can be changed: a new one if there is
    /// none, or if it has been sent from here. A new one is a reply or a
    /// forward if it was begun as one.
    pub(super) fn write_on(&self, mailbox_id: Uuid, id: Uuid) -> Result<()> {
        match Written::by_id(self.tx, mailbox_id, id)? {
            Some(written) => {
                self.part_from_sent(&written)?;
            }
            None => {
                let draft = match Written::begun(self.tx, mailbox_id, id)? {
                    Some(reply) => reply.draft,
                    None => {
                        let from = Own::of(self.tx, mailbox_id)?.sender();
                        Draft {
                            message_id: new_header(&from),
                            from,
                            ..Draft::default()
                        }
                    }
                };
                self.begin_draft(id, mailbox_id, Uuid::now_v7(), &draft, None)?;
                self.take_reply_files(id)?;
            }
        }
        Ok(())
    }

    /// Notes that what the draft has is to be saved, and how long that is.
    pub(super) fn has_changed(&self, id: Uuid, now: i64) -> Result<()> {
        self.tx
            .prepare_cached(
                "UPDATE drafts SET date = ?2, raw = NULL, history = NULL, length = NULL
                 WHERE id = ?1",
            )?
            .execute(params![id, now])?;
        for written in Written::find(self.tx, "WHERE id = ?1", [id])? {
            self.note_length(id, written.length())?;
        }
        Ok(())
    }

    fn note_length(&self, id: Uuid, length: u64) -> Result<()> {
        self.tx
            .prepare_cached("UPDATE drafts SET length = ?2 WHERE id = ?1")?
            .execute(params![id, length])?;
        Ok(())
    }

    /// Moves the draft to Trash, with what was last typed into it unless the server wouldn't take
    /// that. The move is for the draft with the text that was last saved here, and no other. So it
    /// is never for what another Device or window made of it, whether or not that is known yet.
    /// Returns whether a save was queued, and what the move did.
    ///
    /// `giving_up` is what is too large to save and the person has agreed to lose. It is forgotten
    /// only if the move is made. If the draft has anything else by now, which nobody agreed to
    /// lose, none is.
    pub fn trash_draft(
        &self,
        mailbox_id: Uuid,
        id: Uuid,
        giving_up: Option<&GivenUp>,
        now: i64,
    ) -> Result<(bool, LabelsDone)> {
        if let Some(agreed) = giving_up {
            let has = Written::by_id(self.tx, mailbox_id, id)?.map(|written| GivenUp {
                content: written.content(),
                files: written.files.iter().map(|kept| kept.id).collect(),
            });
            if has.as_ref() != Some(agreed) {
                return Ok((false, LabelsDone::default()));
            }
        }
        let is_saved = match self.save_draft(mailbox_id, id, now) {
            Err(Error::DraftTooLarge) => false,
            saved => saved?,
        };
        let written = Written::by_id(self.tx, mailbox_id, id)?;
        let trash = system_label(self.tx, mailbox_id, LabelRole::Trash)?;
        let Some((written, trash)) = written.zip(trash) else {
            return Ok((is_saved, LabelsDone::default()));
        };
        // One that was never saved is no Message yet.
        let draft = written.base_raw.map(|raw| Meant {
            message_id: written.message_id,
            raw: Some(raw),
        });
        let change = (draft.into_iter().collect(), &[trash][..], &[][..]);
        let moved = self.change_meant(mailbox_id, vec![change], None, now)?;
        if giving_up.is_some() && moved.at.is_some() {
            self.discard_draft(mailbox_id, id)?;
        }
        Ok((is_saved, moved))
    }

    /// Forgets what was typed into the draft here, unless it is being sent. What the server has of
    /// it stays.
    pub fn discard_draft(&self, mailbox_id: Uuid, id: Uuid) -> Result<()> {
        self.tx
            .prepare_cached(
                "DELETE FROM drafts WHERE id = ?1 AND mailbox_id = ?2
                   AND id NOT IN (SELECT draft FROM outbox_drafts WHERE draft IS NOT NULL)",
            )?
            .execute([id, mailbox_id])?;
        self.forget_raws()
    }

    pub(super) fn begin_draft(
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
                     text, date, message_id_header, raw, base_raw)
                   VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?12)"#,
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

    /// Opens a draft from its raw message, to go on writing it. While that was downloaded, the
    /// draft may have been deleted, which fails with [`Error::DraftGone`], or changed, which fails
    /// with [`Error::DraftChanged`].
    pub(crate) fn open_draft(
        &self,
        mailbox_id: Uuid,
        message_id: Uuid,
        opened: Opened,
    ) -> Result<OpenDraft> {
        if !Sending::waiting(self.tx, mailbox_id, message_id)?.is_empty() {
            return Err(Error::DraftSending);
        }
        if !is_open_draft(self.tx, mailbox_id, message_id)? {
            return Err(Error::DraftGone);
        }
        let source = body_source(self.tx, mailbox_id, message_id)?;
        if source.is_none_or(|now| now.hash != opened.hash) {
            return Err(Error::DraftChanged);
        }
        let mut draft = opened.draft.clone();
        if draft.message_id.is_empty() {
            draft.message_id = new_header(&draft.from);
        }
        let mut begun = None;
        let mut was_sent = self.marked_by_server(mailbox_id, message_id)?;
        if let Some(written) = Written::by_message(self.tx, mailbox_id, message_id)? {
            if written.place(self.tx)? != DraftPlace::Replaced {
                return Ok(written.open());
            }
            begun = Reply::by_id(self.tx, mailbox_id, written.id)?;
            was_sent = was_sent.or(Some(written.needs_a_yes()));
            // Another Device has saved it since, and that is what the person sees.
            self.tx
                .prepare_cached("DELETE FROM drafts WHERE id = ?1")?
                .execute([written.id])?;
        }
        let id = Uuid::now_v7();
        self.begin_draft(id, mailbox_id, message_id, &draft, Some(&opened.hash))?;
        self.set_marks(id, was_sent == Some(true), false)?;
        self.note_length(id, opened.raw.len())?;
        self.keep_opened(mailbox_id, id, opened)?;
        if let Some(begun) = begun {
            self.keep_what_it_answers(id, &begun, &draft)?;
        }
        self.forget_raws()?;
        let written = Written::by_id(self.tx, mailbox_id, id)?;
        Ok(written.ok_or(Error::DraftGone)?.open())
    }

    /// Queues a save of the draft, if it has changed since the last one. It takes the place of one
    /// that hasn't been tried, so the outbox holds one such for each draft. Returns whether there
    /// was anything to save. Fails with [`Error::DraftTooLarge`], and changes nothing, if the
    /// server wouldn't take it. `now` is in seconds since 1970.
    pub fn save_draft(&self, mailbox_id: Uuid, id: Uuid, now: i64) -> Result<bool> {
        if let Some(written) = Written::by_id(self.tx, mailbox_id, id)?
            && written.raw.is_none()
        {
            self.part_from_sent(&written)?;
        }
        self.save_text(mailbox_id, id, now)
    }

    /// [`Writes::save_draft`], in the Message that the draft is, though that is being sent.
    pub(super) fn save_text(&self, mailbox_id: Uuid, id: Uuid, now: i64) -> Result<bool> {
        let Some(written) =
            Written::by_id(self.tx, mailbox_id, id)?.filter(|written| written.raw.is_none())
        else {
            return Ok(false);
        };
        self.require_mailbox(mailbox_id)?;
        let raw = self.build(&written);
        if raw.len() > MAX_RAW_BYTES as u64 {
            return Err(Error::DraftTooLarge);
        }
        let hash = raw.hash()?;
        self.queue_save(&written, &raw, &hash, now)?;
        self.tx
            .prepare_cached(
                r#"UPDATE drafts SET raw = ?2, base_raw = ?2, history = NULL, "from" = ?3,
                     length = ?4
                   WHERE id = ?1"#,
            )?
            .execute(params![id, hash, written.draft.from, raw.len()])?;
        self.forget_raws()?;
        Ok(true)
    }

    /// Whether the store knows that the server's Message has gone, or goes before a save queued now
    /// gets there. It doesn't know if that was sent first. So what is saved still names it, and the
    /// server says. Until a Mailbox that returned has synced, it knows nothing of its Messages.
    pub(super) fn is_gone(&self, written: &Written) -> Result<bool> {
        let shown = self.shown(written.mailbox_id, written.message_id)?;
        Ok(shown.is_none()
            && synced_history(self.tx, written.mailbox_id)?.is_some()
            && written.is_replaced(self.tx)?)
    }

    fn queue_save(&self, written: &Written, raw: &Raw, hash: &str, now: i64) -> Result<()> {
        let (mailbox_id, message_id) = (written.mailbox_id, written.message_id);
        let message = message_of(raw, hash, message_id, now);
        self.keep_raw(hash, raw)?;
        // Not one that has been deleted for good since: whoever did that never saw this text.
        if let Some((position, _)) = self.untried_save(written)?
            && !self.is_deleted_after(mailbox_id, message_id, position)?
        {
            // In its place, since what was done to the draft since waits for it to be there.
            self.tx
                .prepare_cached("UPDATE outbox SET queued_at = ?2 WHERE position = ?1")?
                .execute(params![position, now])?;
            self.replace_save(written, position, &message)?;
            return self.touch_draft(mailbox_id, message_id);
        }
        let knew_gone = self.is_gone(written)?;
        self.queue_save_change(written, written.base_raw.clone(), &message, now)?;
        if knew_gone {
            self.tx
                .prepare_cached(
                    "UPDATE outbox_drafts SET knew_gone = 1
                     WHERE position = (SELECT max(position) FROM outbox_drafts
                                       WHERE mailbox_id = ?1 AND message_id = ?2)",
                )?
                .execute([mailbox_id, message_id])?;
        }
        Ok(())
    }

    /// The last save of what was written, with what its Message says, if it hasn't been tried. A
    /// save of the same Message may be another window's.
    pub(super) fn untried_save(&self, written: &Written) -> Result<Option<(Position, Message)>> {
        let last: Option<(Position, String)> = self
            .tx
            .prepare_cached(
                "SELECT position, message FROM outbox_drafts
                 WHERE mailbox_id = ?1 AND message_id = ?2 AND raw = ?3 AND tried = 0
                   AND draft IS NULL
                 ORDER BY position DESC LIMIT 1",
            )?
            .query_row(
                params![written.mailbox_id, written.message_id, written.base_raw],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let Some((position, message)) = last else {
            return Ok(None);
        };
        Ok(Some((position, serde_json::from_str(&message)?)))
    }

    /// Makes the save at `position` one of what `message` says instead. What was done to the draft
    /// since is for that, and so is a `send` of it.
    fn replace_save(&self, written: &Written, position: Position, message: &Message) -> Result<()> {
        let (mailbox_id, before): (Uuid, String) = self
            .tx
            .prepare_cached("SELECT mailbox_id, raw FROM outbox_drafts WHERE position = ?1")?
            .query_row([position], |row| Ok((row.get(0)?, row.get(1)?)))?;
        // It may show in another Thread from here on.
        self.touch_draft(mailbox_id, message.id)?;
        self.replace_text(
            mailbox_id,
            message.id,
            position,
            &before,
            &message.raw,
            true,
        )?;
        self.tx
            .prepare_cached(
                "UPDATE outbox SET action = json_set(action, '$.raw', ?2) WHERE position = ?1",
            )?
            .execute(params![position, message.raw])?;
        self.tx
            .prepare_cached(
                "UPDATE outbox SET action = json_set(action, '$.raw', ?5)
                 WHERE position IN (SELECT position FROM outbox_drafts
                                    WHERE mailbox_id = ?1 AND message_id = ?2 AND raw = ?3
                                      AND position > ?4 AND draft IS NOT NULL)",
            )?
            .execute(params![
                mailbox_id,
                message.id,
                before,
                position,
                message.raw
            ])?;
        self.tx
            .prepare_cached(
                "UPDATE outbox_drafts SET raw = ?5, message = ?6, joins = ?7
                 WHERE position = ?4 OR (mailbox_id = ?1 AND message_id = ?2 AND raw = ?3
                                         AND position > ?4 AND draft IS NOT NULL)",
            )?
            .execute(params![
                mailbox_id,
                message.id,
                before,
                position,
                message.raw,
                serde_json::to_string(message)?,
                self.joins(written, message)?
            ])?;
        Ok(())
    }

    /// Saves the text of the draft again as it is, in case the server hasn't got it. If the server
    /// has this very text, it does nothing. If the draft `may_be_there` with another, or be
    /// deleted, the server keeps this as another draft. Otherwise it is that draft again.
    pub(super) fn save_again(
        &self,
        written: &Written,
        hash: &str,
        may_be_there: bool,
        now: i64,
    ) -> Result<()> {
        let Some(raw) = raw_of(self.tx, hash)? else {
            return Ok(());
        };
        let message = message_of(&raw, hash, written.message_id, now);
        // With a base, the server never puts this in the draft of that ID.
        let base = may_be_there.then(|| hash.to_owned());
        self.queue_save_change(written, base, &message, now)
    }

    /// Saves this text of the draft again, with its `send` behind it, if a Resync into a later
    /// History than `before` has found that the server lost it, and nothing else brings it back.
    pub(super) fn save_if_lost_since(
        &self,
        written: &Written,
        hash: &str,
        before: Uuid,
        now: i64,
    ) -> Result<()> {
        let (mailbox_id, message_id) = (written.mailbox_id, written.message_id);
        let of_message: Option<Option<Uuid>> = self
            .tx
            .prepare_cached("SELECT history FROM messages WHERE mailbox_id = ?1 AND id = ?2")?
            .query_row([mailbox_id, message_id], |row| row.get(0))
            .optional()?;
        let last = match of_message {
            Some(Some(history)) => Some(history),
            _ => synced_history(self.tx, mailbox_id)?,
        };
        if last == Some(before) || Texts::of(self.tx, mailbox_id, message_id)?.has(hash) {
            return Ok(());
        }
        self.save_again(written, hash, of_message.is_some(), now)?;
        self.send_once_saved_again(mailbox_id, message_id, hash)
    }

    /// Puts a save at the end of the outbox, of the draft that `message` is, with what that says.
    fn queue_save_change(
        &self,
        written: &Written,
        base_raw: Option<String>,
        message: &Message,
        now: i64,
    ) -> Result<()> {
        let (mailbox_id, message_id) = (written.mailbox_id, message.id);
        if let Some(base) = &base_raw {
            self.follow_text(mailbox_id, message_id, base, &message.raw)?;
        }
        let change = Change::SaveDraft {
            message_id,
            base_raw,
            raw: message.raw.clone(),
            // Said as it is sent.
            was_sent: false,
            may_repeat: false,
        };
        let position = self.queue(mailbox_id, change, now)?;
        self.tx
            .prepare_cached(
                "INSERT INTO outbox_drafts (position, mailbox_id, message_id, raw, message, joins)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            )?
            .execute(params![
                position,
                mailbox_id,
                message_id,
                message.raw,
                serde_json::to_string(message)?,
                self.joins(written, message)?
            ])?;
        self.touch_draft(mailbox_id, message_id)
    }

    /// Notes the Threads the draft shows in: the server's, and the one it has until it is there.
    pub(super) fn touch_draft(&self, mailbox_id: Uuid, message_id: Uuid) -> Result<()> {
        self.touch(mailbox_id, message_id);
        for thread in threads_joined(self.tx, mailbox_id, message_id)? {
            self.touch(mailbox_id, thread);
        }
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

    /// Notes the Threads that drafts with a save waiting have here, as Drafts comes or gets another
    /// ID.
    pub(super) fn touch_waiting_drafts(&self, mailbox_id: Uuid) -> Result<()> {
        let drafts = self
            .tx
            .prepare_cached("SELECT DISTINCT message_id FROM outbox_drafts WHERE mailbox_id = ?1")?
            .query_map([mailbox_id], |row| row.get(0))?
            .collect::<rusqlite::Result<Vec<Uuid>>>()?;
        for message_id in drafts {
            self.touch_draft(mailbox_id, message_id)?;
        }
        Ok(())
    }

    /// Whether the Message comes with text that was saved here, and not on another Device.
    pub(super) fn is_own_text(&self, mailbox_id: Uuid, message: &Message) -> Result<bool> {
        Ok(self
            .tx
            .prepare_cached(
                "SELECT 1 FROM outbox_drafts
                 WHERE mailbox_id = ?1 AND message_id = ?2 AND raw = ?3",
            )?
            .exists(params![mailbox_id, message.id, message.raw])?)
    }

    /// Notes the Thread that a draft with a save waiting has here, as its Message comes or goes.
    pub(super) fn touch_if_waiting(&self, mailbox_id: Uuid, message_id: Uuid) -> Result<()> {
        if self.has_saved(mailbox_id, message_id)? {
            self.touch_draft(mailbox_id, message_id)?;
        }
        Ok(())
    }

    /// Whether the outbox has a save of the draft, answered or not.
    pub(super) fn has_saved(&self, mailbox_id: Uuid, message_id: Uuid) -> Result<bool> {
        Ok(self
            .tx
            .prepare_cached(
                "SELECT 1 FROM outbox_drafts WHERE mailbox_id = ?1 AND message_id = ?2",
            )?
            .exists(params![mailbox_id, message_id])?)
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
        // Nor do the files that only those had, or a draft that has gone.
        self.frees_files.set(true);
        Ok(())
    }

    /// Gives the Action at `position` a new ID, as if it had just been taken: the server either has
    /// answered under the old one, or may have forgotten it. Only for a save, which is safe to
    /// apply twice, since the server knows the draft has it by its hash, and for a `send` that the
    /// server has said it did nothing with.
    pub(super) fn queue_save_again(&self, position: Position, now: Option<i64>) -> Result<()> {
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

    /// Gives a new ID to each save that has waited since before `then`, rather than let the text
    /// go.
    pub(super) fn renew_old_saves(&self, mailbox_id: Uuid, then: i64, now: i64) -> Result<()> {
        let old = self
            .tx
            .prepare_cached(
                "SELECT o.position FROM outbox_drafts d JOIN outbox o ON o.position = d.position
                 WHERE o.mailbox_id = ?1 AND o.queued_at < ?2 AND o.result_version IS NULL
                   AND d.draft IS NULL",
            )?
            .query_map(params![mailbox_id, then], |row| row.get(0))?
            .collect::<rusqlite::Result<Vec<Position>>>()?;
        for position in old {
            self.queue_save_again(position, Some(now))?;
        }
        Ok(())
    }

    /// The save of `raw` at `position` is given up, so the draft still has all of it to save.
    pub(super) fn unsave_draft(
        &self,
        mailbox_id: Uuid,
        message_id: Uuid,
        position: Position,
        base_raw: Option<&str>,
        raw: &str,
    ) -> Result<()> {
        // A later save was written from this one, which the server will never have. Now it is from
        // what this one was from, or it would be taken for a conflict.
        self.tx
            .prepare_cached(
                "UPDATE outbox SET action = json_set(action, '$.base_raw', ?3)
                 WHERE position IN (SELECT position FROM outbox_drafts
                                    WHERE mailbox_id = ?1 AND message_id = ?2)
                   AND action ->> 'base_raw' = ?4",
            )?
            .execute(params![mailbox_id, message_id, base_raw, raw])?;
        // So is what has been typed since, if no save has it yet.
        self.tx
            .prepare_cached(
                "UPDATE drafts SET raw = NULL, base_raw = ?3, history = NULL
                 WHERE mailbox_id = ?1 AND message_id = ?2 AND base_raw = ?4",
            )?
            .execute(params![mailbox_id, message_id, base_raw, raw])?;
        // What was done to the draft since is for what the server still has.
        if let Some(base) = base_raw {
            self.replace_text(mailbox_id, message_id, position, raw, base, false)?;
        }
        Ok(())
    }

    /// The server kept the save with this Action ID as a draft of its own, and the Mailbox was at
    /// `version` then. All that is for the text of that save, or of one written from it, is for
    /// that draft now: the later saves, the changes of Labels meant for it, a `send`, and the draft
    /// being written. Another window's stay with the old one. Returns whether there is a `send`
    /// given up, to tell the person of.
    ///
    /// A change of Flags names no text. It is for what the draft showed when it was chosen, which
    /// is what was saved last by then. `drafts_saved_as` keeps when that was one of these, for an
    /// undo.
    pub(super) fn draft_saved_as(
        &self,
        action_id: Uuid,
        version: i64,
        saved: SavedAs,
    ) -> Result<bool> {
        let new = saved.saved_as;
        let found: Option<(Position, Uuid, Uuid)> = self
            .tx
            .prepare_cached(
                "SELECT d.position, d.mailbox_id, d.message_id FROM outbox_drafts d
                 JOIN outbox o ON o.position = d.position WHERE o.id = ?1",
            )?
            .query_row([action_id], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })
            .optional()?;
        let Some((first, mailbox_id, old)) = found.filter(|(.., old)| *old != new) else {
            return Ok(false);
        };
        self.touch_draft(mailbox_id, old)?;
        let named = self
            .tx
            .prepare_cached(
                "SELECT o.position, coalesce(o.aimed_at, o.position), o.action
                 FROM outbox_messages n JOIN outbox o ON o.position = n.position
                 WHERE n.mailbox_id = ?1 AND n.message_id = ?2 AND o.position >= ?3
                 ORDER BY o.position",
            )?
            .query_map(params![mailbox_id, old, first], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })?
            .collect::<rusqlite::Result<Vec<(Position, Position, String)>>>()?;
        // This save and those written from it, one from the other.
        let mut raws: Vec<String> = Vec::new();
        // From where to where in the outbox the last save of `old` was one of those.
        let mut runs = vec![(first, Position::END)];
        let mut sends = Vec::new();
        // What the save was written from, which the server's Message doesn't say any more.
        let mut outdated: Option<String> = None;
        let trash = system_label(self.tx, mailbox_id, LabelRole::Trash)?;
        // Whether what waits puts `new` in Trash. The server kept it under Drafts alone.
        let mut is_binned = false;
        for (position, chosen, action) in named {
            let mut action: Action = serde_json::from_str(&action)?;
            let is_for_new = match &action.change {
                Change::SaveDraft { base_raw, raw, .. } => {
                    let is_later = base_raw.as_ref().is_some_and(|base| raws.contains(base));
                    let is_own = position == first || is_later;
                    let run = runs.last_mut().filter(|(_, to)| *to == Position::END);
                    match run {
                        Some((_, to)) if !is_own => *to = position.before(),
                        None if is_own => runs.push((position, Position::END)),
                        _ => {}
                    }
                    if is_own {
                        raws.push(raw.clone());
                    }
                    is_own
                }
                Change::Send { raw, .. } => {
                    let is_own = raws.contains(raw);
                    if is_own {
                        sends.push(position);
                    }
                    is_own
                }
                Change::ChangeLabels { drafts, .. } if drafts.contains_key(&old) => {
                    raws.contains(&drafts[&old])
                }
                // One that names no text is for mail that is no draft.
                Change::DeleteForever { drafts, .. } => {
                    drafts.get(&old).is_some_and(|raw| raws.contains(raw))
                }
                _ => runs
                    .iter()
                    .any(|(from, to)| (*from..=*to).contains(&chosen)),
            };
            if !is_for_new {
                continue;
            }
            let rename = |message_ids: &mut Vec<Uuid>| {
                for id in message_ids.iter_mut().filter(|id| **id == old) {
                    *id = new;
                }
            };
            match &mut action.change {
                Change::SaveDraft {
                    message_id,
                    base_raw,
                    ..
                } => {
                    *message_id = new;
                    if position == first {
                        // Sent again after a restore that lost it, it makes this draft again.
                        outdated = base_raw.take();
                    }
                }
                Change::ChangeLabels {
                    message_ids,
                    drafts,
                    ..
                }
                | Change::DeleteForever {
                    message_ids,
                    drafts,
                } => {
                    rename(message_ids);
                    if let Some(meant) = drafts.remove(&old) {
                        drafts.insert(new, meant);
                    }
                }
                Change::ChangeFlags { message_ids, .. } => rename(message_ids),
                Change::Send { message_id, .. } => *message_id = new,
                Change::CreateLabel { .. }
                | Change::RenameLabel { .. }
                | Change::DeleteLabel { .. } => {}
            }
            if let Change::ChangeLabels { add, remove, .. } = &action.change
                && let Some(trash) = trash
            {
                is_binned = add.contains(&trash) || (is_binned && !remove.contains(&trash));
            }
            self.tx
                .prepare_cached("UPDATE outbox SET action = ?2 WHERE position = ?1")?
                .execute(params![position, serde_json::to_string(&action)?])?;
            for table in ["outbox_messages", "outbox_drafts"] {
                self.tx
                    .prepare_cached(&format!(
                        "UPDATE OR REPLACE {table} SET message_id = ?3
                         WHERE position = ?1 AND message_id = ?2"
                    ))?
                    .execute(params![position, old, new])?;
            }
            if let Change::DeleteForever { drafts, .. } = &mut action.change
                && let Some(trash) = trash.filter(|_| !is_binned)
                && let Some(raw) = drafts.remove(&new)
            {
                // The person saw this text in Trash, but only because the draft it was saved in was
                // there. `delete_meant` left a place for this.
                let binning = Change::ChangeLabels {
                    message_ids: vec![new],
                    add: vec![trash],
                    remove: vec![],
                    drafts: BTreeMap::from([(new, raw)]),
                };
                self.queue_between(mailbox_id, first, position, binning)?;
            }
        }
        self.move_texts(mailbox_id, old, new, &raws)?;
        self.note_saved_as(mailbox_id, old, new, runs)?;
        let all = Written::all_of_message(self.tx, mailbox_id, old)?;
        let (moved, others): (Vec<Written>, Vec<Written>) = all.into_iter().partition(|written| {
            let base = written.base_raw.as_ref();
            base.is_some_and(|base| raws.contains(base))
        });
        for written in &moved {
            // Its next save is of another message, not a second one with this Message-ID.
            let header = new_header(&written.draft.from);
            self.tx
                .prepare_cached(
                    "UPDATE drafts SET message_id = ?2, message_id_header = ?3 WHERE id = ?1",
                )?
                .execute(params![written.id, new, header])?;
            if let Some(written) = Written::by_id(self.tx, mailbox_id, written.id)? {
                self.rebuild_untried_save(&written)?;
            }
        }
        let mut is_dropped = self.follow_saved_as(mailbox_id, new, &sends, saved.saved_because)?;
        self.take_along(&moved, &others, outdated.as_deref())?;
        // That was known of the old one.
        self.tx
            .prepare_cached(
                "UPDATE outbox_drafts SET knew_gone = NULL
                 WHERE mailbox_id = ?1 AND message_id = ?2 AND knew_gone IS NOT NULL",
            )?
            .execute([mailbox_id, new])?;
        if saved.saved_because == SavedBecause::Sent {
            self.note_sent_already(mailbox_id, new, version)?;
            // A `send` that was given up left this to be saved, and the person was told only why
            // that was.
            let is_told_more = self
                .tx
                .prepare_cached(
                    "UPDATE dropped_actions SET reason = ?3, problem = NULL
                     WHERE reason <> ?3 AND draft IN (SELECT id FROM drafts
                                                     WHERE mailbox_id = ?1 AND message_id = ?2)",
                )?
                .execute(params![mailbox_id, new, DropReason::SentElsewhere.name()])?;
            is_dropped |= is_told_more > 0;
        }
        self.touch_draft(mailbox_id, new)?;
        Ok(is_dropped)
    }

    /// Notes that the message of what is written here as this draft went already, as the server
    /// said of a save or a `send` at `version`. A sync may have brought the draft since, and with
    /// it that somebody has agreed. Whoever had agreed here knew nothing of the message that went.
    pub(super) fn note_sent_already(
        &self,
        mailbox_id: Uuid,
        message_id: Uuid,
        version: i64,
    ) -> Result<()> {
        self.tx
            .prepare_cached(
                "UPDATE drafts SET may_repeat = 0, was_sent = coalesce(
                   (SELECT was_sent FROM messages
                    WHERE mailbox_id = ?1 AND id = ?2 AND version >= ?3), 1)
                 WHERE mailbox_id = ?1 AND message_id = ?2",
            )?
            .execute(params![mailbox_id, message_id, version])?;
        Ok(())
    }

    /// What the server's copy of the Message says of whether its message went already, if it does.
    fn marked_by_server(&self, mailbox_id: Uuid, message_id: Uuid) -> Result<Option<bool>> {
        let said = self
            .tx
            .prepare_cached("SELECT was_sent FROM messages WHERE mailbox_id = ?1 AND id = ?2")?
            .query_row([mailbox_id, message_id], |row| row.get(0))
            .optional()?;
        Ok(said.flatten())
    }

    /// The server says of this Message whether its message went already, and so of what is written
    /// here as it. Until it has heard that the person agreed, that stands: it may yet come to say
    /// that the message went.
    pub(super) fn take_mark(
        &self,
        mailbox_id: Uuid,
        message_id: Uuid,
        was_sent: bool,
    ) -> Result<()> {
        self.tx
            .prepare_cached(
                "UPDATE drafts SET was_sent = ?3, may_repeat = may_repeat AND (?3 OR EXISTS (
                   SELECT 1 FROM outbox_drafts d JOIN outbox o ON o.position = d.position
                   WHERE d.mailbox_id = ?1 AND d.message_id = ?2 AND d.raw = drafts.base_raw
                     AND d.draft IS NULL AND o.result_version IS NULL))
                 WHERE mailbox_id = ?1 AND message_id = ?2",
            )?
            .execute(params![mailbox_id, message_id, was_sent])?;
        Ok(())
    }

    /// The server took the save with this Action ID, and with it that the person had agreed. If it
    /// has nothing to ask about by then, the yes has done all it was for. Otherwise it stays until
    /// a sync says that there is nothing any more.
    pub(super) fn forget_yes(&self, action_id: Uuid) -> Result<()> {
        self.tx
            .prepare_cached(
                "UPDATE drafts SET may_repeat = 0
                 WHERE may_repeat AND NOT was_sent AND (mailbox_id, message_id, base_raw) IN (
                   SELECT d.mailbox_id, d.message_id, d.raw
                   FROM outbox_drafts d JOIN outbox o ON o.position = d.position
                   WHERE o.id = ?1 AND d.draft IS NULL)",
            )?
            .execute([action_id])?;
        Ok(())
    }

    /// Sets whether the message of what is written as `id` went already, and whether the person has
    /// agreed that it goes again.
    pub(super) fn set_marks(&self, id: Uuid, was_sent: bool, may_repeat: bool) -> Result<()> {
        self.tx
            .prepare_cached("UPDATE drafts SET was_sent = ?2, may_repeat = ?3 WHERE id = ?1")?
            .execute(params![id, was_sent, may_repeat])?;
        Ok(())
    }

    /// Puts in a save of a draft what the server is to know of its message: that it went already,
    /// and that the person has agreed that this text goes all the same.
    pub(super) fn say_marks(&self, mailbox_id: Uuid, change: &mut Change) -> Result<()> {
        let Change::SaveDraft {
            message_id,
            raw,
            was_sent,
            may_repeat,
            ..
        } = change
        else {
            return Ok(());
        };
        (*was_sent, *may_repeat) = self
            .tx
            .prepare_cached(
                "SELECT coalesce(max(was_sent), 0), coalesce(max(may_repeat AND base_raw = ?3), 0)
                 FROM drafts WHERE mailbox_id = ?1 AND message_id = ?2",
            )?
            .query_row(params![mailbox_id, &*message_id, &*raw], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })?;
        Ok(())
    }

    /// The server kept what `moved` say as another draft. A window among `others`, on the draft they
    /// were, that says the same and is as `outdated` as they were is on that one with them from now
    /// on. Left where it was, it would be saved as one more, and could be sent as a second message.
    fn take_along(
        &self,
        moved: &[Written],
        others: &[Written],
        outdated: Option<&str>,
    ) -> Result<()> {
        for other in others {
            let Some(with) = moved.iter().find(|one| one.says_same(other)) else {
                continue;
            };
            let (mailbox_id, old) = (other.mailbox_id, other.message_id);
            let base = other.base_raw.as_deref();
            let is_outdated = match base {
                Some(raw) => base == outdated || !Texts::of(self.tx, mailbox_id, old)?.has(raw),
                None => false,
            };
            let sends = Sending::all_of(self.tx, mailbox_id, old)?;
            if !is_outdated || sends.iter().any(|send| send.draft == other.id) {
                continue;
            }
            self.tx
                .prepare_cached(
                    "UPDATE drafts SET (message_id, message_id_header, date, raw, base_raw, history,
                                        was_sent, may_repeat)
                       = (SELECT message_id, message_id_header, date, raw, base_raw, history,
                                 was_sent, may_repeat
                          FROM drafts WHERE id = ?2)
                     WHERE id = ?1",
                )?
                .execute([other.id, with.id])?;
        }
        Ok(())
    }

    /// Notes that what was done to `old` in these runs of the outbox is for `new` now, for an undo.
    pub(super) fn note_saved_as(
        &self,
        mailbox_id: Uuid,
        old: Uuid,
        new: Uuid,
        runs: Vec<(Position, Position)>,
    ) -> Result<()> {
        // The answer takes a position of its own, so what is chosen next is after it.
        let answer = self.take_position()?;
        let mut note = self.tx.prepare_cached(
            "INSERT INTO drafts_saved_as (mailbox_id, old, new, first_position, last_position)
             VALUES (?1, ?2, ?3, ?4, min(?5, ?6))",
        )?;
        for (from, to) in runs {
            note.execute(params![mailbox_id, old, new, from, to, answer.before()])?;
        }
        let last = self.tx.last_insert_rowid();
        let oldest = [last - SAVED_AS_KEPT];
        self.forget_undos("drafts_saved_as", "last_position", "id <= ?1", oldest)
    }

    /// Forgets the rows of `drafts_saved_as` or `drafts_meant` that `which` picks, and notes how
    /// far they went.
    pub(super) fn forget_undos(
        &self,
        table: &str,
        position: &str,
        which: &str,
        params: impl rusqlite::Params + Clone,
    ) -> Result<()> {
        self.tx
            .prepare_cached(&format!(
                "INSERT INTO drafts_forgotten (one, to_position)
                 SELECT 1, max({position}) FROM {table} WHERE {which}
                 HAVING max({position}) IS NOT NULL
                 ON CONFLICT (one) DO UPDATE SET
                   to_position = max(to_position, excluded.to_position)"
            ))?
            .execute(params.clone())?;
        self.tx
            .prepare_cached(&format!("DELETE FROM {table} WHERE {which}"))?
            .execute(params)?;
        Ok(())
    }

    /// Gives a save built before its draft became another the draft's `Message-ID` too, and the
    /// name that the Mailbox has by now.
    fn rebuild_untried_save(&self, written: &Written) -> Result<()> {
        let Some((position, before)) = self.untried_save(written)? else {
            return Ok(());
        };
        let raw = raw_of(self.tx, &before.raw)?;
        let Some(raw) = raw.and_then(|raw| raw.with_headers_of(&written.draft)) else {
            return Ok(());
        };
        let hash = match raw.hash().map_err(Error::from) {
            Ok(hash) => hash,
            // A file of it is missing, so the save can't go as it is either.
            Err(error) if error.is_of_one_draft() => return Ok(()),
            Err(error) => return Err(error),
        };
        self.keep_raw(&hash, &raw)?;
        let after = Message {
            received_at: before.received_at,
            ..message_of(&raw, &hash, written.message_id, 0)
        };
        self.replace_save(written, position, &after)?;
        self.tx
            .prepare_cached(
                "UPDATE drafts SET raw = iif(raw IS NULL, NULL, ?2), base_raw = ?2 WHERE id = ?1",
            )?
            .execute(params![written.id, hash])?;
        Ok(())
    }

    /// Keeps what was written here if a restore of the server has lost it. Called before the
    /// server's copy of the Message goes, or `raw` takes its place, with the History that this is
    /// of.
    ///
    /// The copy says what the server had. If that was in this same History, another Device has
    /// replaced or deleted it since, and there is nothing to keep. In another, a restore came
    /// between. Then text that the server had is saved again: as the draft itself if that has gone,
    /// or beside the older one there. Text that another Device had typed over by then asks for
    /// nothing: that Device brings back what it typed.
    pub(super) fn keep_lost_draft(
        &self,
        mailbox_id: Uuid,
        message_id: Uuid,
        history: Uuid,
        raw: Option<&str>,
        now: i64,
    ) -> Result<()> {
        for written in Written::all_of_message(self.tx, mailbox_id, message_id)? {
            self.keep_if_lost(&written, history, raw, now)?;
        }
        // From here on the Message says, or that there is none does.
        self.tx
            .prepare_cached(
                "UPDATE drafts SET history = NULL
                 WHERE mailbox_id = ?1 AND message_id = ?2 AND history IS NOT NULL",
            )?
            .execute(params![mailbox_id, message_id])?;
        Ok(())
    }

    fn keep_if_lost(
        &self,
        written: &Written,
        history: Uuid,
        raw: Option<&str>,
        now: i64,
    ) -> Result<()> {
        let (mailbox_id, message_id) = (written.mailbox_id, written.message_id);
        // With no hash it is to be saved, whatever the server has.
        let Some(hash) = written.raw.as_deref().filter(|hash| raw != Some(hash)) else {
            return Ok(());
        };
        let Some(Some(before)) = written.held_in(self.tx, hash)? else {
            return Ok(());
        };
        // With a `send` that may have been tried before the restore, the server makes the sent
        // Message from the raw message. One that wasn't goes once the draft is saved again.
        let is_saved_again = self
            .tx
            .prepare_cached(
                "SELECT 1 FROM outbox_drafts WHERE mailbox_id = ?1 AND message_id = ?2 AND raw = ?3
                   AND (draft IS NULL OR first_tried_in IS NOT NULL)",
            )?
            .exists(params![mailbox_id, message_id, hash])?;
        // `history` is noted only of one that could be written on.
        if before == history
            || is_saved_again
            || (written.history.is_none() && !is_open_draft(self.tx, mailbox_id, message_id)?)
        {
            return Ok(());
        }
        self.save_again(written, hash, raw.is_some(), now)?;
        self.send_once_saved_again(mailbox_id, message_id, hash)
    }

    /// Notes which History the server had each draft in, as the Mailbox goes with its Messages.
    /// Should it return, that tells what a restore lost from what another Device did.
    pub(super) fn note_histories(&self, mailbox_id: Uuid) -> Result<()> {
        for written in Written::all_in(self.tx, mailbox_id)? {
            if let Some(raw) = &written.raw
                && let Some(Some(history)) = written.held_in(self.tx, raw)?
                && is_open_draft(self.tx, mailbox_id, written.message_id)?
            {
                self.tx
                    .prepare_cached("UPDATE drafts SET history = ?2 WHERE id = ?1")?
                    .execute(params![written.id, history])?;
            }
        }
        Ok(())
    }

    /// Whether the store has the server's copy of the Message.
    fn holds(&self, mailbox_id: Uuid, message_id: Uuid) -> Result<bool> {
        Ok(self
            .tx
            .prepare_cached("SELECT 1 FROM messages WHERE mailbox_id = ?1 AND id = ?2")?
            .exists([mailbox_id, message_id])?)
    }

    /// A restore has lost this Message, so a save written from what it said is from nothing now. The
    /// server then makes the draft again under its ID, and what waits behind the save goes on.
    /// If it knows that somebody deleted the draft, it says so all the same.
    fn save_from_nothing(&self, mailbox_id: Uuid, message_id: Uuid) -> Result<()> {
        // Not one written from another that waits, which goes first.
        self.tx
            .prepare_cached(
                "UPDATE outbox SET action = json_set(action, '$.base_raw', NULL)
                 WHERE result_version IS NULL AND position IN (
                   SELECT d.position FROM outbox_drafts d
                   WHERE d.mailbox_id = ?1 AND d.message_id = ?2 AND d.draft IS NULL
                     AND NOT EXISTS (
                       SELECT 1 FROM outbox_drafts e
                       WHERE e.mailbox_id = ?1 AND e.message_id = ?2 AND e.draft IS NULL
                         AND e.position < d.position AND e.raw = outbox.action ->> 'base_raw'))",
            )?
            .execute([mailbox_id, message_id])?;
        self.tx
            .prepare_cached(
                "UPDATE drafts SET base_raw = NULL
                 WHERE mailbox_id = ?1 AND message_id = ?2 AND raw IS NULL
                   AND NOT EXISTS (SELECT 1 FROM outbox_drafts o
                                   WHERE o.mailbox_id = ?1 AND o.message_id = ?2
                                     AND o.draft IS NULL AND o.raw = drafts.base_raw)",
            )?
            .execute([mailbox_id, message_id])?;
        Ok(())
    }

    /// [`Writes::keep_lost_draft`], for each draft written here that a Resync, as it ends, has not
    /// seen `listed`.
    pub(crate) fn keep_unlisted_drafts(
        &self,
        mailbox_id: Uuid,
        history: Uuid,
        listed: &[Uuid],
        now: i64,
    ) -> Result<()> {
        let written = self
            .tx
            .prepare_cached("SELECT DISTINCT message_id FROM drafts WHERE mailbox_id = ?1")?
            .query_map([mailbox_id], |row| row.get(0))?
            .collect::<rusqlite::Result<Vec<Uuid>>>()?;
        let synced = synced_history(self.tx, mailbox_id)?;
        if synced != Some(history) {
            // The restored server may have forgotten that such a draft was sent, so its answer that
            // it was deleted stops a `send` that waits, and the person is asked.
            self.tx
                .prepare_cached(
                    "UPDATE outbox_drafts SET knew_gone = NULL
                     WHERE mailbox_id = ?1 AND knew_gone IS NOT NULL",
                )?
                .execute([mailbox_id])?;
        }
        for message_id in written {
            if !listed.contains(&message_id) {
                // Not one that the store knew had gone before the restore. The server may say that
                // it was sent or deleted.
                let is_lost = match synced {
                    Some(synced) => synced != history && self.holds(mailbox_id, message_id)?,
                    None => true,
                };
                if is_lost {
                    self.save_from_nothing(mailbox_id, message_id)?;
                }
                self.keep_lost_draft(mailbox_id, message_id, history, None, now)?;
            }
        }
        Ok(())
    }

    /// Saves what was typed into any draft and never saved, as when the app was killed.
    pub(crate) fn save_unsaved_drafts(&self, now: i64) -> Result<()> {
        for Written { id, mailbox_id, .. } in Written::to_save(self.tx)? {
            match self.save_draft(mailbox_id, id, now) {
                Ok(_) | Err(Error::UnknownMailbox(_)) => {}
                Err(error) if error.is_of_one_draft() => {
                    tracing::warn!(%error, "couldn't save a draft left");
                }
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    /// Forgets those whose drafts have gone, with nothing typed since. Only for a launch: a window
    /// open on one still says what it had.
    pub(crate) fn forget_gone_drafts(&self) -> Result<()> {
        // No undo outlasts the app.
        self.forget_removed_files(None)?;
        self.tx
            .prepare_cached(
                "DELETE FROM drafts AS d
                 WHERE raw IS NOT NULL AND history IS NULL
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

    /// The text left in a store whose Mailboxes have all gone, which holds nothing else.
    pub(crate) fn texts_left(&self) -> Result<TextsLeft> {
        let histories = self
            .tx
            .prepare_cached("SELECT history FROM drafts WHERE raw IS NULL OR history IS NOT NULL")?
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(TextsLeft(histories))
    }

    /// Forgets every draft, whose store is now another User's.
    pub(super) fn forget_drafts_of_others(&self, user_id: Uuid) -> Result<()> {
        for table in ["drafts", "replies"] {
            self.tx
                .prepare_cached(&format!(
                    "DELETE FROM {table} WHERE EXISTS (SELECT 1 FROM last_me WHERE user_id <> ?1)"
                ))?
                .execute([user_id])?;
        }
        for (table, position) in [("drafts_saved_as", "last_position"), ("drafts_meant", "at")] {
            let is_other = "EXISTS (SELECT 1 FROM last_me WHERE user_id <> ?1)";
            self.forget_undos(table, position, is_other, [user_id])?;
        }
        self.forget_raws()
    }
}
