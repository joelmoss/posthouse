//! The rules for Labels that the server and the engine must share, so that what a Device shows
//! before it syncs is what the server will make of it (docs/specs/sync-protocol.md, section 9).

use icu_normalizer::ComposingNormalizerBorrowed;
use std::collections::HashMap;
use uuid::Uuid;

use crate::{Label, NewName};

/// The most characters a Label's name has.
const MAX_LABEL_NAME: usize = 255;

/// The name to keep for a Label that a person called this. Each part between slashes loses the
/// spaces around it, a run of spaces inside one becomes a single space, and a part with nothing in
/// it goes, so `/Work//Clients /` is `Work/Clients`. Empty if nothing is left. Control characters
/// count as spaces: Postgres can't store some of them, and no list can show any. Letters are
/// composed (NFC), or two names that look the same could both be taken.
fn tidy_label_name(name: &str) -> String {
    let composed = ComposingNormalizerBorrowed::new_nfc().normalize(name);
    let parts = composed.split('/').map(|part| {
        part.split(|c: char| c.is_whitespace() || c.is_control())
            .filter(|word| !word.is_empty())
            .collect::<Vec<_>>()
            .join(" ")
    });
    parts
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("/")
}

/// Whether a change of Labels is for a Message with this raw message and these Labels, when it was
/// meant for a draft that said `meant`. It is for no other text, nor for mail that has been sent,
/// whatever it says. `drafts` and `sent` are the Mailbox's Labels with those roles.
///
/// Sending a draft takes it out of Drafts and puts it under Sent, which is how a Device knows. One
/// in both is a draft that somebody put under Sent. The server also goes by its Deliveries.
pub fn is_meant_for(
    meant: &str,
    raw: &str,
    labels: &[Uuid],
    drafts: Option<Uuid>,
    sent: Option<Uuid>,
) -> bool {
    let has = |label: Option<Uuid>| label.is_some_and(|label| labels.contains(&label));
    meant == raw && (has(drafts) || !has(sent))
}

/// The IDs of the Mailbox's Labels with the roles that say what may be deleted for good.
#[derive(Clone, Copy, Debug, Default)]
pub struct MailboxRoles {
    pub drafts: Option<Uuid>,
    pub sent: Option<Uuid>,
    pub trash: Option<Uuid>,
}

/// Whether a `delete_forever` that names a Message with this raw message and these Labels deletes
/// it. It must be in Trash still. `meant` is what the person saw a draft say, and it must say that
/// still. With none, they saw mail that is no draft, so a draft stays.
pub fn is_to_be_deleted(
    meant: Option<&str>,
    raw: &str,
    labels: &[Uuid],
    roles: MailboxRoles,
) -> bool {
    let MailboxRoles {
        drafts,
        sent,
        trash,
    } = roles;
    let has = |label: Option<Uuid>| label.is_some_and(|label| labels.contains(&label));
    has(trash)
        && match meant {
            Some(meant) => is_meant_for(meant, raw, labels, drafts, sent),
            None => !has(drafts),
        }
}

/// Why a Label can't have a name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LabelNameRefusal<'l> {
    /// Nothing is left of it once it is tidied.
    Empty,
    TooLong,
    /// This Label has it, ignoring case.
    Taken(&'l Label),
    /// It would rename a System label.
    System,
}

/// The name to keep for a Label called this, if none of `labels` has it.
pub fn free_label_name<'l>(
    mut labels: impl Iterator<Item = &'l Label>,
    name: &str,
) -> Result<String, LabelNameRefusal<'l>> {
    let name = kept_label_name(name)?;
    let key = label_name_key(&name);
    match labels.find(|label| label_name_key(&label.name) == key) {
        Some(taken) => Err(LabelNameRefusal::Taken(taken)),
        None => Ok(name),
    }
}

/// The name to keep for a Label called this, whoever has it.
pub fn kept_label_name(name: &str) -> Result<String, LabelNameRefusal<'static>> {
    let name = tidy_label_name(name);
    if name.is_empty() {
        Err(LabelNameRefusal::Empty)
    } else if name.chars().count() > MAX_LABEL_NAME {
        Err(LabelNameRefusal::TooLong)
    } else {
        Ok(name)
    }
}

