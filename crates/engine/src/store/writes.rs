//! Writing server state into the store, by the higher-version rule (sync
//! spec, section 4), and keeping the threads and views tables in step.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use posthouse_protocol::{
    Deleted, DeletedKind, Flag, Label, LabelRole, MailboxSummary, Message, Person,
};
use rusqlite::{OptionalExtension, Transaction, params};
use uuid::Uuid;

use super::drafts::{shown_new, waiting_in_thread};
use super::outbox::{Position, Shown, waiting_on_thread};
use super::reads::{LABELS_OF, labels_of, system_label};
use super::{Error, LastMe, Result, View, role_name};

/// The writes allowed inside one transaction of [`Store::write`].
///
/// Each write notes the Threads it touched, and each of them is worked out
/// again once, just before the transaction commits. So the `threads` and
/// `view_threads` rows of a touched Thread are stale until the write ends.
///
/// [`Store::write`]: super::Store::write
pub struct Writes<'a> {
    pub(super) tx: &'a Transaction<'a>,
    /// The (Mailbox, Thread) pairs to work out again before committing.
    touched: RefCell<BTreeSet<(Uuid, Uuid)>>,
    /// The Views the write changed.
    views: RefCell<BTreeSet<View>>,
    /// Whether some attached files may be named by nothing from now on.
    pub(super) frees_files: Cell<bool>,
}

