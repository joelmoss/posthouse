//! A Mailbox's Labels as the apps see them: the server's, with those this Device has made, renamed
//! and deleted since laid over them (sync spec, section 9).

use std::collections::HashSet;

use posthouse_protocol::{
    Action, Change, Label, LabelNameRefusal, NewName, Problem, free_label_name, label_name_key,
    rename_labels,
};
use rusqlite::{Connection, OptionalExtension, params};
use uuid::Uuid;

use super::outbox::{DropReason, RESULT_HERE};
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
    position: i64,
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
                let renames = rename_labels(&labels, label_id, &name, nested.as_deref());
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

/// The ID the Label has now, if the server's has taken its place.
pub(super) fn current_label(conn: &Connection, mailbox_id: Uuid, id: Uuid) -> Result<Uuid> {
    let new = conn
        .prepare_cached("SELECT new FROM replaced_labels WHERE mailbox_id = ?1 AND old = ?2")?
        .query_row(params![mailbox_id, id], |row| row.get(0))
        .optional()?;
    Ok(new.unwrap_or(id))
}

/// Why the Label can't be called this, or can't be renamed at all.
fn rename_refusal(labels: &[Label], label_id: Uuid, name: &str) -> Result<(), LabelRefusal> {
    if !labels.iter().any(|label| label.id == label_id) {
        return Err(LabelRefusal::Gone);
    }
    rename_labels(labels, label_id, name, None)?;
    Ok(())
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

/// The most bytes of Labels that a rename names to take along, so its Action fits in a request.
const NESTED_BYTES: usize = 48 * 1024;

/// As many of the Labels a rename names as its Action has room for.
fn that_fit(mut nested: Vec<NewName>) -> Vec<NewName> {
    let mut bytes = 0;
    let fit = nested.iter().take_while(|new| {
        // A name's quotes, field names and ID take less than this, and JSON may escape it.
        bytes += 100 + 2 * new.name.len();
        bytes <= NESTED_BYTES
    });
    let fit = fit.count();
    nested.truncate(fit);
    nested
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
                    rename_refusal(&labels, label_id, name).err()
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
        rename_refusal(&labels, label_id, name).map_err(Error::LabelRefused)?;
        let renames = rename_labels(&labels, label_id, name, None);
        let (own, nested): (Vec<_>, _) = renames
            .unwrap_or_default()
            .into_iter()
            .partition(|new| new.label_id == label_id);
        let Some(new) = own.into_iter().next() else {
            return Ok(false);
        };
        // While one with a list waits, the Label may still be under a name to spare when this gets
        // to the server.
        let waiting = self.changes_after(mailbox_id, label_id, 0)?;
        let lists = |(_, action): &(i64, Action)| {
            matches!(
                action.change,
                Change::RenameLabel {
                    nested: Some(_),
                    ..
                }
            )
        };
        let change = Change::RenameLabel {
            label_id,
            name: new.name,
            nested: waiting.iter().any(lists).then(|| that_fit(nested)),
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
            Some(_) => self.queue(mailbox_id, Change::DeleteLabel { label_id }, now),
        }
    }

    /// The server rejected the Label called `name` that the Action at `position` makes, since
    /// another has the name. Whatever waits that names it is still to be sent. Returns whether the
    /// person is to be told.
    ///
    /// If it is renamed or deleted later, it is made in the same place under a name to spare, and
    /// the rest goes on as the person did it. So it is if the other Label is, as when an earlier
    /// rename of that one was refused: then this one gets the name once that has given it up.
    /// Otherwise the other Label takes its place, so the mail this one was put on gets that one, and
    /// the person is told.
    pub(super) fn label_name_was_taken(
        &self,
        mailbox_id: Uuid,
        position: i64,
        label_id: Uuid,
        name: String,
        problem: &Problem,
    ) -> Result<bool> {
        let later = self.changes_after(mailbox_id, label_id, position)?;
        let given_up = match problem.label_id {
            Some(other) => !self.changes_after(mailbox_id, other, position)?.is_empty(),
            None => false,
        };
        if later.is_empty() && !given_up {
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
        for (position, mut action) in later.iter().cloned() {
            // Under the name to spare it has none of those that were nested under it here, and may
            // have some that aren't its own. Each rename says which, since the one before may be
            // refused. One that does already is from a name to spare that was taken too.
            let Change::RenameLabel {
                name: to,
                nested: nested @ None,
                ..
            } = &mut action.change
            else {
                continue;
            };
            *nested = Some(self.nested_before(mailbox_id, position, label_id, to)?);
            self.rewrite(position, &action)?;
        }
        let used = self.label_names_used(mailbox_id)?;
        if later.is_empty() {
            let queued_at = self
                .tx
                .prepare_cached("SELECT queued_at FROM outbox WHERE position = ?1")?
                .query_row([position], |row| row.get(0))?;
            let change = Change::RenameLabel {
                label_id,
                name: name.clone(),
                // Those nested under it have the name already.
                nested: Some(Vec::new()),
            };
            self.queue(mailbox_id, change, queued_at)?;
        }
        let action = Action {
            // The server has given its answer under the old one.
            id: Uuid::now_v7(),
            change: Change::CreateLabel {
                label_id,
                name: spare_name(&name, &used),
            },
        };
        self.rewrite(position, &action)?;
        Ok(false)
    }

    /// Whether nobody need hear that this rename, at `position`, was refused: the Label was only on
    /// its way to another name, or to being deleted. But deleting it leaves those nested under it,
    /// which were to have new names.
    pub(super) fn rename_is_moot(
        &self,
        mailbox_id: Uuid,
        position: i64,
        change: &Change,
    ) -> Result<bool> {
        let Change::RenameLabel {
            label_id,
            name,
            nested,
        } = change
        else {
            return Ok(false);
        };
        let later = self.changes_after(mailbox_id, *label_id, position)?;
        Ok(match later.first().map(|(_, action)| &action.change) {
            Some(Change::DeleteLabel { .. }) => {
                let labels = labels_before(self.tx, mailbox_id, position)?;
                let renames = rename_labels(&labels, *label_id, name, nested.as_deref());
                renames.is_ok_and(|renames| renames.iter().all(|new| new.label_id == *label_id))
            }
            later => later.is_some(),
        })
    }

    /// The Actions waiting after `position` that rename the Label or delete it, in order.
    pub(super) fn changes_after(
        &self,
        mailbox_id: Uuid,
        label_id: Uuid,
        position: i64,
    ) -> Result<Vec<(i64, Action)>> {
        self.tx
            .prepare_cached(
                "SELECT o.position, o.action
                 FROM outbox_labels l JOIN outbox o ON o.position = l.position
                 WHERE l.mailbox_id = ?1 AND l.label_id = ?2 AND l.position > ?3
                 ORDER BY l.position",
            )?
            .query_map(params![mailbox_id, label_id, position], |row| {
                Ok((row.get(0)?, row.get::<_, String>(1)?))
            })?
            .map(|row| {
                let (position, action) = row?;
                Ok((position, serde_json::from_str(&action)?))
            })
            .collect()
    }

    /// Changes the Action at `position`.
    fn rewrite(&self, position: i64, action: &Action) -> Result<()> {
        self.tx
            .prepare_cached("UPDATE outbox SET id = ?2, action = ?3 WHERE position = ?1")?
            .execute(params![position, action.id, serde_json::to_string(action)?])?;
        Ok(())
    }

    /// The names that those nested under the Label, before the Action at `position` renames it, have
    /// after that.
    fn nested_before(
        &self,
        mailbox_id: Uuid,
        position: i64,
        label_id: Uuid,
        to: &str,
    ) -> Result<Vec<NewName>> {
        let labels = labels_before(self.tx, mailbox_id, position)?;
        let mut renames = rename_labels(&labels, label_id, to, None).unwrap_or_default();
        renames.retain(|new| new.label_id != label_id);
        Ok(that_fit(renames))
    }

    /// The key of each name that a Label has now, or has at any time as the outbox is replayed.
    fn label_names_used(&self, mailbox_id: Uuid) -> Result<HashSet<String>> {
        let positions = self
            .tx
            .prepare_cached("SELECT position FROM outbox_labels WHERE mailbox_id = ?1")?
            .query_map([mailbox_id], |row| row.get(0))?
            .collect::<rusqlite::Result<Vec<i64>>>()?;
        let mut used = HashSet::new();
        for position in positions.into_iter().chain([i64::MAX]) {
            let labels = labels_before(self.tx, mailbox_id, position)?;
            used.extend(labels.iter().map(|label| label_name_key(&label.name)));
        }
        Ok(used)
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
