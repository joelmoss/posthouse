//! A Mailbox's Labels as the apps see them: the server's, with those this Device has made, renamed
//! and deleted since laid over them (sync spec, section 9).

use std::collections::HashSet;

use posthouse_protocol::{
    Action, Change, Label, LabelNameRefusal, NewName, Problem, free_label_name, kept_label_name,
    label_name_key, rename_labels,
};
use rusqlite::{Connection, OptionalExtension, params};
use uuid::Uuid;

use super::outbox::{BATCH_BYTES, DropReason, Position, RESULT_HERE};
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
    /// The Label to change has been deleted.
    Gone,
    /// More are nested under the Label than one Action can rename with it.
    TooManyNested,
}

impl From<LabelNameRefusal<'_>> for LabelRefusal {
    fn from(refusal: LabelNameRefusal<'_>) -> LabelRefusal {
        match refusal {
            LabelNameRefusal::Empty => LabelRefusal::Empty,
            LabelNameRefusal::TooLong => LabelRefusal::TooLong,
            LabelNameRefusal::Taken(label) => LabelRefusal::Taken {
                name: label.name.clone(),
            },
            LabelNameRefusal::System => LabelRefusal::System,
        }
    }
}

/// The Mailbox's Labels by name, ignoring case, as they were once the Actions waiting before
/// `position` had been taken.
pub(super) fn labels_before(
    conn: &Connection,
    mailbox_id: Uuid,
    position: Position,
) -> Result<Vec<Label>> {
    let mut labels = conn
        .prepare_cached("SELECT id, version, name, role FROM labels WHERE mailbox_id = ?1")?
        .query_map([mailbox_id], label_from)?
        .collect::<rusqlite::Result<Vec<Label>>>()?;
    let mut waiting = conn.prepare_cached(&format!(
        "SELECT o.action, {RESULT_HERE} FROM outbox_labels l
         JOIN outbox o ON o.position = l.position
         WHERE l.mailbox_id = ?1 AND l.position < ?2 ORDER BY l.position"
    ))?;
    let mut waiting = waiting.query(params![mailbox_id, position])?;
    while let Some(row) = waiting.next()? {
        let action: Action = serde_json::from_str(&row.get::<_, String>(0)?)?;
        let result: Option<i64> = row.get(1)?;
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
            Change::RenameLabel {
                label_id,
                name,
                nested,
            } => {
                // The server refuses it too, if it still can't be done when it gets there.
                let renames = rename_labels(&labels, label_id, &name, &nested);
                let renames = renames.unwrap_or_default();
                for new in renames {
                    let mut labels = labels.iter_mut();
                    let label = labels.find(|label| label.id == new.label_id);
                    // One the server has sent since already has that, and what came after it.
                    if let Some(label) = label.filter(|l| result.is_none_or(|v| l.version < v)) {
                        label.name = new.name;
                    }
                }
            }
            Change::DeleteLabel { label_id } => labels.retain(|label| label.id != label_id),
            Change::ChangeLabels { .. }
            | Change::ChangeFlags { .. }
            | Change::SaveDraft { .. }
            | Change::Send { .. }
            | Change::DeleteForever { .. } => {}
        }
    }
    labels.sort_by_cached_key(|label| (label_name_key(&label.name), label.id));
    Ok(labels)
}

/// The Mailbox's Labels by name, with the whole outbox laid over them.
pub(super) fn labels_now(conn: &Connection, mailbox_id: Uuid) -> Result<Vec<Label>> {
    labels_before(conn, mailbox_id, Position::END)
}

/// The ID the Label has now, if the server's has taken its place.
pub(super) fn current_label(conn: &Connection, mailbox_id: Uuid, id: Uuid) -> Result<Uuid> {
    let new = conn
        .prepare_cached("SELECT new FROM replaced_labels WHERE mailbox_id = ?1 AND old = ?2")?
        .query_row(params![mailbox_id, id], |row| row.get(0))
        .optional()?;
    Ok(new.unwrap_or(id))
}

/// The Action that calls the Label this, and moves those nested under it along. It lists them, as
/// they are here, so that the server moves what the person saw and nothing else. `None` if the Label
/// has the name already.
fn rename(labels: &[Label], label_id: Uuid, name: &str) -> Result<Option<Change>, LabelRefusal> {
    let label = labels.iter().find(|label| label.id == label_id);
    let label = label.ok_or(LabelRefusal::Gone)?;
    if label.role.is_some() {
        return Err(LabelRefusal::System);
    }
    let name = kept_label_name(name)?;
    let under = label_name_key(&label.name) + "/";
    let length = label.name.chars().count();
    let nested = labels
        .iter()
        .filter(|other| other.role.is_none() && label_name_key(&other.name).starts_with(&under));
    let nested: Vec<NewName> = nested
        .map(|other| NewName {
            label_id: other.id,
            name: name
                .chars()
                .chain(other.name.chars().skip(length))
                .collect(),
        })
        .collect();
    rename_labels(labels, label_id, &name, &nested)?;
    if label.name == name {
        return Ok(None);
    }
    let change = Change::RenameLabel {
        label_id,
        name,
        nested,
    };
    let bytes = serde_json::to_string(&change).map_or(usize::MAX, |action| action.len());
    if bytes > BATCH_BYTES {
        return Err(LabelRefusal::TooManyNested);
    }
    Ok(Some(change))
}