/// What `rename_label` does to a Mailbox's `labels`: the new names of the Label and of those in
/// `nested`. All of them are renamed, or none if one can't be. One may take the name that another of
/// them gives up. One that is gone is passed over, and one that has its new name already is left out.
pub fn rename_labels<'l>(
    labels: &'l [Label],
    label_id: Uuid,
    name: &str,
    nested: &[NewName],
) -> Result<Vec<NewName>, LabelNameRefusal<'l>> {
    let nested = nested.iter().map(|new| (new.label_id, new.name.as_str()));
    let named: HashMap<Uuid, &str> = nested.chain([(label_id, name)]).collect();
    // The names in use once all have moved, beginning with those that stay.
    let mut taken = HashMap::with_capacity(labels.len());
    let mut moving = Vec::with_capacity(named.len());
    for label in labels {
        match named.get(&label.id) {
            Some(_) if label.role.is_some() => return Err(LabelNameRefusal::System),
            Some(name) => moving.push((label, kept_label_name(name)?)),
            None => drop(taken.insert(label_name_key(&label.name), label)),
        }
    }
    let mut renames = Vec::with_capacity(moving.len());
    for (label, name) in moving {
        if let Some(taken) = taken.insert(label_name_key(&name), label) {
            return Err(LabelNameRefusal::Taken(taken));
        }
        if label.name != name {
            let label_id = label.id;
            renames.push(NewName { label_id, name });
        }
    }
    Ok(renames)
}

/// What two names share when they differ only in case. No two Labels of a Mailbox have the same.
///
/// It is what Postgres's `lower` gives in the server's locale, since the server's index compares
/// by that: each character's own lowercase, whatever is around it. Rust's `str::to_lowercase`
/// would make a final sigma of the last letter of `ΟΔΟΣ`.
pub fn label_name_key(name: &str) -> String {
    // `İ` is the only one whose lowercase is two characters: an `i`, and a dot to go over it.
    let simple = |c: char| c.to_lowercase().next().unwrap_or(c);
    name.chars().map(simple).collect()
}

