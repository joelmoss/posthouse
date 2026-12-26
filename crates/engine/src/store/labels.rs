//! A Mailbox's Labels as the apps see them: the server's, with those this Device has made, renamed
//! and deleted since laid over them (sync spec, section 9).

use posthouse_protocol::{
    Action, Change, Label, Problem, is_label_name, label_name_key, tidy_label_name,
};
use rusqlite::{Connection, params};
use uuid::Uuid;

use super::outbox::DropReason;
use super::reads::label_from;
use super::{Error, Result, Store, Writes};

/// Why a Label can't have a name, or can't change at all.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LabelRefusal {
    /// Nothing is left of the name once it is tidied.
    Empty,
    TooLong,
    /// Another Label has it, ignoring case. This is its name as that one writes it.
    Taken {
        name: String,
    },
    /// System labels can't be renamed or deleted.
    System,
}

/// The Mailbox's Labels by name, ignoring case, as they were once the Actions waiting before
/// `position` had been taken.
pub(super) fn labels_before(
    conn: &Connection,
    mailbox_id: Uuid,
    position: i64,
) -> Result<Vec<Label>> {
    let mut labels = conn
        .prepare_cached("SELECT id, version, name, role FROM labels WHERE mailbox_id = ?1")?
        .query_map([mailbox_id], label_from)?
        .collect::<rusqlite::Result<Vec<Label>>>()?;
    let mut waiting = conn.prepare_cached(
        "SELECT o.action FROM outbox_labels l JOIN outbox o ON o.position = l.position
         WHERE l.mailbox_id = ?1 AND l.position < ?2 ORDER BY l.position",
    )?;
    let mut waiting = waiting.query(params![mailbox_id, position])?;
    while let Some(row) = waiting.next()? {
        let action: Action = serde_json::from_str(&row.get::<_, String>(0)?)?;
        match action.change {
            Change::CreateLabel { label_id, name } => {
                // The server may have made it, and only its result is still to sync.
                if !labels.iter().any(|label| label.id == label_id) {
                    labels.push(Label {
                        id: label_id,
                        version: 0,
                        name,
                        role: None,
                    });
                }
            }
            Change::RenameLabel { label_id, name } => {
                if let Some(label) = labels.iter_mut().find(|label| label.id == label_id) {
                    label.name = name;
                }
            }
            Change::DeleteLabel { label_id } => labels.retain(|label| label.id != label_id),
            Change::ChangeLabels { .. } | Change::ChangeFlags { .. } => {}
        }
    }
    labels.sort_by_cached_key(|label| (label_name_key(&label.name), label.id));
    Ok(labels)
}

/// The Mailbox's Labels by name, with the whole outbox laid over them.
pub(super) fn labels_now(conn: &Connection, mailbox_id: Uuid) -> Result<Vec<Label>> {
    labels_before(conn, mailbox_id, i64::MAX)
}

/// The name to give a Label, tidied, if none of `labels` has it.
fn free_name<'l>(
    mut labels: impl Iterator<Item = &'l Label>,
    name: &str,
) -> Result<String, LabelRefusal> {
    let name = tidy_label_name(name);
    if name.is_empty() {
        return Err(LabelRefusal::Empty);
    }
    if !is_label_name(&name) {
        return Err(LabelRefusal::TooLong);
    }
    let key = label_name_key(&name);
    match labels.find(|label| label_name_key(&label.name) == key) {
        Some(taken) => Err(LabelRefusal::Taken {
            name: taken.name.clone(),
        }),
        None => Ok(name),
    }
}

/// The new name of the Label, and of each nested under it, in an order in which none is ever taken.
/// None if it has the name already, or is gone.
fn renames(
    labels: &[Label],
    label_id: Uuid,
    name: &str,
) -> Result<Vec<(Uuid, String)>, LabelRefusal> {
    let Some(label) = labels.iter().find(|label| label.id == label_id) else {
        return Ok(Vec::new());
    };
    if label.role.is_some() {
        return Err(LabelRefusal::System);
    }
    let under = label_name_key(&label.name) + "/";
    let (mut moving, staying): (Vec<&Label>, Vec<&Label>) = labels.iter().partition(|other| {
        other.id == label_id
            || other.role.is_none() && label_name_key(&other.name).starts_with(&under)
    });
    let others = labels.iter().filter(|other| other.id != label_id);
    let name = free_name(others, name)?;
    if name == label.name {
        return Ok(Vec::new());
    }
    let length = label.name.chars().count();
    // One may go to where another is, which must make way first. When the names get longer that is
    // a longer one, and when they get shorter a shorter one.
    moving.sort_by_key(|label| label.name.chars().count());
    if name.chars().count() > length {
        moving.reverse();
    }
    let mut renames = Vec::with_capacity(moving.len());
    for label in moving {
        let rest: String = label.name.chars().skip(length).collect();
        let name = free_name(staying.iter().copied(), &format!("{name}{rest}"))?;
        renames.push((label.id, name));
    }
    Ok(renames)
}

impl Store {
    /// The Mailbox's Labels by name, ignoring case, with the outbox laid over them.
    pub fn labels(&self, mailbox_id: Uuid) -> Result<Vec<Label>> {
        self.readers.read(|conn| {
            // One snapshot, so an Action never leaves the outbox between the two reads.
            let conn = conn.unchecked_transaction()?;
            labels_now(&conn, mailbox_id)
        })
    }

