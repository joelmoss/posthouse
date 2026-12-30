//! What the apps read, on the reader pool.

use std::collections::HashMap;

use posthouse_protocol::{Label, LabelRole, MailboxRoles, MailboxSummary, Message};
use rusqlite::{Connection, OptionalExtension, Statement, params};
use uuid::Uuid;

use super::drafts::{shown_new, waiting_for, waiting_in_thread};
use super::outbox::{Shown, is_deleted, waiting_on_thread};
use super::sending::sending_in;
use super::{LastMe, Result, Row, Store, View, Writes, role_from_name, role_name};

/// A row of `id, version, name, role` from `labels`.
pub(super) fn label_from(row: &rusqlite::Row<'_>) -> rusqlite::Result<Label> {
    let role: Option<String> = row.get(3)?;
    Ok(Label {
        id: row.get(0)?,
        version: row.get(1)?,
        name: row.get(2)?,
        role: role.as_deref().and_then(role_from_name),
    })
}

/// What [`labels_of`] runs, prepared once however many Messages it is for.
pub(super) const LABELS_OF: &str =
    "SELECT label_id FROM message_labels WHERE mailbox_id = ?1 AND message_id = ?2
     ORDER BY position";

/// The IDs of the Labels the server has on the Message, in the order it sent them.
pub(super) fn labels_of(
    labels: &mut Statement<'_>,
    mailbox_id: Uuid,
    message_id: Uuid,
) -> rusqlite::Result<Vec<Uuid>> {
    labels
        .query_map(params![mailbox_id, message_id], |row| row.get(0))?
        .collect()
}

/// The Mailbox's System label with this role, once the store holds it.
pub(super) fn system_label(
    conn: &Connection,
    mailbox_id: Uuid,
    role: LabelRole,
) -> Result<Option<Uuid>> {
    let label = conn
        .prepare_cached("SELECT id FROM labels WHERE mailbox_id = ?1 AND role = ?2")?
        .query_row(params![mailbox_id, role_name(role)], |row| row.get(0))
        .optional()?;
    Ok(label)
}

/// As [`Store::synced_history`].
pub(super) fn synced_history(conn: &Connection, mailbox_id: Uuid) -> Result<Option<Uuid>> {
    let history = conn
        .prepare_cached("SELECT synced_history FROM mailboxes WHERE id = ?1")?
        .query_row([mailbox_id], |row| row.get(0))
        .optional()?;
    Ok(history.flatten())
}

/// The Labels that say what may be deleted for good, for those the store holds.
pub(super) fn mailbox_roles(conn: &Connection, mailbox_id: Uuid) -> Result<MailboxRoles> {
    Ok(MailboxRoles {
        drafts: system_label(conn, mailbox_id, LabelRole::Drafts)?,
        sent: system_label(conn, mailbox_id, LabelRole::Sent)?,
        trash: system_label(conn, mailbox_id, LabelRole::Trash)?,
    })
}

fn last_me(conn: &Connection) -> Result<Option<LastMe>> {
    let last = conn
        .prepare_cached("SELECT user_id, history FROM last_me")?
        .query_row([], |row| {
            Ok(LastMe {
                user_id: row.get(0)?,
                history: row.get(1)?,
            })
        })
        .optional()?;
    Ok(last)
}

fn mailboxes(conn: &Connection) -> Result<Vec<MailboxSummary>> {
    let mailboxes = conn
        .prepare_cached(
            "SELECT id, workspace_id, primary_address, version, name, addresses
             FROM mailboxes ORDER BY id",
        )?
        .query_map([], |row| {
            let summary = MailboxSummary {
                id: row.get(0)?,
                workspace_id: row.get(1)?,
                primary_address: row.get(2)?,
                name: row.get(4)?,
                addresses: Vec::new(),
                version: row.get(3)?,
            };
            Ok((summary, row.get(5)?))
        })?
        .collect::<rusqlite::Result<Vec<(MailboxSummary, String)>>>()?;
    let mailboxes = mailboxes.into_iter().map(|(summary, addresses)| {
        Ok(MailboxSummary {
            addresses: serde_json::from_str(&addresses)?,
            ..summary
        })
    });
    mailboxes.collect()
}

/// What opening a store reads, before the readers can see it migrated.
impl Writes<'_> {
    /// As [`Store::last_me`].
    pub(crate) fn last_me(&self) -> Result<Option<LastMe>> {
        last_me(self.tx)
    }

    /// As [`Store::mailboxes`].
    pub(crate) fn mailboxes(&self) -> Result<Vec<MailboxSummary>> {
        mailboxes(self.tx)
    }
}