/// Changes a Message's Labels as `change_labels` does. One in both `add` and `remove` ends up
/// removed. A Message left with none goes to the Inbox, or it would be in no View. `add` holds only
/// Labels that exist. `inbox` is `None` only in a store that hasn't synced its Labels.
pub fn change_labels_of(
    labels: &mut Vec<Uuid>,
    add: &[Uuid],
    remove: &[Uuid],
    inbox: Option<Uuid>,
) {
    for label in add {
        if !labels.contains(label) {
            labels.push(*label);
        }
    }
    labels.retain(|label| !remove.contains(label));
    if labels.is_empty() {
        labels.extend(inbox);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_is_tidied_part_by_part() {
        for (typed, kept) in [
            ("Work", "Work"),
            ("  Work\t", "Work"),
            ("Big   news", "Big news"),
            ("/Work//Clients /", "Work/Clients"),
            (" Work / Clients ", "Work/Clients"),
            ("line\none\0two", "line one two"),
            ("Cafe\u{301}", "Café"),
            ("///", ""),
            (" / / ", ""),
            ("", ""),
        ] {
            assert_eq!(tidy_label_name(typed), kept, "{typed:?}");
            assert_eq!(tidy_label_name(kept), kept, "{kept:?} is tidy already");
        }
    }

    #[test]
    fn a_name_has_a_character_and_no_more_than_the_most() {
        assert_eq!(kept_label_name(" / "), Err(LabelNameRefusal::Empty));
        // Two bytes each.
        assert!(kept_label_name(&"é".repeat(MAX_LABEL_NAME)).is_ok());
        let long = "é".repeat(MAX_LABEL_NAME + 1);
        assert_eq!(kept_label_name(&long), Err(LabelNameRefusal::TooLong));
    }

    #[test]
    fn a_rename_moves_all_it_lists_or_none() {
        let label = |(n, name): (u128, &&str)| Label {
            id: Uuid::from_u128(n),
            version: 1,
            name: (*name).into(),
            role: (*name == "Inbox").then_some(crate::LabelRole::Inbox),
        };
        let long = "é".repeat(MAX_LABEL_NAME + 1);
        type Case<'a> = (&'a [&'a str], &'a [&'a str], &'a [&'a str]);
        // The names of some Labels, what the first of them are to be called, and what comes of it.
        let cases: [Case; 9] = [
            // Another is under its old name, and one is gone.
            (
                &["Work", "Work/A", "Work/B"],
                &["Job", "Job/A"],
                &["Job", "Job/A"],
            ),
            (&["Work"], &["Job", "Job/A"], &["Job"]),
            // Each may have the name that another gives up.
            (
                &["Work", "Work/A"],
                &["Work/A", "Work/A/A"],
                &["Work/A", "Work/A/A"],
            ),
            (&["A", "B"], &["B", "A"], &["B", "A"]),
            (&["Work", "Work/A"], &["Work", " Work / B"], &["Work/B"]),
            (
                &["Work", "Work/A", "JOB/a"],
                &["Job", "Job/A"],
                &["taken by JOB/a"],
            ),
            (&["A", "B"], &["C", "c"], &["taken by A"]),
            (&["Work", "Inbox"], &["Job", "Job/In"], &["System"]),
            (&["Work", "Work/A"], &["Job", &long], &["TooLong"]),
        ];
        for (names, to, after) in cases {
            let labels: Vec<Label> = (0..).zip(names).map(label).collect();
            let new = |(n, name): (u128, &&str)| NewName {
                label_id: Uuid::from_u128(n),
                name: (*name).into(),
            };
            let nested: Vec<NewName> = (1..).zip(&to[1..]).map(new).collect();
            let renamed = match rename_labels(&labels, Uuid::nil(), to[0], &nested) {
                Ok(renames) => renames.into_iter().map(|new| new.name).collect(),
                Err(LabelNameRefusal::Taken(label)) => vec![format!("taken by {}", label.name)],
                Err(other) => vec![format!("{other:?}")],
            };
            assert_eq!(renamed, after, "{names:?} {to:?}");
        }
    }

    #[test]
    fn names_that_differ_only_in_case_share_a_key() {
        for (one, other) in [("work", "WORK"), ("Émile", "ÉMILE"), ("ОТЧЁТ", "отчёт")] {
            assert_eq!(label_name_key(one), label_name_key(other));
        }
        assert_eq!(label_name_key("ΟΔΟΣ"), "οδοσ");
        assert_eq!(label_name_key("İzmir"), "izmir");
        assert_ne!(label_name_key("Cafe"), label_name_key("Café"));
    }

    #[test]
    fn only_what_the_person_saw_in_trash_is_deleted_for_good() {
        let [drafts, sent, trash, work] = [1, 2, 3, 4].map(Uuid::from_u128);
        let roles = MailboxRoles {
            drafts: Some(drafts),
            sent: Some(sent),
            trash: Some(trash),
        };
        for (meant, labels, is_deleted) in [
            (None, vec![trash], true),
            (None, vec![trash, sent, work], true),
            (None, vec![work], false),
            (None, vec![trash, drafts], false),
            (Some("a"), vec![trash, drafts], true),
            (Some("a"), vec![drafts], false),
            (Some("b"), vec![trash, drafts], false),
            // It was sent since.
            (Some("a"), vec![trash, sent], false),
        ] {
            let deletes = is_to_be_deleted(meant, "a", &labels, roles);
            assert_eq!(deletes, is_deleted, "{meant:?} {labels:?}");
        }
        assert!(!is_to_be_deleted(
            None,
            "a",
            &[trash],
            MailboxRoles::default()
        ));
    }

    #[test]
    fn a_message_left_with_no_label_goes_to_the_inbox() {
        let [inbox, trash, work, home] = [1, 2, 3, 4].map(Uuid::from_u128);
        let changed = |labels: &[Uuid], add: &[Uuid], remove: &[Uuid]| {
            let mut labels = labels.to_vec();
            change_labels_of(&mut labels, add, remove, Some(inbox));
            labels
        };

        assert_eq!(changed(&[work], &[], &[work]), [inbox]);
        assert_eq!(changed(&[trash], &[], &[trash]), [inbox]);
        assert_eq!(changed(&[inbox], &[], &[inbox]), [inbox]);
        assert_eq!(changed(&[work], &[home], &[work, home]), [inbox]);
        assert_eq!(changed(&[work, home], &[], &[work]), [home]);
        assert_eq!(changed(&[trash, work], &[], &[work]), [trash]);
        assert_eq!(changed(&[work], &[home, work], &[]), [work, home]);
    }
}
