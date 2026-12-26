//! The outbox: Actions queued on this Device, laid over the server's state
//! until it holds them (sync spec, section 9; ADR 0010).
//!
//! The `messages` table is only ever the server's state. What the apps read is
//! that with the outbox replayed over it: [`waiting_on_thread`] finds the
//! changes that lie over a Thread, and [`Shown::replay`] applies one. A write
//! to the outbox works out the rows of the Threads it touches again, so listing
//! a View costs the same however many Actions wait.

use std::collections::HashMap;

use posthouse_protocol::{
    Action, ActionOutcome, ActionResult, Change, Flag, Label, MAX_ACTION_MESSAGES, MAX_ACTIONS,
    Problem,
};
use rusqlite::{Connection, OptionalExtension, params};
use uuid::Uuid;

use super::reads::{LABELS_OF, label_from, labels_of};
use super::{Error, Result, Store, Writes};

/// The most bytes of Actions sent in one batch: the server takes 64 KiB, and
/// this leaves room for what surrounds them. One Action always fits.
const BATCH_BYTES: usize = 60 * 1024;

/// What a Message shows of what Actions change.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Shown {
    pub(super) read: bool,
    pub(super) starred: bool,
    pub(super) answered: bool,
    /// The IDs of its Labels.
    pub(super) labels: Vec<Uuid>,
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
    fn replay(&mut self, change: &Change) {
        match change {
            Change::ChangeLabels { add, remove, .. } => {
                for label in add {
                    if !self.labels.contains(label) {
                        self.labels.push(*label);
                    }
                }
                self.labels.retain(|label| !remove.contains(label));
            }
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
        self.labels.contains(&label)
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

/// The Messages a change is made to.
fn messages_of(change: &Change) -> &[Uuid] {
    match change {
        Change::ChangeLabels { message_ids, .. } | Change::ChangeFlags { message_ids, .. } => {
            message_ids
        }
    }
}

/// Labels, by ID, to add to and remove from some Messages.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LabelChange {
    pub message_ids: Vec<Uuid>,
    pub add: Vec<Uuid>,
    pub remove: Vec<Uuid>,
}

/// What the server will make of the change, or `None` if nothing: it passes over a Label to add
/// that is gone, and over the whole change if every one is (sync spec, section 9).
fn as_the_server_will(
    conn: &Connection,
    mailbox_id: Uuid,
    mut change: Change,
) -> Result<Option<Change>> {
    if let Change::ChangeLabels { add, .. } = &mut change
        && !add.is_empty()
    {
        let mut held =
            conn.prepare_cached("SELECT 1 FROM labels WHERE mailbox_id = ?1 AND id = ?2")?;
        let mut known = Vec::with_capacity(add.len());
        for label in add.iter() {
            if held.exists(params![mailbox_id, label])? {
                known.push(*label);
            }
        }
        if known.is_empty() {
            return Ok(None);
        }
        *add = known;
    }
    Ok(Some(change))
}

/// The changes waiting on any of the Thread's Messages, in order, as the server will make them.
pub(super) fn waiting_on_thread(
    conn: &Connection,
    mailbox_id: Uuid,
    thread_id: Uuid,
) -> Result<Vec<Change>> {
    // A `CROSS JOIN` keeps the order written, or SQLite starts from everything waiting.
    conn.prepare_cached(
        "SELECT action FROM outbox WHERE position IN (
           SELECT o.position FROM messages m
           CROSS JOIN outbox_messages o ON o.mailbox_id = m.mailbox_id AND o.message_id = m.id
           WHERE m.mailbox_id = ?1 AND m.thread_id = ?2)
         ORDER BY position",
    )?
    .query_map(params![mailbox_id, thread_id], |row| {
        row.get::<_, String>(0)
    })?
    .filter_map(|action| {
        let change = || {
            let action: Action = serde_json::from_str(&action?)?;
            as_the_server_will(conn, mailbox_id, action.change)
        };
        change().transpose()
    })
    .collect()
}

/// Lays the changes over the Messages, in order.
pub(super) fn lay_over(changes: &[Change], messages: &mut HashMap<Uuid, &mut Shown>) {
    for change in changes {
        for message_id in messages_of(change) {
            if let Some(shown) = messages.get_mut(message_id) {
                shown.replay(change);
            }
        }
    }
}

/// An Action the outbox gave up, which the person is to be told of.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DroppedAction {
    /// Which one, for [`Writes::forget_dropped`].
    pub position: i64,
    pub change: Change,
    /// The Labels it names that the store held.
    pub labels: Vec<Label>,
    /// The subject of the first Message it names, if the store held it.
    pub subject: Option<String>,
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
}