impl Store {
    /// What the last `/v1/me` said, or `None` before the first one, or in a
    /// store from an older engine until its next one.
    pub fn last_me(&self) -> Result<Option<LastMe>> {
        self.readers.read(last_me)
    }

    /// Every Mailbox in the store.
    pub fn mailboxes(&self) -> Result<Vec<MailboxSummary>> {
        self.readers.read(mailboxes)
    }

    /// The version the store has synced the Mailbox to, or `None` before
    /// its first sync has finished or if it isn't stored.
    pub fn synced_version(&self, mailbox_id: Uuid) -> Result<Option<i64>> {
        self.readers.read(|conn| {
            let version = conn
                .prepare_cached("SELECT synced_version FROM mailboxes WHERE id = ?1")?
                .query_row([mailbox_id], |row| row.get(0))
                .optional()?;
            Ok(version.flatten())
        })
    }

    /// The history the synced version belongs to, or `None` before the
    /// Mailbox's first sync has finished, if that was before the server named
    /// its histories, or if it isn't stored.
    pub fn synced_history(&self, mailbox_id: Uuid) -> Result<Option<Uuid>> {
        self.readers.read(|conn| synced_history(conn, mailbox_id))
    }

    /// The IDs of the Labels whose Views list the Thread, with the outbox laid over it: those of
    /// its Messages, but only Trash for one in Trash.
    pub fn thread_labels(&self, mailbox_id: Uuid, thread_id: Uuid) -> Result<Vec<Uuid>> {
        self.readers.read(|conn| {
            let labels = conn
                .prepare_cached(
                    "SELECT label_id FROM view_threads INDEXED BY view_threads_by_thread
                     WHERE mailbox_id = ?1 AND thread_id = ?2",
                )?
                .query_map(params![mailbox_id, thread_id], |row| row.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            Ok(labels)
        })
    }

    /// The newest of the Thread's Messages that put it in the View, or `None` when the View doesn't
    /// hold it.
    pub fn listed_message(&self, view: View, thread_id: Uuid) -> Result<Option<Uuid>> {
        self.readers.read(|conn| {
            // One snapshot, so an Action never leaves the outbox between the reads.
            let conn = conn.unchecked_transaction()?;
            let View {
                mailbox_id,
                label_id,
            } = view;
            if !waiting_in_thread(&conn, mailbox_id, thread_id)?.is_empty() {
                // A draft being saved isn't where the table below has it.
                let trash = system_label(&conn, mailbox_id, LabelRole::Trash)?;
                let messages = thread(&conn, mailbox_id, thread_id)?;
                let listed = messages.iter().rev().find(|message| {
                    message.labels.contains(&label_id)
                        && (trash == Some(label_id)
                            || !trash.is_some_and(|trash| message.labels.contains(&trash)))
                });
                return Ok(listed.map(|message| message.id));
            }
            // Several can have come in the same second, and only some carry the Label.
            let newest = conn
                .prepare_cached(
                    "SELECT m.id, m.version, m.raw FROM view_threads v
                     JOIN messages m ON m.mailbox_id = v.mailbox_id AND m.thread_id = v.thread_id
                       AND m.received_at = v.sorted_at
                     WHERE v.mailbox_id = ?1 AND v.label_id = ?2 AND v.thread_id = ?3
                     ORDER BY m.id DESC",
                )?
                .query_map(params![mailbox_id, label_id, thread_id], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                })?
                .collect::<rusqlite::Result<Vec<(Uuid, i64, String)>>>()?;
            if newest.len() < 2 {
                return Ok(newest.first().map(|(id, ..)| *id));
            }
            let mut labels = conn.prepare_cached(LABELS_OF)?;
            let mut shown = Vec::with_capacity(newest.len());
            for (id, version, raw) in &newest {
                shown.push(Shown {
                    version: *version,
                    raw: raw.clone(),
                    read: false,
                    starred: false,
                    answered: false,
                    labels: labels_of(&mut labels, mailbox_id, *id)?,
                    is_deleted: false,
                });
            }
            let waiting = waiting_on_thread(&conn, mailbox_id, thread_id)?;
            waiting.lay_over(&mut newest.iter().map(|(id, ..)| *id).zip(&mut shown).collect());
            let trash = system_label(&conn, mailbox_id, LabelRole::Trash)?;
            let mut shown = newest.iter().zip(&shown);
            let listed = shown.find(|(_, shown)| shown.is_listed_under(label_id, trash));
            Ok(listed.map(|((id, ..), _)| *id))
        })
    }

