//! The outbox: Actions queued on this Device, laid over the server's state
//! until it holds them (sync spec, section 9; ADR 0010).
//!
//! The `messages` table is only ever the server's state. What the apps read is
//! that with the outbox replayed over it: [`waiting_on_thread`] finds the
//! changes that lie over a Thread, and [`Shown::replay`] applies one. `labels.rs` does the same for
//! the Labels themselves. A write to the outbox works out the rows of the Threads it touches again,
//! so listing a View costs the same however many Actions wait.

use std::collections::{BTreeMap, HashMap, HashSet};

use posthouse_protocol::{
    Action, ActionOutcome, ActionResult, Change, Flag, Label, LabelRole, MAX_ACTION_MESSAGES,
    MAX_ACTIONS, MailboxRoles, Problem, change_labels_of, is_meant_for, is_to_be_deleted,
};
use rusqlite::types::{FromSql, FromSqlResult, ToSql, ToSqlOutput, ValueRef};
use rusqlite::{Connection, OptionalExtension, params};
use uuid::Uuid;

use super::drafts::{OpenDraft, Written, messages_now, shown_new, waiting_for};
use super::files::{Raw, raw_of};
use super::labels::{current_label, labels_before, labels_now};
use super::meant::{Meant, Texts, meant_by, messages_meant};
use super::reads::{LABELS_OF, labels_of, mailbox_roles, system_label};
use super::replies::FIRST_JOINS;
use super::sending::Sending;
use super::{Error, Result, Store, Writes};

/// The most bytes of Actions sent in one batch: the server takes 64 KiB, and
/// this leaves room for what surrounds them. One Action always fits.
pub(super) const BATCH_BYTES: usize = 60 * 1024;

/// The most drafts one Action names, each with its hash, so that it fits in a batch however many
/// other Messages it names.
const MAX_ACTION_DRAFTS: usize = 100;

/// A place in the outbox. Every Action takes the next, and so does whatever an earlier choice has
/// to be told apart from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Position(i64);

impl Position {
    /// Before every Action.
    pub(super) const START: Position = Position(0);
    /// After every Action.
    pub(super) const END: Position = Position(i64::MAX);

    /// The one before this.
    pub(super) fn before(self) -> Position {
        Position(self.0 - 1)
    }
}

/// For the bridge, which hands an app the number to give back.
impl From<i64> for Position {
    fn from(position: i64) -> Position {
        Position(position)
    }
}

impl From<Position> for i64 {
    fn from(position: Position) -> i64 {
        position.0
    }
}

impl ToSql for Position {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        self.0.to_sql()
    }
}

impl FromSql for Position {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Position> {
        i64::column_result(value).map(Position)
    }
}

/// The version in the result of an Action `o` of the Mailbox `?1`, if it is of the History the
/// store's copy is of.
pub(super) const RESULT_HERE: &str = "CASE WHEN o.result_history =
    (SELECT synced_history FROM mailboxes WHERE id = ?1) THEN o.result_version END";

/// What a Message shows of what Actions change.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Shown {
    /// The version of the server's copy that the changes are laid over.
    pub(super) version: i64,
    /// Its raw message's hash, which says whether a change was meant for it.
    pub(super) raw: String,
    pub(super) read: bool,
    pub(super) starred: bool,
    pub(super) answered: bool,
    /// The IDs of its Labels.
    pub(super) labels: Vec<Uuid>,
    /// Whether it was deleted for good here, so it shows nowhere.
    pub(super) is_deleted: bool,
}

impl Shown {
    fn flag(&mut self, flag: Flag) -> &mut bool {
        match flag {
            Flag::Read => &mut self.read,
            Flag::Starred => &mut self.starred,
            Flag::Answered => &mut self.answered,
        }
    }

    /// Applies the change, as the server will.
    fn replay(&mut self, change: &Change, inbox: Option<Uuid>) {
        match change {
            Change::ChangeLabels { add, remove, .. } => {
                change_labels_of(&mut self.labels, add, remove, inbox);
            }
            Change::DeleteLabel { label_id } => {
                if self.labels.contains(label_id) {
                    change_labels_of(&mut self.labels, &[], &[*label_id], inbox);
                }
            }
            // What a draft says is laid over it apart from this, by `drafts.rs`.
            // Nor does one that is deleted show anything, which `Waiting` sees to.
            Change::CreateLabel { .. }
            | Change::RenameLabel { .. }
            | Change::SaveDraft { .. }
            | Change::Send { .. }
            | Change::DeleteForever { .. } => {}
            Change::ChangeFlags { add, remove, .. } => {
                for flag in add {
                    *self.flag(*flag) = true;
                }
                for flag in remove {
                    *self.flag(*flag) = false;
                }
            }
        }
    }

    /// Whether it puts its Thread in the View of this Label. One in Trash counts only towards that.
    pub(super) fn is_listed_under(&self, label: Uuid, trash: Option<Uuid>) -> bool {
        !self.is_deleted
            && self.labels.contains(&label)
            && (trash == Some(label) || !trash.is_some_and(|trash| self.labels.contains(&trash)))
    }

    /// The Flags that are set.
    pub(super) fn flags(mut self) -> Vec<Flag> {
        [Flag::Read, Flag::Starred, Flag::Answered]
            .into_iter()
            .filter(|flag| *self.flag(*flag))
            .collect()
    }
}

/// Labels, by ID, to add to and remove from some Messages.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LabelChange {
    pub message_ids: Vec<Uuid>,
    pub add: Vec<Uuid>,
    pub remove: Vec<Uuid>,
}

/// What a change of Labels did, for an undo.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LabelsDone {
    /// What it did to the Messages it altered, whose opposite is an undo.
    pub changes: Vec<LabelChange>,
    /// What an undo or a redo of it names it by: its position in the outbox. `None` if it altered
    /// nothing.
    pub at: Option<Position>,
}

/// What setting or clearing a Flag did, for an undo.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FlagDone {
    /// Those that didn't show it so already.
    pub message_ids: Vec<Uuid>,
    /// As in [`LabelsDone`].
    pub at: Option<Position>,
}

/// The changes waiting on some Messages, in order, as the server will make them.
pub(super) struct Waiting {
    /// Each with the version in its result, once the server has applied it.
    changes: Vec<(Change, Option<i64>)>,
    /// Where a Message goes that one of them leaves with no Label.
    inbox: Option<Uuid>,
    /// Which are drafts, have been sent and are in Trash, if any of them asks.
    roles: MailboxRoles,
}

impl Waiting {
    /// Reads Actions, in order. Among them must be each that makes or deletes one of the Mailbox's
    /// Labels, since the server passes over a Label to add that isn't there when its turn comes.
    fn read(
        conn: &Connection,
        mailbox_id: Uuid,
        actions: impl Iterator<Item = rusqlite::Result<(String, Option<i64>)>>,
    ) -> Result<Waiting> {
        let mut held =
            conn.prepare_cached("SELECT 1 FROM labels WHERE mailbox_id = ?1 AND id = ?2")?;
        let (mut made, mut deleted) = (Vec::new(), Vec::new());
        let mut changes = Vec::new();
        for action in actions {
            let (action, result) = action?;
            let mut change = serde_json::from_str::<Action>(&action)?.change;
            match &mut change {
                Change::ChangeLabels { add, .. } => {
                    let mut known = Vec::with_capacity(add.len());
                    for label in add.iter() {
                        if !deleted.contains(label)
                            && (made.contains(label) || held.exists(params![mailbox_id, label])?)
                        {
                            known.push(*label);
                        }
                    }
                    *add = known;
                }
                Change::ChangeFlags { .. } => {}
                Change::CreateLabel { label_id, .. } => {
                    made.push(*label_id);
                    continue;
                }
                Change::RenameLabel { .. } => continue,
                // It says what the changes around it were meant for.
                Change::SaveDraft { .. } | Change::Send { .. } | Change::DeleteForever { .. } => {}
                Change::DeleteLabel { label_id } => deleted.push(*label_id),
            }
            changes.push((change, result));
        }
        let inbox = match changes.is_empty() {
            true => None,
            false => system_label(conn, mailbox_id, LabelRole::Inbox)?,
        };
        let asks = |change: &Change| {
            names_text(change)
                || matches!(change, Change::DeleteForever { .. } | Change::Send { .. })
        };
        let roles = match changes.iter().any(|(change, _)| asks(change)) {
            true => mailbox_roles(conn, mailbox_id)?,
            false => MailboxRoles::default(),
        };
        Ok(Waiting {
            changes,
            inbox,
            roles,
        })
    }