impl DropReason {
    fn name(&self) -> &'static str {
        match self {
            DropReason::Rejected(_) => "rejected",
            DropReason::MailboxGone => "mailbox_gone",
            DropReason::TooOld => "too_old",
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

impl Writes<'_> {
    /// Sets or clears the Flag on each of these Messages that doesn't show it
    /// so already, by queueing an Action, and returns those. `now` is in
    /// seconds since 1970.
    pub fn set_flag(
        &self,
        mailbox_id: Uuid,
        message_ids: &[Uuid],
        flag: Flag,
        set: bool,
        now: i64,
    ) -> Result<Vec<Uuid>> {
        self.require_mailbox(mailbox_id)?;
        let mut changing = Vec::new();
        for &message_id in message_ids {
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
            self.queue(mailbox_id, change, now)?;
        }
        Ok(changing)
    }

    /// Makes each change, by queueing Actions, to those of its Messages that it alters. Returns
    /// what that did to them, so the opposite puts each one's Labels back as they were: a Label a
    /// Message carried already isn't among those it gained. An undo of several changes that touch
    /// the same Messages must also reverse their order, since each was made over the one before it.
    /// `now` is in seconds since 1970.
    ///
    /// A System label that has been made again since is found by its old ID. A change that adds only
    /// Labels the store doesn't hold does nothing, as on the server.
    pub fn change_labels(
        &self,
        mailbox_id: Uuid,
        changes: &[LabelChange],
        now: i64,
    ) -> Result<Vec<LabelChange>> {
        self.require_mailbox(mailbox_id)?;
        let mut done = Vec::new();
        for change in changes {
            let change = LabelChange {
                message_ids: change.message_ids.clone(),
                add: self.current_labels(mailbox_id, &change.add)?,
                remove: self.current_labels(mailbox_id, &change.remove)?,
            };
            if !change.add.is_empty() && self.held_labels(mailbox_id, change.add.iter())?.is_empty()
            {
                continue;
            }
            let mut altering = Vec::new();
            // One for each set of Labels that came and went.
            let mut altered: Vec<LabelChange> = Vec::new();
            for &message_id in &change.message_ids {
                let Some(Shown { labels, .. }) = self.shown(mailbox_id, message_id)? else {
                    continue;
                };
                let gained =
                    |label: &Uuid| !labels.contains(label) && !change.remove.contains(label);
                let add: Vec<_> = change.add.iter().copied().filter(gained).collect();
                let lost = |label: &Uuid| labels.contains(label);
                let remove: Vec<_> = change.remove.iter().copied().filter(lost).collect();
                if add.is_empty() && remove.is_empty() {
                    continue;
                }
                altering.push(message_id);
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
            for message_ids in altering.chunks(MAX_ACTION_MESSAGES) {
                let change = Change::ChangeLabels {
                    message_ids: message_ids.to_vec(),
                    add: change.add.clone(),
                    remove: change.remove.clone(),
                };
                self.queue(mailbox_id, change, now)?;
            }
            done.append(&mut altered);
        }
        Ok(done)
    }

    /// These Labels, each once, with any that was replaced under the ID it has now.
    fn current_labels(&self, mailbox_id: Uuid, ids: &[Uuid]) -> Result<Vec<Uuid>> {
        let mut replaced = self
            .tx
            .prepare_cached("SELECT new FROM replaced_labels WHERE mailbox_id = ?1 AND old = ?2")?;
        let mut current = Vec::with_capacity(ids.len());
        for id in ids {
            let new = replaced
                .query_row(params![mailbox_id, id], |row| row.get(0))
                .optional()?;
            let id = new.unwrap_or(*id);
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
            .collect::<rusqlite::Result<Vec<(i64, String)>>>()?;
        for (position, action) in waiting {
            let mut action: Action = serde_json::from_str(&action)?;
            let Change::ChangeLabels { add, remove, .. } = &mut action.change else {
                continue;
            };
            let mut renamed = false;
            for label in add.iter_mut().chain(remove).filter(|label| **label == old) {
                *label = new;
                renamed = true;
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

    /// Puts an Action at the end of the outbox, under a new ID.
    fn queue(&self, mailbox_id: Uuid, change: Change, now: i64) -> Result<()> {
        let action = Action {
            id: Uuid::now_v7(),
            change,
        };
        self.tx
            .prepare_cached(
                "INSERT INTO outbox (id, mailbox_id, action, queued_at) VALUES (?1, ?2, ?3, ?4)",
            )?
            .execute(params![
                action.id,
                mailbox_id,
                serde_json::to_string(&action)?,
                now
            ])?;
        let position = self.tx.last_insert_rowid();
        let mut name = self.tx.prepare_cached(
            "INSERT OR IGNORE INTO outbox_messages (mailbox_id, message_id, position)
             VALUES (?1, ?2, ?3)",
        )?;
        for message_id in messages_of(&action.change) {
            name.execute(params![mailbox_id, message_id, position])?;
        }
        self.touch_under("position = ?1", params![position])
    }

    /// What the Message shows, or `None` if the store doesn't hold it.
    fn shown(&self, mailbox_id: Uuid, message_id: Uuid) -> Result<Option<Shown>> {
        let held = self
            .tx
            .prepare_cached(
                "SELECT read, starred, answered FROM messages WHERE mailbox_id = ?1 AND id = ?2",
            )?
            .query_row(params![mailbox_id, message_id], |row| {
                Ok(Shown {
                    read: row.get(0)?,
                    starred: row.get(1)?,
                    answered: row.get(2)?,
                    labels: Vec::new(),
                })
            })
            .optional()?;
        let Some(mut shown) = held else {
            return Ok(None);
        };
        let mut labels = self.tx.prepare_cached(LABELS_OF)?;
        shown.labels = labels_of(&mut labels, mailbox_id, message_id)?;
        let mut waiting = self.tx.prepare_cached(
            "SELECT o.action FROM outbox_messages m JOIN outbox o ON o.position = m.position
             WHERE m.mailbox_id = ?1 AND m.message_id = ?2 ORDER BY m.position",
        )?;
        for action in waiting.query_map(params![mailbox_id, message_id], |row| {
            row.get::<_, String>(0)
        })? {
            let action: Action = serde_json::from_str(&action?)?;
            if let Some(change) = as_the_server_will(self.tx, mailbox_id, action.change)? {
                shown.replay(&change);
            }
        }
        Ok(Some(shown))
    }

    /// Notes the Threads under Actions that name the Label, which has come or gone: what they do
    /// may have changed.
    pub(super) fn touch_under_label(&self, mailbox_id: Uuid, label_id: Uuid) -> Result<()> {
        self.touch_under(
            "mailbox_id = ?1 AND instr(action, ?2) > 0",
            params![mailbox_id, label_id.to_string()],
        )
    }

    /// Notes the Threads that lie under the outbox's Actions `which` picks,
    /// which are about to join or leave it.
    fn touch_under(&self, which: &str, params: impl rusqlite::Params) -> Result<()> {
        let under = self
            .tx
            .prepare_cached(&format!(
                "SELECT DISTINCT m.mailbox_id, m.thread_id
                 FROM outbox_messages o
                 JOIN messages m ON m.mailbox_id = o.mailbox_id AND m.id = o.message_id
                 WHERE o.position IN (SELECT position FROM outbox WHERE {which})"
            ))?
            .query_map(params, |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<Vec<(Uuid, Uuid)>>>()?;
        for (mailbox_id, thread_id) in under {
            self.touch(mailbox_id, thread_id);
        }
        Ok(())
    }

    /// Keeps the results the server gave a batch while it was in `history`. A
    /// rejected Action leaves the outbox for [`Store::dropped_actions`].
    /// Returns whether there was one.
    pub fn record_results(
        &self,
        mailbox_id: Uuid,
        history: Uuid,
        results: &[ActionResult],
    ) -> Result<bool> {
        let mut rejected = false;
        for result in results {
            match original(result) {
                ActionOutcome::Rejected { problem } => {
                    let reason = DropReason::Rejected(problem.clone());
                    self.drop_actions(&reason, "id = ?1", params![result.id])?;
                    rejected = true;
                }
                ActionOutcome::Applied { version } => {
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

    /// Takes each Action out of the outbox whose result's version the store
    /// has reached, in the same history. Its effect is in the server's state
    /// by then, unless something has changed it since.
    pub fn settle_outbox(&self, mailbox_id: Uuid) -> Result<()> {
        let settled = "mailbox_id = ?1 AND EXISTS (
            SELECT 1 FROM mailboxes m
            WHERE m.id = ?1 AND outbox.result_version <= m.synced_version
              AND outbox.result_history = m.synced_history)";
        self.touch_under(settled, [mailbox_id])?;
        self.tx
            .prepare_cached(&format!("DELETE FROM outbox WHERE {settled}"))?
            .execute([mailbox_id])?;
        Ok(())
    }

    /// Forgets every result from another history than the one the server is
    /// in: a restore may have undone those Actions, so they are sent again
    /// (sync spec, section 5). It happens as soon as the store hears of the
    /// restore, so they go before any Action taken since.
    pub(super) fn forget_results_before(&self, history: Uuid) -> Result<()> {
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
    /// were any.
    pub fn drop_old_actions(&self, mailbox_id: Uuid, then: i64) -> Result<bool> {
        self.drop_actions(
            &DropReason::TooOld,
            "mailbox_id = ?1 AND queued_at < ?2 AND result_version IS NULL",
            params![mailbox_id, then],
        )
    }

    /// Gives up what waits for a Mailbox that is going. What has a result was
    /// applied, so it isn't lost.
    pub(super) fn drop_actions_of_gone(&self, mailbox_id: Uuid) -> Result<bool> {
        self.drop_actions(
            &DropReason::MailboxGone,
            "mailbox_id = ?1 AND result_version IS NULL",
            [mailbox_id],
        )
    }

    /// Moves the outbox's Actions `which` picks to `dropped_actions`.
    fn drop_actions(
        &self,
        reason: &DropReason,
        which: &str,
        params: impl rusqlite::Params + Clone,
    ) -> Result<bool> {
        self.touch_under(which, params.clone())?;
        let dropped = self
            .tx
            .prepare_cached(&format!(
                "SELECT position, mailbox_id, action FROM outbox WHERE {which} ORDER BY position"
            ))?
            .query_map(params, |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
            .collect::<rusqlite::Result<Vec<(i64, Uuid, String)>>>()?;
        let problem = match reason {
            DropReason::Rejected(problem) => Some(serde_json::to_string(problem)?),
            _ => None,
        };
        for (position, mailbox_id, action) in &dropped {
            let change = serde_json::from_str::<Action>(action)?.change;
            let labels = match &change {
                Change::ChangeLabels { add, remove, .. } => {
                    self.held_labels(*mailbox_id, add.iter().chain(remove))?
                }
                Change::ChangeFlags { .. } => Vec::new(),
            };
            let subject: Option<String> = self
                .tx
                .prepare_cached("SELECT subject FROM messages WHERE mailbox_id = ?1 AND id = ?2")?
                .query_row(params![mailbox_id, messages_of(&change).first()], |row| {
                    row.get(0)
                })
                .optional()?;
            self.tx
                .prepare_cached(
                    "INSERT INTO dropped_actions (action, labels, subject, reason, problem)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                )?
                .execute(params![
                    action,
                    serde_json::to_string(&labels)?,
                    subject,
                    reason.name(),
                    problem
                ])?;
            self.tx
                .prepare_cached("DELETE FROM outbox WHERE position = ?1")?
                .execute([position])?;
        }
        Ok(!dropped.is_empty())
    }

    /// Those of these Labels the store holds.
    fn held_labels<'i>(
        &self,
        mailbox_id: Uuid,
        ids: impl Iterator<Item = &'i Uuid>,
    ) -> Result<Vec<Label>> {
        let mut held = self.tx.prepare_cached(
            "SELECT id, version, name, role FROM labels WHERE mailbox_id = ?1 AND id = ?2",
        )?;
        ids.filter_map(|id| {
            held.query_row(params![mailbox_id, id], label_from)
                .optional()
                .transpose()
        })
        .map(|label| Ok(label?))
        .collect()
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

    /// How many Actions the server hasn't answered, in every Mailbox: what
    /// deleting the store would lose.
    pub fn unsent_actions(&self) -> Result<u32> {
        self.readers.read(|conn| {
            let count = conn
                .prepare_cached("SELECT count(*) FROM outbox WHERE result_version IS NULL")?
                .query_row([], |row| row.get(0))?;
            Ok(count)
        })
    }

    /// The Mailbox's next Actions to send, in order: as many as one batch may
    /// hold.
    pub fn next_batch(&self, mailbox_id: Uuid) -> Result<Vec<Action>> {
        self.readers.read(|conn| {
            let mut unsent = conn.prepare_cached(
                "SELECT action FROM outbox WHERE mailbox_id = ?1 AND result_version IS NULL
                 ORDER BY position LIMIT ?2",
            )?;
            let mut rows = unsent.query(params![mailbox_id, MAX_ACTIONS as i64])?;
            let (mut batch, mut bytes) = (Vec::new(), 0);
            while let Some(row) = rows.next()? {
                let action: String = row.get(0)?;
                bytes += action.len() + 1;
                if bytes > BATCH_BYTES && !batch.is_empty() {
                    break;
                }
                batch.push(serde_json::from_str(&action)?);
            }
            Ok(batch)
        })
    }

    /// The Actions given up that the person hasn't been told of, oldest first.
    pub fn dropped_actions(&self) -> Result<Vec<DroppedAction>> {
        self.readers.read(|conn| {
            conn.prepare_cached(
                "SELECT position, action, subject, reason, problem, labels FROM dropped_actions
                 ORDER BY position",
            )?
            .query_map([], |row| {
                Ok((
                    row.get(0)?,
                    row.get::<_, String>(1)?,
                    row.get(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, String>(5)?,
                ))
            })?
            .map(|row| {
                let (position, action, subject, reason, problem, labels) = row?;
                Ok(DroppedAction {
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
                        _ => return Err(Error::UnknownDropReason),
                    },
                })
            })
            .collect()
        })
    }
}