    /// The Thread the Message is in now, or `None` if the store doesn't hold it, or it was deleted
    /// for good here. The server moves a Message to another as it gains Junk or loses it, and when
    /// mail that comes links two.
    pub fn thread_of(&self, mailbox_id: Uuid, message_id: Uuid) -> Result<Option<Uuid>> {
        self.readers.read(|conn| {
            // So that a draft the server gets between the two reads is in one of them.
            let conn = conn.unchecked_transaction()?;
            if is_deleted(&conn, mailbox_id, message_id, None)? {
                return Ok(None);
            }
            let thread = conn
                .prepare_cached("SELECT thread_id FROM messages WHERE mailbox_id = ?1 AND id = ?2")?
                .query_row(params![mailbox_id, message_id], |row| row.get(0))
                .optional()?;
            if thread.is_none() {
                let draft = waiting_for(&conn, mailbox_id, message_id)?;
                return Ok(draft.map(|draft| draft.thread_id));
            }
            Ok(thread)
        })
    }

    /// How many Threads the View holds.
    pub fn row_count(&self, view: View) -> Result<u32> {
        self.readers.read(|conn| {
            let count = conn
                .prepare_cached(
                    "SELECT count(*) FROM view_threads WHERE mailbox_id = ?1 AND label_id = ?2",
                )?
                .query_row(params![view.mailbox_id, view.label_id], |row| row.get(0))?;
            Ok(count)
        })
    }

    /// Where the Thread is among the View's rows, counting from 0, or `None`
    /// when the View doesn't hold it. It counts the rows `rows` lists before
    /// it, through the View's index.
    pub fn thread_index(&self, view: View, thread_id: Uuid) -> Result<Option<u32>> {
        self.readers.read(|conn| {
            let index = conn
                .prepare_cached(
                    "SELECT (SELECT count(*) FROM view_threads o
                             WHERE o.mailbox_id = v.mailbox_id AND o.label_id = v.label_id
                               AND (o.sorted_at, o.thread_id) > (v.sorted_at, v.thread_id))
                     FROM view_threads v
                     WHERE v.mailbox_id = ?1 AND v.label_id = ?2 AND v.thread_id = ?3",
                )?
                .query_row(params![view.mailbox_id, view.label_id, thread_id], |row| {
                    row.get(0)
                })
                .optional()?;
            Ok(index)
        })
    }

    /// Up to `limit` of the View's Threads, newest first, skipping the first
    /// `offset`.
    pub fn rows(&self, view: View, offset: u32, limit: u32) -> Result<Vec<Row>> {
        self.readers.read(|conn| {
            // One snapshot, so that a row never says it waits once it is under Sent.
            let conn = conn.unchecked_transaction()?;
            let sending = sending_in(&conn, view.mailbox_id)?;
            let rows = conn
                .prepare_cached(
                    "SELECT v.thread_id, v.sorted_at, t.received_at, t.subject, t.snippet,
                       t.people, t.message_count, t.unread, t.starred, t.has_attachments
                     FROM view_threads v
                     JOIN threads t ON t.mailbox_id = v.mailbox_id AND t.id = v.thread_id
                       AND t.in_trash = v.in_trash
                     WHERE v.mailbox_id = ?1 AND v.label_id = ?2
                     ORDER BY v.sorted_at DESC, v.thread_id DESC
                     LIMIT ?3 OFFSET ?4",
                )?
                .query_map(
                    params![view.mailbox_id, view.label_id, limit, offset],
                    |row| {
                        Ok((
                            Row {
                                thread_id: row.get(0)?,
                                sorted_at: row.get(1)?,
                                received_at: row.get(2)?,
                                subject: row.get(3)?,
                                snippet: row.get(4)?,
                                people: Vec::new(),
                                message_count: row.get(6)?,
                                unread: row.get(7)?,
                                starred: row.get(8)?,
                                is_sending: false,
                                has_attachments: row.get(9)?,
                            },
                            row.get::<_, String>(5)?,
                        ))
                    },
                )?
                .map(|row| {
                    let (mut row, people) = row?;
                    row.people = serde_json::from_str(&people)?;
                    row.is_sending = sending.iter().any(|(_, thread)| *thread == row.thread_id);
                    Ok(row)
                })
                .collect::<Result<_>>()?;
            Ok(rows)
        })
    }

    /// The Thread's Messages, those in Trash included, oldest first, with the outbox laid over
    /// them.
    pub fn thread(&self, mailbox_id: Uuid, thread_id: Uuid) -> Result<Vec<Message>> {
        Ok(self.thread_and_sending(mailbox_id, thread_id)?.0)
    }

    /// [`Store::thread`], with the IDs of the Mailbox's Messages that wait to be sent, as of the
    /// same moment.
    pub fn thread_and_sending(
        &self,
        mailbox_id: Uuid,
        thread_id: Uuid,
    ) -> Result<(Vec<Message>, Vec<Uuid>)> {
        self.readers.read(|conn| {
            // One snapshot, so an Action never leaves the outbox between the reads.
            let conn = conn.unchecked_transaction()?;
            let messages = thread(&conn, mailbox_id, thread_id)?;
            let sending = sending_in(&conn, mailbox_id)?.into_iter();
            Ok((
                messages,
                sending.map(|(message_id, _)| message_id).collect(),
            ))
        })
    }
}