/// Whether the change renames the Label, by itself or along with another, or deletes it.
fn changes_label(change: &Change, id: Uuid) -> bool {
    match change {
        Change::RenameLabel {
            label_id, nested, ..
        } => *label_id == id || nested.iter().any(|new| new.label_id == id),
        Change::DeleteLabel { label_id } => *label_id == id,
        _ => false,
    }
}

/// A name like this one with a number after it, higher than any it has, whose key isn't `used`. Nor
/// is any of those nested under it, or they would seem to be the Label's.
fn spare_name(name: &str, used: &HashSet<String>) -> String {
    let numbered = name
        .rsplit_once(' ')
        .and_then(|(base, n)| Some((base, u64::from(n.parse::<u32>().ok()?) + 1)));
    let (base, mut n) = numbered.unwrap_or((name, 2));
    loop {
        // Short enough for the number to fit.
        let cut: String = base.chars().take(240).collect();
        let spare = format!("{} {n}", cut.trim_end_matches([' ', '/']));
        let key = label_name_key(&spare);
        let under = format!("{key}/");
        if !used
            .iter()
            .any(|used| *used == key || used.starts_with(&under))
        {
            return spare;
        }
        n += 1;
    }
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
        self.readers.read(|conn| {
            let conn = conn.unchecked_transaction()?;
            let labels = labels_now(&conn, mailbox_id)?;
            Ok(match renaming {
                Some(label_id) => {
                    let label_id = current_label(&conn, mailbox_id, label_id)?;
                    rename(&labels, label_id, name).err()
                }
                None => free_label_name(labels.iter(), name).err().map(Into::into),
            })
        })
    }
}