    pub(super) fn is_empty(&self) -> bool {
        self.changes.is_empty()
    }

    /// Lays the changes over the Messages, in order. Deleting a Label is for any that carry it. One
    /// the server applied before it sent the Message is in that already, with whatever came after,
    /// so making it again could leave the Message as the server never had it.
    pub(super) fn lay_over(&self, messages: &mut HashMap<Uuid, &mut Shown>) {
        self.lay_over_text(messages, None);
    }

    /// [`Waiting::lay_over`], with each draft as it is with this text, which may be another
    /// window's than the last one saved.
    fn lay_over_text(&self, messages: &mut HashMap<Uuid, &mut Shown>, text: Option<&str>) {
        let (mut texts, saves) = self.first_texts(messages, text);
        for (at, (change, result)) in self.changes.iter().enumerate() {
            if let Change::SaveDraft {
                message_id, raw, ..
            } = change
            {
                if saves.contains(&at) {
                    texts.insert(*message_id, raw.clone());
                }
                // The server keeps a save of a draft that is gone as a new one.
                if let Some(shown) = messages.get_mut(message_id).filter(|s| s.is_deleted) {
                    shown.is_deleted = false;
                    shown.labels = self.roles.drafts.into_iter().collect();
                    (shown.read, shown.starred, shown.answered) = (true, false, false);
                }
                continue;
            }
            if let Change::Send { message_id, .. } = change {
                // It is a draft until the server has taken it, which may be never.
                if let Some(shown) = messages.get_mut(message_id)
                    && result.is_some_and(|version| shown.version < version)
                {
                    let MailboxRoles { drafts, sent, .. } = self.roles;
                    let (sent, drafts) = (sent.as_slice(), drafts.as_slice());
                    change_labels_of(&mut shown.labels, sent, drafts, self.inbox);
                    shown.read = true;
                }
                continue;
            }
            let replay = |shown: &mut Shown| {
                if !shown.is_deleted && result.is_none_or(|version| shown.version < version) {
                    shown.replay(change, self.inbox);
                }
            };
            let drafts = match change {
                Change::DeleteLabel { .. } => {
                    messages.values_mut().for_each(|shown| replay(shown));
                    continue;
                }
                Change::ChangeLabels { drafts, .. } | Change::DeleteForever { drafts, .. } => {
                    Some(drafts)
                }
                _ => None,
            };
            for message_id in change.message_ids() {
                let Some(shown) = messages.get_mut(message_id) else {
                    continue;
                };
                let now = texts.get(message_id).map(String::as_str);
                let now = now.or(text).unwrap_or(&shown.raw);
                let meant = drafts.and_then(|drafts| drafts.get(message_id));
                let MailboxRoles { drafts, sent, .. } = self.roles;
                if let Change::DeleteForever { .. } = change {
                    let meant = meant.map(String::as_str);
                    shown.is_deleted |= result.is_none_or(|version| shown.version < version)
                        && is_to_be_deleted(meant, now, &shown.labels, self.roles);
                } else if meant
                    .is_none_or(|meant| is_meant_for(meant, now, &shown.labels, drafts, sent))
                {
                    replay(shown);
                }
            }
        }
    }

    /// What each draft said before the first of its saves here that made what it says now, or
    /// `text`, and where among the changes those saves are. Any other save is another window's.
    fn first_texts(
        &self,
        messages: &HashMap<Uuid, &mut Shown>,
        text: Option<&str>,
    ) -> (HashMap<Uuid, String>, HashSet<usize>) {
        let (mut texts, mut saves) = (HashMap::new(), HashSet::new());
        if !self.changes.iter().any(|(change, _)| names_text(change)) {
            return (texts, saves);
        }
        for (at, (change, result)) in self.changes.iter().enumerate().rev() {
            let Change::SaveDraft {
                message_id,
                base_raw,
                raw,
                ..
            } = change
            else {
                continue;
            };
            let Some(shown) = messages.get(message_id) else {
                continue;
            };
            let said = texts.entry(*message_id).or_insert_with(|| {
                // The last save is what it says, unless the server's copy came after that.
                let is_last = result.is_none_or(|version| shown.version < version);
                let last = if is_last { raw } else { &shown.raw };
                text.unwrap_or(last).to_owned()
            });
            if said == raw {
                *said = base_raw.clone().unwrap_or_default();
                saves.insert(at);
            }
        }
        (texts, saves)
    }
}

/// Whether the change is only for a draft that has the text it names.
fn names_text(change: &Change) -> bool {
    match change {
        Change::ChangeLabels { drafts, .. } | Change::DeleteForever { drafts, .. } => {
            !drafts.is_empty()
        }
        _ => false,
    }
}

/// The changes waiting on any of the Thread's Messages.
pub(super) fn waiting_on_thread(
    conn: &Connection,
    mailbox_id: Uuid,
    thread_id: Uuid,
) -> Result<Waiting> {
    // A `CROSS JOIN` keeps the order written, or SQLite starts from everything waiting.
    let mut waiting = conn.prepare_cached(&format!(
        "SELECT o.action, {RESULT_HERE} FROM outbox o WHERE o.position IN (
           SELECT o.position FROM messages m
           CROSS JOIN outbox_messages o ON o.mailbox_id = m.mailbox_id AND o.message_id = m.id
           WHERE m.mailbox_id = ?1 AND m.thread_id = ?2
           UNION ALL
           -- A draft the server has yet to hear of is in a Thread with its own ID, or in that of
           -- what it answers.
           SELECT position FROM outbox_messages WHERE mailbox_id = ?1 AND message_id = ?2
           UNION ALL
           SELECT n.position FROM outbox_drafts d
           JOIN messages j ON j.mailbox_id = d.mailbox_id AND j.id = {FIRST_JOINS}
           JOIN outbox_messages n ON n.mailbox_id = d.mailbox_id AND n.message_id = d.message_id
           WHERE d.mailbox_id = ?1 AND j.thread_id = ?2
           UNION ALL SELECT position FROM outbox_labels WHERE mailbox_id = ?1)
         ORDER BY o.position"
    ))?;
    let actions = waiting.query_map(params![mailbox_id, thread_id], |row| {
        Ok((row.get(0)?, row.get(1)?))
    })?;
    Waiting::read(conn, mailbox_id, actions)
}