    /// Why a new Label can't be called this, or `renaming` can't, or `None` if it can.
    pub fn label_refusal(
        &self,
        mailbox_id: Uuid,
        name: &str,
        renaming: Option<Uuid>,
    ) -> Result<Option<LabelRefusal>> {
        let labels = self.labels(mailbox_id)?;
        Ok(match renaming {
            Some(label_id) => renames(&labels, label_id, name).err(),
            None => free_name(labels.iter(), name).err(),
        })
    }
}

impl Writes<'_> {
    /// Makes a Label, by queueing an Action, and returns its ID. It can be put on mail at once.
    /// `now` is in seconds since 1970, here and below.
    pub fn create_label(&self, mailbox_id: Uuid, name: &str, now: i64) -> Result<Uuid> {
        self.require_mailbox(mailbox_id)?;
        let labels = labels_now(self.tx, mailbox_id)?;
        let name = free_name(labels.iter(), name).map_err(Error::LabelRefused)?;
        let label_id = Uuid::now_v7();
        self.queue(mailbox_id, Change::CreateLabel { label_id, name }, now)?;
        Ok(label_id)
    }

    /// Renames a Label and each nested under it, by queueing an Action for each, and returns those
    /// renamed.
    pub fn rename_label(
        &self,
        mailbox_id: Uuid,
        label_id: Uuid,
        name: &str,
        now: i64,
    ) -> Result<Vec<Uuid>> {
        self.require_mailbox(mailbox_id)?;
        let labels = labels_now(self.tx, mailbox_id)?;
        let renames = renames(&labels, label_id, name).map_err(Error::LabelRefused)?;
        let mut renamed = Vec::with_capacity(renames.len());
        for (label_id, name) in renames {
            self.queue(mailbox_id, Change::RenameLabel { label_id, name }, now)?;
            renamed.push(label_id);
        }
        Ok(renamed)
    }

    /// Deletes a Label, which takes it off every Message, by queueing an Action. Those nested under
    /// it stay. Returns whether it was there.
    pub fn delete_label(&self, mailbox_id: Uuid, label_id: Uuid, now: i64) -> Result<bool> {
        self.require_mailbox(mailbox_id)?;
        let labels = labels_now(self.tx, mailbox_id)?;
        match labels.iter().find(|label| label.id == label_id) {
            None => Ok(false),
            Some(label) if label.role.is_some() => Err(Error::LabelRefused(LabelRefusal::System)),
            Some(_) => {
                self.queue(mailbox_id, Change::DeleteLabel { label_id }, now)?;
                Ok(true)
            }
        }
    }

    /// The server rejected the Label made by the Action at `position`, since another Device's has
    /// the name. Whatever waits that names it is still to be sent. Returns whether the person is to
    /// be told.
    ///
    /// One since deleted here is forgotten, and one since renamed is made under its last name. That
    /// is what the person asked for in the end. Otherwise the other Label takes its place, so the
    /// mail this one was put on gets that one, and the person is told.
    pub(super) fn label_name_was_taken(
        &self,
        mailbox_id: Uuid,
        position: i64,
        label_id: Uuid,
        problem: &Problem,
    ) -> Result<bool> {
        let later = self
            .tx
            .prepare_cached(
                "SELECT o.position, o.action
                 FROM outbox_labels l JOIN outbox o ON o.position = l.position
                 WHERE l.mailbox_id = ?1 AND l.label_id = ?2 AND l.position > ?3
                 ORDER BY l.position",
            )?
            .query_map(params![mailbox_id, label_id, position], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })?
            .collect::<rusqlite::Result<Vec<(i64, String)>>>()?;
        let mut last = None;
        for (position, action) in &later {
            last = Some(serde_json::from_str::<Action>(action)?.change);
            self.take_out(*position)?;
        }
        match last {
            Some(Change::RenameLabel { name, .. }) => {
                let action = Action {
                    // The server has given its answer under the old one.
                    id: Uuid::now_v7(),
                    change: Change::CreateLabel { label_id, name },
                };
                self.tx
                    .prepare_cached("UPDATE outbox SET id = ?2, action = ?3 WHERE position = ?1")?
                    .execute(params![
                        position,
                        action.id,
                        serde_json::to_string(&action)?
                    ])?;
                Ok(false)
            }
            Some(_) => {
                self.take_out(position)?;
                Ok(false)
            }
            None => {
                if let Some(other) = problem.label_id {
                    self.replace_label_id(mailbox_id, label_id, other)?;
                }
                let reason = DropReason::Rejected(problem.clone());
                self.drop_actions(&reason, "position = ?1", [position])
            }
        }
    }

    /// Puts the Label `new` in the place of `old`, in the outbox and in any change that names the
    /// old one later, such as an undo.
    pub(super) fn replace_label_id(&self, mailbox_id: Uuid, old: Uuid, new: Uuid) -> Result<()> {
        self.tx
            .prepare_cached(
                "UPDATE replaced_labels SET new = ?3 WHERE mailbox_id = ?1 AND new = ?2",
            )?
            .execute(params![mailbox_id, old, new])?;
        self.tx
            .prepare_cached(
                "INSERT INTO replaced_labels (mailbox_id, old, new) VALUES (?1, ?2, ?3)",
            )?
            .execute(params![mailbox_id, old, new])?;
        self.replace_label_in_outbox(mailbox_id, old, new)
    }

    /// Notes what the Label's coming or going changes: its View, and the Threads that carry it or
    /// that an Action would put it on.
    pub(super) fn touch_label(&self, mailbox_id: Uuid, label_id: Uuid) -> Result<()> {
        self.note_view(mailbox_id, label_id);
        self.touch_carrying(mailbox_id, label_id)?;
        self.touch_under_label(mailbox_id, label_id)
    }
}