impl Writes<'_> {
    /// Makes a Label, by queueing an Action, and returns its ID. It can be put on mail at once.
    /// `now` is in seconds since 1970, here and below.
    pub fn create_label(&self, mailbox_id: Uuid, name: &str, now: i64) -> Result<Uuid> {
        self.require_mailbox(mailbox_id)?;
        let labels = labels_now(self.tx, mailbox_id)?;
        let name = free_label_name(labels.iter(), name)
            .map_err(|refusal| Error::LabelRefused(refusal.into()))?;
        let label_id = Uuid::now_v7();
        self.queue(mailbox_id, Change::CreateLabel { label_id, name }, now)?;
        Ok(label_id)
    }

    /// Renames a Label and those nested under it, by queueing an Action. Returns whether it hadn't
    /// the name already.
    pub fn rename_label(
        &self,
        mailbox_id: Uuid,
        label_id: Uuid,
        name: &str,
        now: i64,
    ) -> Result<bool> {
        self.require_mailbox(mailbox_id)?;
        let labels = labels_now(self.tx, mailbox_id)?;
        let label_id = current_label(self.tx, mailbox_id, label_id)?;
        let change = rename(&labels, label_id, name).map_err(Error::LabelRefused)?;
        let Some(change) = change else {
            return Ok(false);
        };
        self.queue(mailbox_id, change, now)?;
        Ok(true)
    }

    /// Deletes a Label, which takes it off every Message, by queueing an Action. Those nested under
    /// it stay.
    pub fn delete_label(&self, mailbox_id: Uuid, label_id: Uuid, now: i64) -> Result<()> {
        self.require_mailbox(mailbox_id)?;
        let labels = labels_now(self.tx, mailbox_id)?;
        let label_id = current_label(self.tx, mailbox_id, label_id)?;
        match labels.iter().find(|label| label.id == label_id) {
            None => Err(Error::LabelRefused(LabelRefusal::Gone)),
            Some(label) if label.role.is_some() => Err(Error::LabelRefused(LabelRefusal::System)),
            Some(_) => {
                self.queue(mailbox_id, Change::DeleteLabel { label_id }, now)?;
                Ok(())
            }
        }
    }

    /// The server rejected the Label called `name` that the Action at `position` makes, since
    /// another has the name. Whatever waits that names it is still to be sent. Returns whether the
    /// person is to be told.
    ///
    /// Another Device's takes its place, so the mail this one was put on gets that one, and the
    /// person is told. But the person may have both, and mean each to have its own mail: that one
    /// was here, by another name, when this one was made, or something waiting names it, or renames
    /// or deletes this one. Then this one is made in the same place under a name to spare, and ends with the name
    /// it was last given here.
    pub(super) fn label_name_was_taken(
        &self,
        mailbox_id: Uuid,
        position: Position,
        label_id: Uuid,
        name: String,
        problem: &Problem,
    ) -> Result<bool> {
        let later = self.label_changes_after(mailbox_id, position)?;
        let changed = later.iter().any(|change| changes_label(change, label_id));
        let both = match problem.label_id {
            Some(other) => self.has_both(mailbox_id, other, position)?,
            None => false,
        };
        if !changed && !both {
            if let Some(other) = problem.label_id {
                // It is the server's, though the store has yet to hear of it at any version.
                let other_label = Label {
                    id: other,
                    version: 0,
                    name,
                    role: None,
                };
                self.apply_label(mailbox_id, &other_label)?;
                self.replace_label_id(mailbox_id, label_id, other)?;
            }
            let reason = DropReason::Rejected(problem.clone());
            return self.drop_actions(&reason, "position = ?1", [position]);
        }
        let spare = self.spare_name(mailbox_id, &name)?;
        if !changed {
            let queued_at = self
                .tx
                .prepare_cached("SELECT queued_at FROM outbox WHERE position = ?1")?
                .query_row([position], |row| row.get(0))?;
            let change = Change::RenameLabel {
                label_id,
                name,
                nested: Vec::new(),
            };
            self.queue(mailbox_id, change, queued_at)?;
        }
        let action = Action {
            // The server has given its answer under the old one.
            id: Uuid::now_v7(),
            change: Change::CreateLabel {
                label_id,
                name: spare,
            },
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

    /// Whether the person has had the Label and the one that the Action at `position` makes at once:
    /// it was here when that was taken, or something else that waits names it.
    fn has_both(&self, mailbox_id: Uuid, id: Uuid, position: Position) -> Result<bool> {
        let both = self
            .tx
            .prepare_cached(
                "SELECT 1 FROM labels WHERE mailbox_id = ?1 AND id = ?2 AND came_after < ?3
                 UNION ALL
                 SELECT 1 FROM outbox
                 WHERE mailbox_id = ?1 AND position <> ?3 AND instr(action, ?4) > 0",
            )?
            .exists(params![mailbox_id, id, position, id.to_string()])?;
        Ok(both)
    }

    /// Whether every Label that this change at `position` renames is renamed again later, or
    /// deleted. Then nobody need hear that the server refused it: each rename says where a Label
    /// goes, wherever it was.
    pub(super) fn is_superseded(
        &self,
        mailbox_id: Uuid,
        position: Position,
        change: &Change,
    ) -> Result<bool> {
        let Change::RenameLabel {
            label_id, nested, ..
        } = change
        else {
            return Ok(false);
        };
        let later = self.label_changes_after(mailbox_id, position)?;
        let mut renamed = nested.iter().map(|new| new.label_id).chain([*label_id]);
        Ok(renamed.all(|id| later.iter().any(|change| changes_label(change, id))))
    }

    /// What the Actions after `position` that make, rename or delete Labels do, in order.
    fn label_changes_after(&self, mailbox_id: Uuid, position: Position) -> Result<Vec<Change>> {
        self.tx
            .prepare_cached(
                "SELECT o.action FROM outbox_labels l JOIN outbox o ON o.position = l.position
                 WHERE l.mailbox_id = ?1 AND l.position > ?2 ORDER BY l.position",
            )?
            .query_map(params![mailbox_id, position], |row| row.get::<_, String>(0))?
            .map(|action| Ok(serde_json::from_str::<Action>(&action?)?.change))
            .collect()
    }

    /// A name to spare for a Label called this: one that no Label has, or has at any time as the
    /// outbox is replayed, and that none is nested under.
    fn spare_name(&self, mailbox_id: Uuid, name: &str) -> Result<String> {
        let mut used: HashSet<String> = self
            .tx
            .prepare_cached("SELECT name FROM labels WHERE mailbox_id = ?1")?
            .query_map([mailbox_id], |row| row.get::<_, String>(0))?
            .map(|name| Ok(label_name_key(&name?)))
            .collect::<Result<_>>()?;
        for change in self.label_changes_after(mailbox_id, Position::START)? {
            match change {
                Change::CreateLabel { name, .. } => drop(used.insert(label_name_key(&name))),
                Change::RenameLabel { name, nested, .. } => {
                    let names = nested.into_iter().map(|new| new.name).chain([name]);
                    used.extend(names.map(|name| label_name_key(&name)));
                }
                _ => {}
            }
        }
        Ok(spare_name(name, &used))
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