/// An Action the outbox gave up, which the person is to be told of.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DroppedAction {
    /// Which one, for [`Writes::forget_dropped`]. It is no [`Position`]: these have their own
    /// order.
    pub position: i64,
    /// `None` for one from an engine that didn't note it.
    pub mailbox_id: Option<Uuid>,
    pub change: Change,
    /// The Labels it names that the store held.
    pub labels: Vec<Label>,
    /// The subject of the first Message it names, if the store held it.
    pub subject: Option<String>,
    /// For a `send`, the draft that has its text now, unless that has gone since.
    pub draft: Option<OpenDraft>,
    pub reason: DropReason,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DropReason {
    /// The server rejected it, for this reason.
    Rejected(Problem),
    /// The User can no longer open its Mailbox, or it was deleted.
    MailboxGone,
    /// It waited longer than the server remembers Actions.
    TooOld,
    /// Of a `send`: the server kept the save before it as another draft, since another Device had
    /// sent this one.
    SentElsewhere,
    /// Of a `send`: the same, since another Device had deleted this one for good.
    DeletedElsewhere,
}

impl DropReason {
    pub(super) fn name(&self) -> &'static str {
        match self {
            DropReason::Rejected(_) => "rejected",
            DropReason::MailboxGone => "mailbox_gone",
            DropReason::TooOld => "too_old",
            DropReason::SentElsewhere => "sent_elsewhere",
            DropReason::DeletedElsewhere => "deleted_elsewhere",
        }
    }
}

/// An Action's result, without the wrapper that says the server had seen it.
fn original(result: &ActionResult) -> &ActionOutcome {
    match &result.outcome {
        ActionOutcome::Duplicate { original } => self::original(original),
        outcome => outcome,
    }
}

/// What the Actions that stay behind touch, which says what must stay behind them.
#[derive(Default)]
struct Held {
    messages: HashSet<Uuid>,
    /// The Labels put on or taken off a Message.
    used: HashSet<Uuid>,
    /// The Labels made, renamed or deleted.
    changed: HashSet<Uuid>,
    has_deleted: bool,
}

impl Held {
    /// Whether the server must apply this after something held, or the two would end otherwise than
    /// the person saw. This is the one place that says what may pass what:
    /// - What is done to a Message keeps its order. That is all a Flag or a save depends on.
    /// - Labels compete for names, so making, renaming and deleting them keeps its order.
    /// - Putting a Label on mail comes after the change that made it, or that renames or deletes
    ///   it.
    /// - Mail that loses its last Label goes to the Inbox. So deleting a Label, which may do that
    ///   to any Message, keeps its order with every change of the Labels on mail.
    fn stops(&self, change: &Change) -> bool {
        let is_used = |id| self.used.contains(id);
        let is_changed = |id| self.changed.contains(id);
        change
            .message_ids()
            .iter()
            .any(|id| self.messages.contains(id))
            || match change {
                Change::ChangeLabels { add, remove, .. } => {
                    self.has_deleted || add.iter().chain(remove).any(is_changed)
                }
                Change::CreateLabel { .. } => !self.changed.is_empty(),
                Change::RenameLabel { .. } => {
                    !self.changed.is_empty() || labels_changed(change).iter().any(is_used)
                }
                Change::DeleteLabel { .. } => !self.changed.is_empty() || !self.used.is_empty(),
                Change::ChangeFlags { .. }
                | Change::SaveDraft { .. }
                | Change::Send { .. }
                | Change::DeleteForever { .. } => false,
            }
    }

    fn add(&mut self, change: &Change) {
        self.messages.extend(change.message_ids());
        self.changed.extend(labels_changed(change));
        self.has_deleted |= matches!(change, Change::DeleteLabel { .. });
        if let Change::ChangeLabels { add, remove, .. } = change {
            self.used.extend(add.iter().chain(remove));
        }
    }
}

/// The Labels that a change makes, renames or deletes.
fn labels_changed(change: &Change) -> Vec<Uuid> {
    match change {
        Change::CreateLabel { label_id, .. } | Change::DeleteLabel { label_id } => vec![*label_id],
        Change::RenameLabel {
            label_id, nested, ..
        } => {
            let nested = nested.iter().map(|new| new.label_id);
            nested.chain([*label_id]).collect()
        }
        Change::ChangeLabels { .. }
        | Change::ChangeFlags { .. }
        | Change::SaveDraft { .. }
        | Change::Send { .. }
        | Change::DeleteForever { .. } => Vec::new(),
    }
}

/// The next Actions to send. Neither saves nor sends of drafts are among them, nor what must come after one that
/// waits ([`Held::stops`]).
fn next_batch(conn: &Connection, mailbox_id: Uuid) -> Result<Vec<Action>> {
    let mut unsent = conn.prepare_cached(
        "SELECT action FROM outbox WHERE mailbox_id = ?1 AND result_version IS NULL
         ORDER BY position",
    )?;
    let mut rows = unsent.query(params![mailbox_id])?;
    let (mut batch, mut bytes) = (Vec::new(), 0);
    let mut held = Held::default();
    // The Labels being made.
    let mut unsettled: Vec<String> = Vec::new();
    while batch.len() < MAX_ACTIONS
        && let Some(row) = rows.next()?
    {
        let json: String = row.get(0)?;
        let action: Action = serde_json::from_str(&json)?;
        let goes_alone = matches!(
            action.change,
            Change::SaveDraft { .. } | Change::Send { .. }
        );
        if goes_alone || held.stops(&action.change) {
            held.add(&action.change);
            continue;
        }
        bytes += json.len() + 1;
        if bytes > BATCH_BYTES && !batch.is_empty() {
            break;
        }
        if unsettled.iter().any(|id| json.contains(id)) {
            break;
        }
        if let Change::CreateLabel { label_id, .. } = &action.change {
            unsettled.push(label_id.to_string());
        }
        batch.push(action);
    }
    Ok(batch)
}

/// The Labels that a change adds, takes off, renames or deletes.
fn labels_named(change: &Change) -> Vec<&Uuid> {
    match change {
        Change::ChangeLabels { add, remove, .. } => add.iter().chain(remove).collect(),
        Change::ChangeFlags { .. }
        | Change::CreateLabel { .. }
        | Change::SaveDraft { .. }
        | Change::Send { .. }
        | Change::DeleteForever { .. } => Vec::new(),
        Change::RenameLabel { label_id, .. } | Change::DeleteLabel { label_id } => vec![label_id],
    }
}

/// A save or a send of a draft that is next to go, with the raw message it names.
pub(crate) struct NextSave {
    pub(crate) position: Position,
    pub(crate) draft: Uuid,
    pub(crate) hash: String,
    pub(crate) raw: Raw,
    pub(crate) action: Action,
}

/// The largest raw message that goes ahead of a larger one queued before it, in bytes. The server
/// keeps no part of one this small, so it goes whole.
pub(super) const SMALL: i64 = 64 * 1024;

/// The position of the next save or `send` of a draft to go, and its draft, but for the drafts `waiting`. One behind
/// anything else done to the same draft goes after that, and the result may change what it says. A
/// small one goes first, so that it needn't wait for all of a large one to be uploaded.
fn next_save(
    conn: &Connection,
    mailbox_id: Uuid,
    waiting: &HashSet<Uuid>,
) -> Result<Option<(Position, Uuid)>> {
    let mut saves = conn.prepare_cached(
        "SELECT d.position, d.message_id FROM outbox_drafts d
         JOIN outbox o ON o.position = d.position
         WHERE d.mailbox_id = ?1 AND o.result_version IS NULL AND NOT EXISTS (
           SELECT 1 FROM outbox_messages n JOIN outbox p ON p.position = n.position
           WHERE n.mailbox_id = d.mailbox_id AND n.message_id = d.message_id
             AND n.position < d.position AND p.result_version IS NULL)
         ORDER BY d.message ->> 'size' > ?2, d.position",
    )?;
    let mut rows = saves.query(params![mailbox_id, SMALL])?;
    while let Some(row) = rows.next()? {
        let draft: Uuid = row.get(1)?;
        if !waiting.contains(&draft) {
            return Ok(Some((row.get(0)?, draft)));
        }
    }
    Ok(None)
}