impl<'a> Writes<'a> {
    pub(super) fn new(tx: &'a Transaction<'a>) -> Writes<'a> {
        Writes {
            tx,
            touched: RefCell::new(BTreeSet::new()),
            views: RefCell::new(BTreeSet::new()),
            frees_files: Cell::new(false),
        }
    }

    /// The Views the write changed, once its touched Threads are worked out.
    pub(super) fn take_views(&self) -> Vec<View> {
        self.views.take().into_iter().collect()
    }

    pub(super) fn note_view(&self, mailbox_id: Uuid, label_id: Uuid) {
        self.views.borrow_mut().insert(View {
            mailbox_id,
            label_id,
        });
    }

    /// Notes every View the Thread is in now.
    fn note_thread_views(&self, mailbox_id: Uuid, thread_id: Uuid) -> Result<()> {
        let labels = self
            .tx
            .prepare_cached(
                "SELECT label_id FROM view_threads WHERE mailbox_id = ?1 AND thread_id = ?2",
            )?
            .query_map(params![mailbox_id, thread_id], |row| row.get(0))?
            .collect::<rusqlite::Result<Vec<Uuid>>>()?;
        for label_id in labels {
            self.note_view(mailbox_id, label_id);
        }
        Ok(())
    }

    /// Works out again each Thread with a Message in Trash, whose rows are from an engine that
    /// counted it towards every View.
    pub(super) fn work_out_trash(&self) -> Result<()> {
        let trash = self
            .tx
            .prepare_cached("SELECT mailbox_id, id FROM labels WHERE role = ?1")?
            .query_map([role_name(LabelRole::Trash)], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })?
            .collect::<rusqlite::Result<Vec<(Uuid, Uuid)>>>()?;
        for (mailbox_id, label_id) in trash {
            self.touch_carrying(mailbox_id, label_id)?;
            self.touch_under_label(mailbox_id, label_id)?;
        }
        self.refresh_touched_threads()
    }

    /// Works out again the Threads whose rows SQL couldn't say have an attachment: those partly in
    /// Trash, and those an Action or a draft's save waits on.
    pub(super) fn work_out_attachments(&self) -> Result<()> {
        let threads = self
            .tx
            .prepare_cached(
                "SELECT mailbox_id, id FROM threads WHERE has_attachments GROUP BY 1, 2
                   HAVING count(*) > 1
                 UNION
                 SELECT m.mailbox_id, m.thread_id FROM outbox_messages o
                   JOIN messages m ON m.mailbox_id = o.mailbox_id AND m.id = o.message_id",
            )?
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<Vec<(Uuid, Uuid)>>>()?;
        for (mailbox_id, thread_id) in threads {
            self.touch(mailbox_id, thread_id);
        }
        let saving = self
            .tx
            .prepare_cached("SELECT DISTINCT mailbox_id FROM outbox_drafts")?
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<Vec<Uuid>>>()?;
        for mailbox_id in saving {
            self.touch_waiting_drafts(mailbox_id)?;
        }
        self.refresh_touched_threads()
    }

    /// Works out each touched Thread again, once.
    pub(super) fn refresh_touched_threads(&self) -> Result<()> {
        let touched = self.touched.take();
        for (mailbox_id, thread_id) in touched {
            self.refresh_thread(mailbox_id, thread_id)?;
        }
        Ok(())
    }

    pub(super) fn touch(&self, mailbox_id: Uuid, thread_id: Uuid) {
        self.touched.borrow_mut().insert((mailbox_id, thread_id));
    }

    /// Records what `/v1/me` said of the Device. A store that becomes another
    /// User's, as one with no Mailboxes may, tells them nothing of the last
    /// one's Actions. Nor is any draft kept, so `texts_left` is to be asked first.
    pub fn set_last_me(&self, last: LastMe) -> Result<()> {
        self.tx
            .prepare_cached(
                "DELETE FROM dropped_actions
                 WHERE EXISTS (SELECT 1 FROM last_me WHERE user_id <> ?1)",
            )?
            .execute([last.user_id])?;
        self.forget_drafts_of_others(last.user_id)?;
        self.tx
            .prepare_cached(
                "INSERT INTO last_me (one, user_id, history) VALUES (1, ?1, ?2)
                 ON CONFLICT (one) DO UPDATE SET
                   user_id = excluded.user_id, history = excluded.history",
            )?
            .execute(params![last.user_id, last.history])?;
        self.forget_results_before(last.history)
    }

    /// Records the History the server is in, when a first sync is what heard
    /// of it.
    pub fn set_last_history(&self, history: Uuid) -> Result<()> {
        self.tx
            .prepare_cached("UPDATE last_me SET history = ?1")?
            .execute([history])?;
        self.forget_results_before(history)
    }

    /// Adds a Mailbox, or updates one already stored. Its synced version is
    /// kept.
    pub fn put_mailbox(&self, mailbox: &MailboxSummary) -> Result<()> {
        self.tx
            .prepare_cached(
                "INSERT INTO mailboxes (id, workspace_id, primary_address, version, addresses, name)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT (id) DO UPDATE SET
                   workspace_id = excluded.workspace_id,
                   primary_address = excluded.primary_address,
                   version = excluded.version,
                   addresses = excluded.addresses,
                   name = excluded.name",
            )?
            .execute(params![
                mailbox.id,
                mailbox.workspace_id,
                mailbox.primary_address,
                mailbox.version,
                serde_json::to_string(&mailbox.addresses)?,
                mailbox.name
            ])?;
        Ok(())
    }

    /// Removes a Mailbox and everything in it. Returns whether that dropped
    /// any Action the server hadn't answered.
    pub fn remove_mailbox(&self, mailbox_id: Uuid) -> Result<bool> {
        let dropped = self.drop_actions_of_gone(mailbox_id)?;
        self.note_histories(mailbox_id)?;
        self.tx
            .prepare_cached("DELETE FROM mailboxes WHERE id = ?1")?
            .execute([mailbox_id])?;
        self.touched
            .borrow_mut()
            .retain(|(mailbox, _)| *mailbox != mailbox_id);
        self.views
            .borrow_mut()
            .retain(|view| view.mailbox_id != mailbox_id);
        Ok(dropped)
    }

    /// Records the version the store has synced the Mailbox to.
    pub fn set_synced_version(&self, mailbox_id: Uuid, version: i64) -> Result<()> {
        let changed = self
            .tx
            .prepare_cached("UPDATE mailboxes SET synced_version = ?2 WHERE id = ?1")?
            .execute(params![mailbox_id, version])?;
        if changed == 0 {
            return Err(Error::UnknownMailbox(mailbox_id));
        }
        Ok(())
    }

    /// Records the history the Mailbox's synced version belongs to.
    pub fn set_synced_history(&self, mailbox_id: Uuid, history: Uuid) -> Result<()> {
        let changed = self
            .tx
            .prepare_cached("UPDATE mailboxes SET synced_history = ?2 WHERE id = ?1")?
            .execute(params![mailbox_id, history])?;
        if changed == 0 {
            return Err(Error::UnknownMailbox(mailbox_id));
        }
        Ok(())
    }

    /// Keeps the Label unless the store holds it at the same or a higher
    /// version.
    pub fn apply_label(&self, mailbox_id: Uuid, label: &Label) -> Result<()> {
        self.put_label(mailbox_id, label, false)
    }

    /// Keeps the Label whatever version the store holds, as a first sync
    /// does: after a server restore the server's copy wins even at a lower
    /// version (sync spec, section 5).
    pub fn replace_label(&self, mailbox_id: Uuid, label: &Label) -> Result<()> {
        self.put_label(mailbox_id, label, true)
    }

    fn put_label(&self, mailbox_id: Uuid, label: &Label, replace: bool) -> Result<()> {
        self.require_mailbox(mailbox_id)?;
        let changed = self
            .tx
            .prepare_cached(
                "INSERT INTO labels (mailbox_id, id, version, name, role, came_after)
                 VALUES (?1, ?2, ?3, ?4, ?5, coalesce(
                   (SELECT min(position) FROM outbox_labels WHERE mailbox_id = ?1 AND label_id = ?2),
                   (SELECT seq FROM sqlite_sequence WHERE name = 'outbox'), 0))
                 ON CONFLICT (mailbox_id, id) DO UPDATE SET
                   version = excluded.version,
                   name = excluded.name,
                   role = excluded.role
                 WHERE ?6 OR excluded.version > labels.version",
            )?
            .execute(params![
                mailbox_id,
                label.id,
                label.version,
                label.name,
                label.role.map(role_name),
                replace
            ])?;
        if changed == 0 {
            return Ok(());
        }
        self.note_view(mailbox_id, label.id);
        self.touch_under_label(mailbox_id, label.id)?;
        if label.role == Some(LabelRole::Trash) {
            // It may not have been the Trash until now.
            self.touch_carrying(mailbox_id, label.id)?;
        }
        if label.role == Some(LabelRole::Drafts) {
            self.touch_waiting_drafts(mailbox_id)?;
        }
        self.tx
            .prepare_cached("DELETE FROM replaced_labels WHERE mailbox_id = ?1 AND old = ?2")?
            .execute(params![mailbox_id, label.id])?;
        match label.role {
            Some(role) => self.replace_system_label(mailbox_id, role, label.id),
            None => Ok(()),
        }
    }

    /// Puts the System label `new` in the place of any other the store holds with its role: on the
    /// Messages carrying it, in the outbox, and in any change that names the old one later. A
    /// restored server may have made it again under another ID (sync spec, section 5).
    fn replace_system_label(&self, mailbox_id: Uuid, role: LabelRole, new: Uuid) -> Result<()> {
        let old: Option<Uuid> = self
            .tx
            .prepare_cached(
                "DELETE FROM labels WHERE mailbox_id = ?1 AND role = ?2 AND id <> ?3 RETURNING id",
            )?
            .query_row(params![mailbox_id, role_name(role), new], |row| row.get(0))
            .optional()?;
        let Some(old) = old else {
            return Ok(());
        };
        self.note_view(mailbox_id, old);
        self.replace_label_id(mailbox_id, old, new)?;
        self.touch_carrying(mailbox_id, old)?;
        self.tx
            .prepare_cached(
                "UPDATE OR REPLACE message_labels SET label_id = ?3
                 WHERE mailbox_id = ?1 AND label_id = ?2",
            )?
            .execute(params![mailbox_id, old, new])?;
        Ok(())
    }

    /// Notes the Threads with a Message the server has put this Label on.
    pub(super) fn touch_carrying(&self, mailbox_id: Uuid, label_id: Uuid) -> Result<()> {
        let threads = self
            .tx
            .prepare_cached(
                "SELECT DISTINCT m.thread_id
                 FROM message_labels l
                 JOIN messages m ON m.mailbox_id = l.mailbox_id AND m.id = l.message_id
                 WHERE l.mailbox_id = ?1 AND l.label_id = ?2",
            )?
            .query_map(params![mailbox_id, label_id], |row| row.get(0))?
            .collect::<rusqlite::Result<Vec<Uuid>>>()?;
        for thread in threads {
            self.touch(mailbox_id, thread);
        }
        Ok(())
    }

    /// Keeps the Message unless the store holds it at the same or a higher
    /// version, then notes its Thread, and the Thread it left if its
    /// `thread_id` changed.
    pub fn apply_message(&self, mailbox_id: Uuid, message: &Message) -> Result<()> {
        self.put_message(mailbox_id, message, false)
    }

    /// Keeps the Message whatever version the store holds, as a first sync
    /// does: after a server restore the server's copy wins even at a lower
    /// or equal version (sync spec, section 5).
    pub fn replace_message(&self, mailbox_id: Uuid, message: &Message) -> Result<()> {
        self.put_message(mailbox_id, message, true)
    }

    /// Keeps a page of Messages from the server in this History, at `now`, and whatever text a
    /// draft here has that they show the server to have lost. With `replace`, whatever version the
    /// store holds, as [`Writes::replace_message`] does.
    pub(crate) fn take_page(
        &self,
        mailbox_id: Uuid,
        history: Uuid,
        messages: &[Message],
        replace: bool,
        now: i64,
    ) -> Result<()> {
        let mut note = self
            .tx
            .prepare_cached("UPDATE messages SET history = ?3 WHERE mailbox_id = ?1 AND id = ?2")?;
        for message in messages {
            let raw = Some(message.raw.as_str());
            self.keep_lost_draft(mailbox_id, message.id, history, raw, now)?;
            self.put_message(mailbox_id, message, replace)?;
            note.execute(params![mailbox_id, message.id, history])?;
        }
        Ok(())
    }

    fn put_message(&self, mailbox_id: Uuid, message: &Message, replace: bool) -> Result<()> {
        self.require_mailbox(mailbox_id)?;
        let held: Option<(i64, Uuid, bool, Position)> = self
            .tx
            .prepare_cached(
                "SELECT version, thread_id, raw = ?3, raw_since FROM messages
                 WHERE mailbox_id = ?1 AND id = ?2",
            )?
            .query_row(params![mailbox_id, message.id, message.raw], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })
            .optional()?;
        if !replace
            && let Some((version, ..)) = held
            && version >= message.version
        {
            return Ok(());
        }
        let raw_since = match held {
            // What showed until now was the save, which waits for this copy to leave the outbox.
            None if self.has_saved(mailbox_id, message.id)?
                && !self.is_own_text(mailbox_id, message)? =>
            {
                self.take_position()?
            }
            None => Position::START,
            Some((_, _, true, since)) => since,
            Some((.., since)) if self.is_own_text(mailbox_id, message)? => since,
            Some(_) => self.take_position()?,
        };

        self.tx
            .prepare_cached(
                r#"INSERT OR REPLACE INTO messages (
                     mailbox_id, id, thread_id, version, raw, size, received_at, date,
                     "from", "to", cc, reply_to, subject, message_id, snippet,
                     attachments, read, starred, answered, raw_since, was_sent)
                   VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13,
                     ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21)"#,
            )?
            .execute(params![
                mailbox_id,
                message.id,
                message.thread_id,
                message.version,
                message.raw,
                message.size,
                message.received_at,
                message.date,
                serde_json::to_string(&message.from)?,
                serde_json::to_string(&message.to)?,
                serde_json::to_string(&message.cc)?,
                serde_json::to_string(&message.reply_to)?,
                message.subject,
                message.message_id,
                message.snippet,
                serde_json::to_string(&message.attachments)?,
                message.flags.contains(&Flag::Read),
                message.flags.contains(&Flag::Starred),
                message.flags.contains(&Flag::Answered),
                raw_since,
                message.was_sent,
            ])?;
        if let Some(was_sent) = message.was_sent {
            self.take_mark(mailbox_id, message.id, was_sent)?;
        }

        // Its Labels replace the ones held.
        self.tx
            .prepare_cached("DELETE FROM message_labels WHERE mailbox_id = ?1 AND message_id = ?2")?
            .execute(params![mailbox_id, message.id])?;
        let mut add_label = self.tx.prepare_cached(
            "INSERT OR IGNORE INTO message_labels (mailbox_id, message_id, label_id, position)
             VALUES (?1, ?2, ?3, ?4)",
        )?;
        for (position, label_id) in (0_i64..).zip(&message.labels) {
            add_label.execute(params![mailbox_id, message.id, label_id, position])?;
        }

        self.touch(mailbox_id, message.thread_id);
        match held {
            Some((_, old_thread, ..)) => {
                self.touch(mailbox_id, old_thread);
                Ok(())
            }
            None => {
                self.touch_if_waiting(mailbox_id, message.id)?;
                self.touch_joined_to(mailbox_id, message.id)
            }
        }
    }

    /// Removes the Message or Label if the marker's version is higher than
    /// the one held. A removed Label comes off every Message carrying it.
    pub fn apply_deleted(&self, mailbox_id: Uuid, deleted: &Deleted) -> Result<()> {
        self.require_mailbox(mailbox_id)?;
        match deleted.kind {
            DeletedKind::Label => {
                let removed = self
                    .tx
                    .prepare_cached(
                        "DELETE FROM labels WHERE mailbox_id = ?1 AND id = ?2 AND version < ?3",
                    )?
                    .execute(params![mailbox_id, deleted.id, deleted.version])?;
                if removed == 0 {
                    return Ok(());
                }
                self.note_view(mailbox_id, deleted.id);
                // The server takes it off its Messages too (sync spec,
                // section 6). They arrive with new versions, perhaps on a
                // later page, so the View empties now rather than then.
                self.touch_carrying(mailbox_id, deleted.id)?;
                self.touch_under_label(mailbox_id, deleted.id)?;
                // Nor is any left in no View until then: the server puts it in the Inbox.
                self.tx
                    .prepare_cached(
                        "INSERT INTO message_labels (mailbox_id, message_id, label_id, position)
                         SELECT c.mailbox_id, c.message_id, inbox.id, 0
                         FROM message_labels c
                         JOIN labels inbox ON inbox.mailbox_id = c.mailbox_id AND inbox.role = ?3
                         WHERE c.mailbox_id = ?1 AND c.label_id = ?2
                           AND NOT EXISTS (
                             SELECT 1 FROM message_labels o
                             WHERE o.mailbox_id = c.mailbox_id AND o.message_id = c.message_id
                               AND o.label_id <> ?2)",
                    )?
                    .execute(params![mailbox_id, deleted.id, role_name(LabelRole::Inbox)])?;
                self.tx
                    .prepare_cached(
                        "DELETE FROM message_labels WHERE mailbox_id = ?1 AND label_id = ?2",
                    )?
                    .execute(params![mailbox_id, deleted.id])?;
            }
            DeletedKind::Message => {
                let thread: Option<Uuid> = self
                    .tx
                    .prepare_cached(
                        "DELETE FROM messages WHERE mailbox_id = ?1 AND id = ?2 AND version < ?3
                         RETURNING thread_id",
                    )?
                    .query_row(params![mailbox_id, deleted.id, deleted.version], |row| {
                        row.get(0)
                    })
                    .optional()?;
                if let Some(thread) = thread {
                    self.touch(mailbox_id, thread);
                    self.touch_if_waiting(mailbox_id, deleted.id)?;
                    self.touch_joined_to(mailbox_id, deleted.id)?;
                }
            }
        }
        Ok(())
    }

    /// Removes every Message and Label of the Mailbox not named in `labels`
    /// or `messages`, as a first sync or Resync ends (sync spec, section 5).
    /// A removed Label comes off every Message carrying it.
    pub fn remove_absent(
        &self,
        mailbox_id: Uuid,
        labels: &[Uuid],
        messages: &[Uuid],
    ) -> Result<()> {
        self.require_mailbox(mailbox_id)?;
        let kinds = [
            (DeletedKind::Message, "messages", messages),
            (DeletedKind::Label, "labels", labels),
        ];
        for (kind, table, named) in kinds {
            let keep: HashSet<&Uuid> = named.iter().collect();
            let held = self
                .tx
                .prepare_cached(&format!(
                    "SELECT id, version FROM {table} WHERE mailbox_id = ?1"
                ))?
                .query_map([mailbox_id], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect::<rusqlite::Result<Vec<(Uuid, i64)>>>()?;
            for (id, version) in held {
                if !keep.contains(&id) {
                    let marker = Deleted {
                        kind,
                        id,
                        version: version + 1,
                    };
                    self.apply_deleted(mailbox_id, &marker)?;
                }
            }
        }
        Ok(())
    }

    pub(super) fn require_mailbox(&self, mailbox_id: Uuid) -> Result<()> {
        let known = self
            .tx
            .prepare_cached("SELECT 1 FROM mailboxes WHERE id = ?1")?
            .exists([mailbox_id])?;
        if known {
            Ok(())
        } else {
            Err(Error::UnknownMailbox(mailbox_id))
        }
    }

    /// Works out a Thread's rows and its place in each View again from its Messages, with the
    /// outbox laid over them, and removes them if it has none left. Its Messages in Trash have a
    /// row of their own, which only the Trash View lists.
    fn refresh_thread(&self, mailbox_id: Uuid, thread_id: Uuid) -> Result<()> {
        let mut parts = self
            .tx
            .prepare_cached(
                r#"SELECT received_at, subject, snippet, "from", "to", cc, read,
                     starred, answered, id, version, raw, attachments <> '[]'
                   FROM messages WHERE mailbox_id = ?1 AND thread_id = ?2
                   ORDER BY received_at, id"#,
            )?
            .query_map(params![mailbox_id, thread_id], |row| {
                Ok(Part {
                    received_at: row.get(0)?,
                    subject: row.get(1)?,
                    snippet: row.get(2)?,
                    people: [row.get(3)?, row.get(4)?, row.get(5)?],
                    shown: Shown {
                        version: row.get(10)?,
                        raw: row.get(11)?,
                        read: row.get(6)?,
                        starred: row.get(7)?,
                        answered: row.get(8)?,
                        labels: Vec::new(),
                        is_deleted: false,
                    },
                    id: row.get(9)?,
                    has_attachments: row.get(12)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut labels = self.tx.prepare_cached(LABELS_OF)?;
        for part in &mut parts {
            part.shown.labels = labels_of(&mut labels, mailbox_id, part.id)?;
        }
        for message in waiting_in_thread(self.tx, mailbox_id, thread_id)? {
            let held = parts.iter_mut().find(|part| part.id == message.id);
            let shown = match &held {
                Some(part) => part.shown.clone(),
                None => shown_new(self.tx, mailbox_id)?,
            };
            let part = Part {
                people: [
                    serde_json::to_string(&message.from)?,
                    serde_json::to_string(&message.to)?,
                    serde_json::to_string(&message.cc)?,
                ],
                id: message.id,
                received_at: message.received_at,
                subject: message.subject,
                snippet: message.snippet,
                has_attachments: !message.attachments.is_empty(),
                shown,
            };
            match held {
                Some(held) => *held = part,
                None => parts.push(part),
            }
        }
        parts.sort_by(|a, b| (&a.received_at, a.id).cmp(&(&b.received_at, b.id)));
        let waiting = waiting_on_thread(self.tx, mailbox_id, thread_id)?;
        if !waiting.is_empty() {
            let mut shown: HashMap<_, _> = parts.iter_mut().map(|p| (p.id, &mut p.shown)).collect();
            waiting.lay_over(&mut shown);
            parts.retain(|part| !part.shown.is_deleted);
        }

        self.note_thread_views(mailbox_id, thread_id)?;
        self.tx
            // Named, or SQLite looks through every Thread in the Mailbox.
            .prepare_cached(
                "DELETE FROM view_threads INDEXED BY view_threads_by_thread
                 WHERE mailbox_id = ?1 AND thread_id = ?2",
            )?
            .execute(params![mailbox_id, thread_id])?;
        self.tx
            .prepare_cached("DELETE FROM threads WHERE mailbox_id = ?1 AND id = ?2")?
            .execute(params![mailbox_id, thread_id])?;
        let trash = system_label(self.tx, mailbox_id, LabelRole::Trash)?;
        let (mut trashed, rest): (Vec<_>, Vec<_>) = parts
            .into_iter()
            .partition(|part| trash.is_some_and(|trash| part.shown.labels.contains(&trash)));
        for part in &mut trashed {
            part.shown.labels.retain(|label| Some(*label) == trash);
        }
        self.list_thread(mailbox_id, thread_id, false, &rest)?;
        self.list_thread(mailbox_id, thread_id, true, &trashed)?;
        self.note_thread_views(mailbox_id, thread_id)
    }

    /// Writes the row that describes these of the Thread's Messages, oldest first, and lists it in
    /// the View of each Label they carry. None have no row.
    fn list_thread(
        &self,
        mailbox_id: Uuid,
        thread_id: Uuid,
        in_trash: bool,
        parts: &[Part],
    ) -> Result<()> {
        let Some(newest) = parts.last() else {
            return Ok(());
        };
        let mut people: Vec<Person> = Vec::new();
        for part in parts {
            for list in &part.people {
                for person in serde_json::from_str::<Vec<Person>>(list)? {
                    match people
                        .iter_mut()
                        .find(|p| p.address.eq_ignore_ascii_case(&person.address))
                    {
                        Some(seen) => {
                            if seen.name.is_none() {
                                seen.name = person.name;
                            }
                        }
                        None => people.push(person),
                    }
                }
            }
        }

        self.tx
            .prepare_cached(
                "INSERT INTO threads (
                   mailbox_id, id, in_trash, received_at, subject, snippet, people, message_count,
                   unread, starred, has_attachments)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            )?
            .execute(params![
                mailbox_id,
                thread_id,
                in_trash,
                newest.received_at,
                newest.subject,
                newest.snippet,
                serde_json::to_string(&people)?,
                i64::try_from(parts.len()).unwrap_or(i64::MAX),
                parts.iter().any(|part| !part.shown.read),
                parts.iter().any(|part| part.shown.starred),
                parts.iter().any(|part| part.has_attachments),
            ])?;
        // Oldest first, so the newest Message carrying each Label is the one kept.
        let newest_with: BTreeMap<&Uuid, &str> = parts
            .iter()
            .flat_map(|part| part.shown.labels.iter().map(|l| (l, &*part.received_at)))
            .collect();
        let mut list = self.tx.prepare_cached(
            "INSERT INTO view_threads (mailbox_id, label_id, thread_id, sorted_at, in_trash)
             VALUES (?1, ?2, ?3, ?4, ?5)",
        )?;
        for (label_id, sorted_at) in newest_with {
            list.execute(params![
                mailbox_id, label_id, thread_id, sorted_at, in_trash
            ])?;
        }
        Ok(())
    }
}

/// What a Thread's row takes from one of its Messages.
struct Part {
    id: Uuid,
    received_at: String,
    subject: String,
    snippet: String,
    people: [String; 3],
    has_attachments: bool,
    shown: Shown,
}