/// As [`Store::thread`].
fn thread(conn: &Connection, mailbox_id: Uuid, thread_id: Uuid) -> Result<Vec<Message>> {
    let mut labels = conn.prepare_cached(LABELS_OF)?;
    let mut messages = conn.prepare_cached(
        r#"SELECT id, thread_id, version, raw, size, received_at, date, "from", "to",
             cc, reply_to, subject, message_id, snippet, attachments, read, starred,
             answered, was_sent
           FROM messages WHERE mailbox_id = ?1 AND thread_id = ?2
           ORDER BY received_at, id"#,
    )?;
    let mut rows = messages.query(params![mailbox_id, thread_id])?;
    let mut thread = Vec::new();
    let mut shown = Vec::new();
    while let Some(row) = rows.next()? {
        let id: Uuid = row.get(0)?;
        shown.push(Shown {
            version: row.get(2)?,
            raw: row.get(3)?,
            read: row.get(15)?,
            starred: row.get(16)?,
            answered: row.get(17)?,
            labels: labels_of(&mut labels, mailbox_id, id)?,
            is_deleted: false,
        });
        thread.push(Message {
            id,
            thread_id: row.get(1)?,
            version: row.get(2)?,
            raw: row.get(3)?,
            size: row.get(4)?,
            received_at: row.get(5)?,
            date: row.get(6)?,
            from: serde_json::from_str(&row.get::<_, String>(7)?)?,
            to: serde_json::from_str(&row.get::<_, String>(8)?)?,
            cc: serde_json::from_str(&row.get::<_, String>(9)?)?,
            reply_to: serde_json::from_str(&row.get::<_, String>(10)?)?,
            subject: row.get(11)?,
            message_id: row.get(12)?,
            snippet: row.get(13)?,
            attachments: serde_json::from_str(&row.get::<_, String>(14)?)?,
            labels: Vec::new(),
            flags: Vec::new(),
            was_sent: row.get(18)?,
        });
    }
    for draft in waiting_in_thread(conn, mailbox_id, thread_id)? {
        let held = thread.iter().position(|message| message.id == draft.id);
        match held {
            Some(at) => {
                thread[at] = Message {
                    version: thread[at].version,
                    was_sent: thread[at].was_sent,
                    ..draft
                }
            }
            None => {
                thread.push(draft);
                shown.push(shown_new(conn, mailbox_id)?);
            }
        }
    }
    let waiting = waiting_on_thread(conn, mailbox_id, thread_id)?;
    if !waiting.is_empty() {
        let ids = thread.iter().map(|message| message.id);
        let mut shown: HashMap<_, _> = ids.zip(&mut shown).collect();
        waiting.lay_over(&mut shown);
    }
    let mut shown = shown.into_iter();
    thread.retain_mut(|message| {
        let mut shown = shown.next().expect("one for each Message");
        message.labels = std::mem::take(&mut shown.labels);
        let is_deleted = shown.is_deleted;
        message.flags = shown.flags();
        !is_deleted
    });
    thread.sort_by(|a, b| (&a.received_at, a.id).cmp(&(&b.received_at, b.id)));
    Ok(thread)
}