/// Splits what an Action is to name into as many as it takes: Messages, each with its raw message
/// if it is a draft.
pub(super) fn batches(
    messages: impl Iterator<Item = (Uuid, Option<String>)>,
) -> Vec<(Vec<Uuid>, BTreeMap<Uuid, String>)> {
    let mut batches: Vec<(Vec<Uuid>, BTreeMap<_, _>)> = Vec::new();
    for (message_id, raw) in messages {
        let has_room = |(message_ids, drafts): &&mut (Vec<Uuid>, BTreeMap<_, _>)| {
            message_ids.len() < MAX_ACTION_MESSAGES && drafts.len() < MAX_ACTION_DRAFTS
        };
        let batch = match batches.last_mut().filter(has_room) {
            Some(batch) => batch,
            None => batches.push_mut(Default::default()),
        };
        batch.0.push(message_id);
        batch.1.extend(raw.map(|raw| (message_id, raw)));
    }
    batches
}

/// What the Message shows, or `None` if the store doesn't hold it, or it was deleted for good here.
pub(super) fn shown(
    conn: &Connection,
    mailbox_id: Uuid,
    message_id: Uuid,
) -> Result<Option<Shown>> {
    shown_with(conn, mailbox_id, message_id, None)
}

/// [`shown`], for a draft with this text, which may be another window's than the last one saved.
fn shown_with(
    conn: &Connection,
    mailbox_id: Uuid,
    message_id: Uuid,
    text: Option<&str>,
) -> Result<Option<Shown>> {
    let shown = laid_over(conn, mailbox_id, message_id, text)?;
    Ok(shown.filter(|shown| !shown.is_deleted))
}

/// Whether the Message was deleted for good here, which has yet to sync. With `text`, whether a
/// draft with that was.
pub(super) fn is_deleted(
    conn: &Connection,
    mailbox_id: Uuid,
    message_id: Uuid,
    text: Option<&str>,
) -> Result<bool> {
    let shown = laid_over(conn, mailbox_id, message_id, text)?;
    Ok(shown.is_some_and(|shown| shown.is_deleted))
}

/// The Message with the outbox laid over it, or `None` if there is neither.
fn laid_over(
    conn: &Connection,
    mailbox_id: Uuid,
    message_id: Uuid,
    text: Option<&str>,
) -> Result<Option<Shown>> {
    let held = conn
        .prepare_cached(
            "SELECT read, starred, answered, version, raw FROM messages
             WHERE mailbox_id = ?1 AND id = ?2",
        )?
        .query_row(params![mailbox_id, message_id], |row| {
            Ok(Shown {
                read: row.get(0)?,
                starred: row.get(1)?,
                answered: row.get(2)?,
                version: row.get(3)?,
                raw: row.get(4)?,
                labels: Vec::new(),
                is_deleted: false,
            })
        })
        .optional()?;
    let mut shown = match held {
        Some(mut shown) => {
            let mut labels = conn.prepare_cached(LABELS_OF)?;
            shown.labels = labels_of(&mut labels, mailbox_id, message_id)?;
            shown
        }
        None if waiting_for(conn, mailbox_id, message_id)?.is_some() => {
            shown_new(conn, mailbox_id)?
        }
        None => return Ok(None),
    };
    let mut waiting = conn.prepare_cached(&format!(
        "SELECT o.action, {RESULT_HERE} FROM outbox o WHERE o.position IN (
           SELECT position FROM outbox_messages WHERE mailbox_id = ?1 AND message_id = ?2
           UNION ALL SELECT position FROM outbox_labels WHERE mailbox_id = ?1)
         ORDER BY o.position"
    ))?;
    let actions = waiting.query_map(params![mailbox_id, message_id], |row| {
        Ok((row.get(0)?, row.get(1)?))
    })?;
    Waiting::read(conn, mailbox_id, actions)?
        .lay_over_text(&mut HashMap::from([(message_id, &mut shown)]), text);
    Ok(Some(shown))
}

fn outbox_position(conn: &Connection) -> Result<Position> {
    Ok(conn
        .prepare_cached(
            "SELECT coalesce((SELECT seq FROM sqlite_sequence WHERE name = 'outbox'), 0)",
        )?
        .query_row([], |row| row.get(0))?)
}

impl Writes<'_> {
    /// Takes the next save or `send` to go, but for the drafts `waiting`. The server may have a save
    /// from now on, so what is typed next is another: one that is on its way always gets there,
    /// however slow its upload is. A `send` can still be withdrawn, until [`Writes::begin_send`].
    pub(crate) fn begin_save(
        &self,
        mailbox_id: Uuid,
        waiting: &HashSet<Uuid>,
    ) -> Result<Option<NextSave>> {
        let Some((position, draft)) = next_save(self.tx, mailbox_id, waiting)? else {
            return Ok(None);
        };
        self.tx
            .prepare_cached("UPDATE outbox_drafts SET tried = max(tried, 1) WHERE position = ?1")?
            .execute([position])?;
        let (hash, action): (String, String) = self
            .tx
            .prepare_cached(
                "SELECT d.raw, o.action FROM outbox_drafts d
                 JOIN outbox o ON o.position = d.position WHERE d.position = ?1",
            )?
            .query_row([position], |row| Ok((row.get(0)?, row.get(1)?)))?;
        let raw = raw_of(self.tx, &hash)?.ok_or(Error::DraftGone)?;
        let action = serde_json::from_str(&action)?;
        Ok(Some(NextSave {
            position,
            draft,
            hash,
            raw,
            action,
        }))
    }

    /// Sets or clears the Flag on each of these Messages that doesn't show it
    /// so already, by queueing an Action, and returns those. `now` is in seconds since 1970.
    ///
    /// The server can keep a draft as another Message at any time. So `as_of` says when these were
    /// what the person meant: [`Store::outbox_position`] as they chose them, or for an undo or a
    /// redo, the `at` of the change it is of. It is then for what they are by now
    /// ([`Store::messages_now`]). With none, it is for these. A draft that was chosen before a save
    /// stays the Message it was, whatever the server then makes of that save.
    pub fn set_flag(
        &self,
        mailbox_id: Uuid,
        message_ids: &[Uuid],
        flag: Flag,
        set: bool,
        as_of: Option<Position>,
        now: i64,
    ) -> Result<FlagDone> {
        self.require_mailbox(mailbox_id)?;
        let mut at = None;
        let mut changing = Vec::new();
        let message_ids = match as_of {
            Some(at) => messages_now(self.tx, mailbox_id, message_ids, at)?,
            None => message_ids.to_vec(),
        };
        for message_id in message_ids {
            let shown = self.shown(mailbox_id, message_id)?;
            if shown.is_some_and(|mut shown| *shown.flag(flag) != set) {
                changing.push(message_id);
            }
        }
        for message_ids in changing.chunks(MAX_ACTION_MESSAGES) {
            let (add, remove) = if set {
                (vec![flag], vec![])
            } else {
                (vec![], vec![flag])
            };
            let change = Change::ChangeFlags {
                message_ids: message_ids.to_vec(),
                add,
                remove,
            };
            at = Some(self.queue_aimed(mailbox_id, change, as_of, now)?);
        }
        Ok(FlagDone {
            message_ids: changing,
            at,
        })
    }

    /// Makes each change, by queueing Actions, to those of its Messages that it alters. Returns
    /// what that did to them, so the opposite puts each one's Labels back as they were: a Label a
    /// Message carried already isn't among those it gained. An undo of several changes that touch
    /// the same Messages must also reverse their order, since each was made over the one before it.
    /// `as_of` is as for [`Writes::set_flag`]. `now` is in seconds since 1970.
    ///
    /// For a draft it is for the text that the person saw, or what this Device has saved in its
    /// place since. So nothing is done to a draft that another Device's text has come into, here or
    /// once the server finds that.
    ///
    /// What it returns is what the Messages show, so one that would have been left with no Label has
    /// gained Inbox. A Label that has been replaced since is found by its old ID. One to add that
    /// isn't there is passed over, as on the server.
    pub fn change_labels(
        &self,
        mailbox_id: Uuid,
        changes: &[LabelChange],
        as_of: Option<Position>,
        now: i64,
    ) -> Result<LabelsDone> {
        self.require_mailbox(mailbox_id)?;
        let mut meant = Vec::with_capacity(changes.len());
        for change in changes {
            let messages = meant_by(self.tx, mailbox_id, &change.message_ids, as_of)?;
            meant.push((messages, &change.add[..], &change.remove[..]));
        }
        self.change_meant(mailbox_id, meant, as_of, now)
    }

    /// Makes each change, which is some Messages with the Labels to add and to remove, for
    /// [`Writes::change_labels`].
    pub(super) fn change_meant(
        &self,
        mailbox_id: Uuid,
        changes: Vec<(Vec<Meant>, &[Uuid], &[Uuid])>,
        as_of: Option<Position>,
        now: i64,
    ) -> Result<LabelsDone> {
        let known: Vec<Uuid> = labels_now(self.tx, mailbox_id)?
            .iter()
            .map(|label| label.id)
            .collect();
        let inbox = system_label(self.tx, mailbox_id, LabelRole::Inbox)?;
        let roles = mailbox_roles(self.tx, mailbox_id)?;
        let mut done = LabelsDone::default();
        // Every draft altered, with the text that was for.
        let mut drafts = Vec::new();
        for (messages, add, remove) in changes {
            let add = self.current_labels(mailbox_id, add)?;
            let remove = self.current_labels(mailbox_id, remove)?;
            let mut adding = add.clone();
            adding.retain(|label| known.contains(label));
            let mut altering = Vec::new();
            // One for each set of Labels that came and went.
            let mut altered: Vec<LabelChange> = Vec::new();
            for Meant { message_id, raw } in messages {
                let meant = Meant { message_id, raw };
                let Some((before, raw)) = self.labels_meant(mailbox_id, meant, as_of, roles)?
                else {
                    continue;
                };
                let mut after = before.clone();
                change_labels_of(&mut after, &adding, &remove, inbox);
                if after == before {
                    continue;
                }
                // One that waits to be sent is only moved to Trash, which calls the sending off.
                let sends = Sending::waiting(self.tx, mailbox_id, message_id)?;
                if !sends.is_empty() {
                    let send = sends.iter().find(|send| raw.as_ref() == Some(&send.raw));
                    let is_deleted = roles.trash.is_some_and(|trash| adding.contains(&trash));
                    match send.filter(|send| is_deleted && !send.is_tried()) {
                        Some(send) => self.withdraw_send(mailbox_id, message_id, send.position)?,
                        None => continue,
                    }
                }
                altering.push((message_id, raw));
                let only_in = |these: &[Uuid], those: &[Uuid]| -> Vec<Uuid> {
                    let mut only = these.to_vec();
                    only.retain(|label| !those.contains(label));
                    only
                };
                let (add, remove) = (only_in(&after, &before), only_in(&before, &after));
                match altered
                    .iter_mut()
                    .find(|a| a.add == add && a.remove == remove)
                {
                    Some(alike) => alike.message_ids.push(message_id),
                    None => altered.push(LabelChange {
                        message_ids: vec![message_id],
                        add,
                        remove,
                    }),
                }
            }
            // The whole change goes to the server, which may know of others to these Messages.
            for (message_ids, texts) in batches(altering.into_iter()) {
                drafts.extend(texts.iter().map(|(id, raw)| (*id, raw.clone())));
                let change = Change::ChangeLabels {
                    message_ids,
                    add: add.clone(),
                    remove: remove.clone(),
                    drafts: texts,
                };
                done.at = Some(self.queue_aimed(mailbox_id, change, as_of, now)?);
            }
            done.changes.append(&mut altered);
        }
        if let Some(at) = done.at.filter(|_| !drafts.is_empty()) {
            self.note_meant(mailbox_id, at, &drafts)?;
            // Whoever chooses something next doesn't name this change by it.
            self.take_position()?;
        }
        Ok(done)
    }

    /// The Labels that a Message shows, for a change `as_of` this position, and for a draft the
    /// text that the change is for: `raw`, or what it showed then. `None` if there is nothing to
    /// change: it isn't here, or it has another text by now, or was sent.
    pub(super) fn labels_meant(
        &self,
        mailbox_id: Uuid,
        Meant { message_id, raw }: Meant,
        as_of: Option<Position>,
        MailboxRoles { drafts, sent, .. }: MailboxRoles,
    ) -> Result<Option<(Vec<Uuid>, Option<String>)>> {
        let raw = match raw {
            Some(raw) => {
                if !Texts::of(self.tx, mailbox_id, message_id)?.has(&raw) {
                    return Ok(None);
                }
                raw
            }
            None => {
                let Some(shown) = self.shown(mailbox_id, message_id)? else {
                    return Ok(None);
                };
                if !drafts.is_some_and(|drafts| shown.labels.contains(&drafts)) {
                    return Ok(Some((shown.labels, None)));
                }
                match Texts::of(self.tx, mailbox_id, message_id)?.chosen(as_of) {
                    Some(raw) => raw.to_owned(),
                    None => return Ok(None),
                }
            }
        };
        let Some(shown) = shown_with(self.tx, mailbox_id, message_id, Some(&raw))? else {
            return Ok(None);
        };
        let is_for = is_meant_for(&raw, &raw, &shown.labels, drafts, sent);
        Ok(is_for.then_some((shown.labels, Some(raw))))
    }

    /// These Labels, each once, with any that was replaced under the ID it has now.
    fn current_labels(&self, mailbox_id: Uuid, ids: &[Uuid]) -> Result<Vec<Uuid>> {
        let mut current = Vec::with_capacity(ids.len());
        for id in ids {
            let id = current_label(self.tx, mailbox_id, *id)?;
            if !current.contains(&id) {
                current.push(id);
            }
        }
        Ok(current)
    }

    /// Puts the Label `new` wherever the Mailbox's outbox names `old`. The Actions keep their IDs.
    pub(super) fn replace_label_in_outbox(
        &self,
        mailbox_id: Uuid,
        old: Uuid,
        new: Uuid,
    ) -> Result<()> {
        let waiting = self
            .tx
            .prepare_cached("SELECT position, action FROM outbox WHERE mailbox_id = ?1")?
            .query_map([mailbox_id], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<Vec<(Position, String)>>>()?;
        for (position, action) in waiting {
            let mut action: Action = serde_json::from_str(&action)?;
            let mut named: Vec<&mut Uuid> = match &mut action.change {
                Change::ChangeLabels { add, remove, .. } => add.iter_mut().chain(remove).collect(),
                // One that a rename lists or that is deleted later is never replaced, and System
                // labels are neither.
                _ => continue,
            };
            named.retain(|label| **label == old);
            let renamed = !named.is_empty();
            for label in named {
                *label = new;
            }
            if renamed {
                self.touch_under("position = ?1", [position])?;
                self.tx
                    .prepare_cached("UPDATE outbox SET action = ?2 WHERE position = ?1")?
                    .execute(params![position, serde_json::to_string(&action)?])?;
            }
        }
        Ok(())
    }

    /// Puts an Action at the end of the outbox, under a new ID, and returns its position.
    pub(super) fn queue(&self, mailbox_id: Uuid, change: Change, now: i64) -> Result<Position> {
        self.queue_aimed(mailbox_id, change, None, now)
    }

    /// Puts an Action in the last free place between these two in the outbox, as if it had been
    /// queued then with the later one. Does nothing if there is none, as before a delete that an
    /// older build queued.
    pub(super) fn queue_between(
        &self,
        mailbox_id: Uuid,
        after: Position,
        before: Position,
        change: Change,
    ) -> Result<()> {
        let free: Option<(Position, i64)> = self
            .tx
            .prepare_cached(
                "SELECT o.position - 1, (SELECT queued_at FROM outbox WHERE position = ?2)
                 FROM outbox o
                 WHERE o.position > ?1 AND o.position <= ?2
                   AND NOT EXISTS (SELECT 1 FROM outbox WHERE position = o.position - 1)
                 ORDER BY o.position DESC LIMIT 1",
            )?
            .query_row([after, before], |row| Ok((row.get(0)?, row.get(1)?)))
            .optional()?;
        if let Some((at, queued_at)) = free {
            self.queue_at(Some(at), mailbox_id, change, None, queued_at)?;
        }
        Ok(())
    }

    /// Takes the next position for something that isn't an Action, so that whatever is chosen
    /// before it can be told from what is chosen after.
    pub(super) fn take_position(&self) -> Result<Position> {
        let taken = self
            .tx
            .prepare_cached("UPDATE sqlite_sequence SET seq = seq + 1 WHERE name = 'outbox'")?
            .execute([])?;
        if taken == 0 {
            // SQLite makes the row with the first Action.
            self.tx.execute(
                "INSERT INTO sqlite_sequence (name, seq) VALUES ('outbox', 1)",
                [],
            )?;
        }
        outbox_position(self.tx)
    }

    /// [`Writes::queue`], for one whose Messages were named `as_of` an earlier position, if it was.
    /// Returns what an undo of it names it by, which is that one.
    fn queue_aimed(
        &self,
        mailbox_id: Uuid,
        change: Change,
        as_of: Option<Position>,
        now: i64,
    ) -> Result<Position> {
        self.queue_at(None, mailbox_id, change, as_of, now)
    }

    /// [`Writes::queue_aimed`], at this position if one is given, which must be free.
    fn queue_at(
        &self,
        at: Option<Position>,
        mailbox_id: Uuid,
        change: Change,
        as_of: Option<Position>,
        now: i64,
    ) -> Result<Position> {
        let action = Action {
            id: Uuid::now_v7(),
            change,
        };
        self.tx
            .prepare_cached(
                "INSERT INTO outbox (position, id, mailbox_id, action, queued_at, aimed_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            )?
            .execute(params![
                at,
                action.id,
                mailbox_id,
                serde_json::to_string(&action)?,
                now,
                as_of
            ])?;
        let position = Position(self.tx.last_insert_rowid());
        let mut name = self.tx.prepare_cached(
            "INSERT OR IGNORE INTO outbox_messages (mailbox_id, message_id, position)
             VALUES (?1, ?2, ?3)",
        )?;
        for message_id in action.change.message_ids() {
            name.execute(params![mailbox_id, message_id, position])?;
        }
        if let Change::CreateLabel { label_id, .. }
        | Change::RenameLabel { label_id, .. }
        | Change::DeleteLabel { label_id } = &action.change
        {
            self.tx
                .prepare_cached(
                    "INSERT INTO outbox_labels (mailbox_id, position, label_id)
                     VALUES (?1, ?2, ?3)",
                )?
                .execute(params![mailbox_id, position, label_id])?;
        }
        self.touch_under("position = ?1", params![position])?;
        Ok(as_of.unwrap_or(position))
    }

    pub(super) fn shown(&self, mailbox_id: Uuid, message_id: Uuid) -> Result<Option<Shown>> {
        shown(self.tx, mailbox_id, message_id)
    }

    /// Notes the Threads under Actions that name the Label, which has come or gone: what they do
    /// may have changed.
    pub(super) fn touch_under_label(&self, mailbox_id: Uuid, label_id: Uuid) -> Result<()> {
        self.touch_threads_under(
            "mailbox_id = ?1 AND instr(action, ?2) > 0",
            params![mailbox_id, label_id.to_string()],
        )
    }

    /// Notes the Threads that lie under the outbox's Actions `which` picks,
    /// which are about to join or leave it, and the Labels they change.
    fn touch_under(&self, which: &str, params: impl rusqlite::Params + Clone) -> Result<()> {
        let changed = self
            .tx
            .prepare_cached(&format!(
                "SELECT l.mailbox_id, l.label_id, o.action ->> 'type' = 'rename_label'
                 FROM outbox_labels l JOIN outbox o ON o.position = l.position
                 WHERE l.position IN (SELECT position FROM outbox WHERE {which})"
            ))?
            .query_map(params.clone(), |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })?
            .collect::<rusqlite::Result<Vec<(Uuid, Uuid, bool)>>>()?;
        for (mailbox_id, label_id, only_renames) in changed {
            if only_renames {
                self.note_view(mailbox_id, label_id);
            } else {
                self.touch_label(mailbox_id, label_id)?;
            }
        }
        self.touch_threads_under(which, params)
    }

    fn touch_threads_under(&self, which: &str, params: impl rusqlite::Params) -> Result<()> {
        let under = self
            .tx
            .prepare_cached(&format!(
                "SELECT DISTINCT m.mailbox_id, m.thread_id
                 FROM outbox_messages o
                 JOIN messages m ON m.mailbox_id = o.mailbox_id AND m.id = o.message_id
                 WHERE o.position IN (SELECT position FROM outbox WHERE {which})
                 -- And the Thread each draft has until the server has it.
                 UNION
                 SELECT d.mailbox_id, d.message_id FROM outbox_messages n
                 JOIN outbox_drafts d ON d.mailbox_id = n.mailbox_id AND d.message_id = n.message_id
                 WHERE n.position IN (SELECT position FROM outbox WHERE {which})
                 UNION
                 SELECT d.mailbox_id, j.thread_id FROM outbox_messages n
                 JOIN outbox_drafts d ON d.mailbox_id = n.mailbox_id AND d.message_id = n.message_id
                 JOIN messages j ON j.mailbox_id = d.mailbox_id AND j.id = d.joins
                 WHERE n.position IN (SELECT position FROM outbox WHERE {which})"
            ))?
            .query_map(params, |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<Vec<(Uuid, Uuid)>>>()?;
        for (mailbox_id, thread_id) in under {
            self.touch(mailbox_id, thread_id);
        }
        Ok(())
    }

    /// Keeps the results the server gave a batch while it was in `history`. A
    /// rejected Action leaves the outbox for [`Store::dropped_actions`], but for a Label whose name
    /// another has, when [`Writes::label_name_was_taken`] says what to do.
    /// Returns whether there is one to tell the person of.
    ///
    /// Results from a History that the store has since heard is over say nothing of what the server
    /// has now, so those Actions go again.
    pub fn record_results(
        &self,
        mailbox_id: Uuid,
        history: Uuid,
        results: &[ActionResult],
    ) -> Result<bool> {
        let is_over = self
            .tx
            .prepare_cached("SELECT 1 FROM last_me WHERE history <> ?1")?
            .exists([history])?;
        if is_over {
            return Ok(false);
        }
        let mut rejected = false;
        for result in results {
            match original(result) {
                ActionOutcome::Rejected { problem } => {
                    rejected |= self.reject(result.id, problem)?;
                }
                ActionOutcome::Applied { version, saved } => {
                    if !self.note_sent(result.id, *saved)? {
                        if let Some(saved) = saved {
                            rejected |= self.draft_saved_as(result.id, *version, *saved)?;
                        }
                        self.forget_yes(result.id)?;
                    }
                    self.tx
                        .prepare_cached(
                            "UPDATE outbox SET result_version = ?2, result_history = ?3
                             WHERE id = ?1",
                        )?
                        .execute(params![result.id, version, history])?;
                }
                ActionOutcome::Duplicate { .. } => unreachable!("unwrapped above"),
            }
        }
        self.settle_outbox(mailbox_id)?;
        Ok(rejected)
    }

    fn reject(&self, action_id: Uuid, problem: &Problem) -> Result<bool> {
        let rejected = self
            .tx
            .prepare_cached("SELECT mailbox_id, position, action FROM outbox WHERE id = ?1")?
            .query_row([action_id], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get::<_, String>(2)?))
            })
            .optional()?;
        if let Some((mailbox_id, position, action)) = rejected {
            let change = serde_json::from_str::<Action>(&action)?.change;
            if let Change::CreateLabel { label_id, name } = change {
                if problem.name() == Some("label-name-taken") {
                    return self
                        .label_name_was_taken(mailbox_id, position, label_id, name, problem);
                }
            } else if let Change::SaveDraft { .. } | Change::Send { .. } = change
                && problem.name() == Some("raw-not-uploaded")
            {
                // It is uploaded again, and named by a new Action. A `send` keeps when it was first
                // tried.
                self.queue_save_again(position, None)?;
                self.tx
                    .prepare_cached("UPDATE outbox_drafts SET tried = 0 WHERE position = ?1")?
                    .execute([position])?;
                return Ok(false);
            } else if self.is_superseded(mailbox_id, position, &change)? {
                self.touch_under("position = ?1", [position])?;
                self.tx
                    .prepare_cached("DELETE FROM outbox WHERE position = ?1")?
                    .execute([position])?;
                return Ok(false);
            }
        }
        let reason = DropReason::Rejected(problem.clone());
        self.drop_actions(&reason, "id = ?1", [action_id])
    }

    /// Takes each Action out of the outbox whose result's version the store
    /// has reached, in the same history. Its effect is in the server's state
    /// by then, unless something has changed it since.
    pub fn settle_outbox(&self, mailbox_id: Uuid) -> Result<()> {
        let settled = "mailbox_id = ?1 AND EXISTS (
            SELECT 1 FROM mailboxes m
            WHERE m.id = ?1 AND outbox.result_version <= m.synced_version
              AND outbox.result_history = m.synced_history)";
        self.touch_under(settled, [mailbox_id])?;
        self.forget_sent(settled, mailbox_id)?;
        self.tx
            .prepare_cached(&format!("DELETE FROM outbox WHERE {settled}"))?
            .execute([mailbox_id])?;
        self.forget_raws()
    }

    /// Forgets every result from another history than the one the server is
    /// in: a restore may have undone those Actions, so they are sent again
    /// (sync spec, section 5). It happens as soon as the store hears of the
    /// restore, so they go before any Action taken since.
    pub(crate) fn forget_results_before(&self, history: Uuid) -> Result<()> {
        self.tx
            .prepare_cached(
                "UPDATE outbox SET result_version = NULL, result_history = NULL
                 WHERE result_version IS NOT NULL AND result_history IS NOT ?1",
            )?
            .execute([history])?;
        Ok(())
    }

    /// Gives up the Mailbox's Actions that were queued before `then`, in
    /// seconds since 1970, and still have no result. Returns whether there
    /// were any. A save of a draft is never one: it goes as a new Action, taken `now`.
    pub fn drop_old_actions(&self, mailbox_id: Uuid, then: i64, now: i64) -> Result<bool> {
        self.renew_old_saves(mailbox_id, then, now)?;
        let dropped = self.drop_actions(
            &DropReason::TooOld,
            "mailbox_id = ?1 AND queued_at < ?2 AND result_version IS NULL",
            params![mailbox_id, then],
        )?;
        // What a `send` given up leaves to be saved is as old as that was.
        self.renew_old_saves(mailbox_id, then, now)?;
        Ok(dropped)
    }

    /// Gives up what waits for a Mailbox that is going. What has a result was
    /// applied, so it isn't lost.
    pub(super) fn drop_actions_of_gone(&self, mailbox_id: Uuid) -> Result<bool> {
        self.forget_sent("mailbox_id = ?1 AND result_version IS NOT NULL", mailbox_id)?;
        self.drop_actions(
            &DropReason::MailboxGone,
            "mailbox_id = ?1 AND result_version IS NULL",
            [mailbox_id],
        )
    }

    /// Moves the outbox's Actions `which` picks to `dropped_actions`. With one that makes a Label go
    /// those after it that name the Label, or the server would pass over them and nobody would know.
    /// But a rename of what it is nested under still renames the rest.
    pub(super) fn drop_actions(
        &self,
        reason: &DropReason,
        which: &str,
        params: impl rusqlite::Params + Clone,
    ) -> Result<bool> {
        self.touch_under(which, params.clone())?;
        let dropped = self
            .tx
            .prepare_cached(&format!(
                "SELECT position, mailbox_id FROM outbox WHERE {which} ORDER BY position"
            ))?
            .query_map(params, |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<Vec<(Position, Uuid)>>>()?;
        let mut waits = self
            .tx
            .prepare("SELECT action FROM outbox WHERE position = ?1")?;
        let problem = match reason {
            DropReason::Rejected(problem) => Some(serde_json::to_string(problem)?),
            _ => None,
        };
        for (position, mailbox_id) in &dropped {
            // It may have gone with the Label it names. And giving up a save changes the next one.
            let action: Option<String> =
                waits.query_row([position], |row| row.get(0)).optional()?;
            let Some(action) = action else {
                continue;
            };
            let change = serde_json::from_str::<Action>(&action)?.change;
            let named = labels_named(&change);
            // As they were called when it was taken.
            let mut labels = Vec::with_capacity(named.len());
            if !named.is_empty() {
                let held = labels_before(self.tx, *mailbox_id, *position)?;
                let held = |id: &&Uuid| held.iter().find(|label| label.id == **id).cloned();
                labels.extend(named.iter().filter_map(held));
            }
            let subject: Option<String> = self
                .tx
                .prepare_cached(
                    "SELECT message ->> 'subject' FROM outbox_drafts WHERE position = ?3
                     UNION ALL
                     SELECT subject FROM messages WHERE mailbox_id = ?1 AND id = ?2",
                )?
                .query_row(
                    params![mailbox_id, change.message_ids().first(), position],
                    |row| row.get(0),
                )
                .optional()?;
            let mut draft = None;
            let mut is_told = false;
            match &change {
                Change::SaveDraft {
                    message_id,
                    base_raw,
                    raw,
                    ..
                } => {
                    let base_raw = base_raw.as_deref();
                    self.unsave_draft(*mailbox_id, *message_id, *position, base_raw, raw)?;
                    // What the person hears is that it wasn't sent.
                    is_told = self.drop_sends_of(*mailbox_id, *message_id, raw, reason)?;
                }
                Change::Send { message_id, .. } => {
                    draft = self.keep_unsent(*mailbox_id, *message_id, *position, reason)?;
                }
                _ => {}
            }
            if !is_told {
                self.tx
                    .prepare_cached(
                        "INSERT INTO dropped_actions
                           (action, labels, subject, reason, problem, draft, mailbox_id)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    )?
                    .execute(params![
                        action,
                        serde_json::to_string(&labels)?,
                        subject,
                        reason.name(),
                        problem,
                        draft,
                        mailbox_id
                    ])?;
            }
            if let Change::CreateLabel { label_id, .. } = &change {
                self.drop_actions(
                    reason,
                    "mailbox_id = ?1 AND position > ?2 AND instr(action, ?3) > 0
                     AND result_version IS NULL
                     AND NOT (action ->> 'type' = 'rename_label' AND action ->> 'label_id' <> ?3)",
                    params![mailbox_id, position, label_id.to_string()],
                )?;
            }
            self.tx
                .prepare_cached("DELETE FROM outbox WHERE position = ?1")?
                .execute([position])?;
        }
        Ok(!dropped.is_empty())
    }

    /// Forgets the dropped Actions up to `position`: the person has been told.
    pub fn forget_dropped(&self, position: i64) -> Result<()> {
        self.tx
            .prepare_cached("DELETE FROM dropped_actions WHERE position <= ?1")?
            .execute([position])?;
        Ok(())
    }
}

impl Store {
    /// Where the outbox stands: every Action, every answer to a save and every text of another
    /// Device's so far is before this, and all to come are after it. What a person chooses now is
    /// `as_of` it.
    pub fn outbox_position(&self) -> Result<Position> {
        self.readers.read(outbox_position)
    }

    /// What these Messages are by now, which the change `at` this position was for. Not a draft
    /// that was moved or labelled then and has another Device's text by now.
    pub fn messages_now(
        &self,
        mailbox_id: Uuid,
        message_ids: &[Uuid],
        at: Position,
    ) -> Result<Vec<Uuid>> {
        self.readers.read(|conn| {
            let conn = conn.unchecked_transaction()?;
            messages_meant(&conn, mailbox_id, message_ids, at)
        })
    }

    /// When the oldest of the Mailbox's Actions with no result was queued, in
    /// seconds since 1970.
    pub fn oldest_unsent(&self, mailbox_id: Uuid) -> Result<Option<i64>> {
        self.readers.read(|conn| {
            let oldest = conn
                .prepare_cached(
                    "SELECT min(queued_at) FROM outbox
                     WHERE mailbox_id = ?1 AND result_version IS NULL",
                )?
                .query_row([mailbox_id], |row| row.get(0))?;
            Ok(oldest)
        })
    }

    /// When the oldest of the Actions with these IDs was queued, in seconds since 1970.
    pub(crate) fn oldest_queued(&self, ids: &[Uuid]) -> Result<Option<i64>> {
        self.readers.read(|conn| {
            let mut queued = conn.prepare_cached("SELECT queued_at FROM outbox WHERE id = ?1")?;
            let mut oldest: Option<i64> = None;
            for id in ids {
                let at: Option<i64> = queued.query_row([id], |row| row.get(0)).optional()?;
                oldest = oldest.into_iter().chain(at).min();
            }
            Ok(oldest)
        })
    }

    /// The Mailbox and the draft of each save and each `send` that has yet to be answered.
    pub(crate) fn unsent_saves(&self) -> Result<Vec<(Uuid, Uuid)>> {
        self.readers.read(|conn| {
            let saves = conn
                .prepare_cached(
                    "SELECT d.mailbox_id, d.message_id FROM outbox_drafts d
                     JOIN outbox o ON o.position = d.position WHERE o.result_version IS NULL",
                )?
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect::<rusqlite::Result<_>>()?;
            Ok(saves)
        })
    }

    /// The Mailboxes with anything in their outbox.
    pub fn mailboxes_waiting(&self) -> Result<Vec<Uuid>> {
        self.readers.read(|conn| {
            let mailboxes = conn
                .prepare_cached("SELECT DISTINCT mailbox_id FROM outbox")?
                .query_map([], |row| row.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            Ok(mailboxes)
        })
    }

    /// How many changes the server hasn't answered, in every Mailbox: what deleting the store would
    /// lose. They are the outbox's Actions, and each draft with text the server may not have,
    /// unless a save of it still waits, which would count it twice.
    pub fn unsent_actions(&self) -> Result<u32> {
        self.readers.read(|conn| {
            let conn = conn.unchecked_transaction()?;
            let actions: u32 = conn
                .prepare_cached("SELECT count(*) FROM outbox WHERE result_version IS NULL")?
                .query_row([], |row| row.get(0))?;
            Ok(actions + Store::unsaved_drafts(&conn)?)
        })
    }

    /// The Mailbox's next Actions to send, in order: as many as one batch may
    /// hold, but no save of a draft, which goes by itself. One that names a Label waits for the
    /// result of the Action that makes it, which may be that another Label has the name. One that
    /// names a draft waits for the result of the save before it, which may be that the server kept
    /// that as another draft.
    pub fn next_batch(&self, mailbox_id: Uuid) -> Result<Vec<Action>> {
        self.readers.read(|conn| next_batch(conn, mailbox_id))
    }

    /// Whether the save or `send` at `position`, of `raw`, is still what [`Writes::begin_save`]
    /// would take. Not once a small one waits, or something else has taken its place.
    pub(crate) fn is_next_save(
        &self,
        mailbox_id: Uuid,
        waiting: &HashSet<Uuid>,
        position: Position,
        raw: &str,
    ) -> Result<bool> {
        self.readers.read(|conn| {
            let next = next_save(conn, mailbox_id, waiting)?;
            Ok(next.is_some_and(|(next, _)| next == position)
                && conn
                    .prepare_cached("SELECT 1 FROM outbox_drafts WHERE position = ?1 AND raw = ?2")?
                    .exists(params![position, raw])?)
        })
    }

    /// Whether [`Writes::begin_save`] would find anything.
    pub(crate) fn has_save_to_send(
        &self,
        mailbox_id: Uuid,
        waiting: &HashSet<Uuid>,
    ) -> Result<bool> {
        self.readers
            .read(|conn| Ok(next_save(conn, mailbox_id, waiting)?.is_some()))
    }

    /// The Actions given up that the person hasn't been told of, oldest first.
    pub fn dropped_actions(&self) -> Result<Vec<DroppedAction>> {
        self.readers.read(|conn| {
            conn.prepare_cached(
                "SELECT position, action, subject, reason, problem, labels, mailbox_id, draft
                 FROM dropped_actions ORDER BY position",
            )?
            .query_map([], |row| {
                Ok((
                    row.get(0)?,
                    row.get::<_, String>(1)?,
                    row.get(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, Option<Uuid>>(6)?,
                    row.get::<_, Option<Uuid>>(7)?,
                ))
            })?
            .map(|row| {
                let (position, action, subject, reason, problem, labels, mailbox_id, draft) = row?;
                let draft = match mailbox_id.zip(draft) {
                    Some((mailbox_id, draft)) => Written::by_id(conn, mailbox_id, draft)?,
                    None => None,
                };
                Ok(DroppedAction {
                    mailbox_id,
                    draft: draft.as_ref().map(Written::open),
                    position,
                    change: serde_json::from_str::<Action>(&action)?.change,
                    labels: serde_json::from_str(&labels)?,
                    subject,
                    reason: match (reason.as_str(), problem) {
                        ("rejected", Some(problem)) => {
                            DropReason::Rejected(serde_json::from_str(&problem)?)
                        }
                        ("mailbox_gone", _) => DropReason::MailboxGone,
                        ("too_old", _) => DropReason::TooOld,
                        ("sent_elsewhere", _) => DropReason::SentElsewhere,
                        ("deleted_elsewhere", _) => DropReason::DeletedElsewhere,
                        _ => return Err(Error::UnknownDropReason),
                    },
                })
            })
            .collect()
        })
    }
}
