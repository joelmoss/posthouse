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
    let name = kept_name(name)?;
    let key = label_name_key(&name);
    match labels.find(|label| label_name_key(&label.name) == key) {
        Some(taken) => Err(LabelNameRefusal::Taken(taken)),
        None => Ok(name),
    }
}

fn kept_name(name: &str) -> Result<String, LabelNameRefusal<'static>> {
    let name = tidy_label_name(name);
    if name.is_empty() {
        Err(LabelNameRefusal::Empty)
    } else if name.chars().count() > MAX_LABEL_NAME {
        Err(LabelNameRefusal::TooLong)
    } else {
        Ok(name)
    }
}

/// What `rename_label` does to a Mailbox's `labels`: the new name of the Label, and of those that
/// move with it. They are the ones in `nested` that are there or, without it, each nested under the
/// Label's name. One that can't have its new name refuses them all. Any that has it already is left
/// out. If the Label is gone, there are none.
pub fn rename_labels<'l>(
    labels: &'l [Label],
    label_id: Uuid,
    name: &str,
    nested: Option<&[NewName]>,
) -> Result<Vec<NewName>, LabelNameRefusal<'l>> {
    let Some(label) = labels.iter().find(|label| label.id == label_id) else {
        return Ok(Vec::new());
    };
    if label.role.is_some() {
        return Err(LabelNameRefusal::System);
    }
    let name = free_label_name(labels.iter().filter(|other| other.id != label_id), name)?;
    let under = label_name_key(&label.name) + "/";
    let length = label.name.chars().count();
    let mut renames = Vec::new();
    let named = |label: &Label| nested?.iter().find(|new| new.label_id == label.id);
    // The names in use once all have moved, beginning with those that stay.
    let mut taken = HashMap::with_capacity(labels.len());
    for other in labels {
        let key = label_name_key(&other.name);
        let own = other.role.is_none();
        let new = if other.id == label_id {
            name.clone()
        } else if let Some(new) = named(other).filter(|_| own) {
            kept_name(&new.name)?
        } else if nested.is_none() && own && key.starts_with(&under) {
            let rest: String = other.name.chars().skip(length).collect();
            kept_name(&format!("{name}{rest}"))?
        } else {
            taken.insert(key, other);
            continue;
        };
        renames.push((other, new));
    }
    for (label, new) in &renames {
        if let Some(taken) = taken.insert(label_name_key(new), label) {
            return Err(LabelNameRefusal::Taken(taken));
        }
    }
    let changed = renames
        .into_iter()
        .filter(|(label, new)| label.name != *new);
    let renamed = changed.map(|(label, name)| NewName {
        label_id: label.id,
        name,
    });
    Ok(renamed.collect())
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
        assert_eq!(kept_name(" / "), Err(LabelNameRefusal::Empty));
        // Two bytes each.
        assert!(kept_name(&"é".repeat(MAX_LABEL_NAME)).is_ok());
        let long = "é".repeat(MAX_LABEL_NAME + 1);
        assert_eq!(kept_name(&long), Err(LabelNameRefusal::TooLong));
    }

    /// The names once the first has been renamed, or the Label in the way.
    fn renamed(
        names: &[&str],
        to: &str,
        nested: Option<&[(u128, &str)]>,
    ) -> Result<Vec<String>, String> {
        let label = |(n, name): (u128, &&str)| Label {
            id: Uuid::from_u128(n),
            version: 1,
            name: (*name).into(),
            role: (*name == "Inbox").then_some(crate::LabelRole::Inbox),
        };
        let mut labels: Vec<Label> = (0..).zip(names).map(label).collect();
        let new = |(n, name): &(u128, &str)| NewName {
            label_id: Uuid::from_u128(*n),
            name: (*name).into(),
        };
        let nested: Option<Vec<_>> = nested.map(|nested| nested.iter().map(new).collect());
        let renames = rename_labels(&labels, Uuid::nil(), to, nested.as_deref());
        let renames = renames.map_err(|refusal| match refusal {
            LabelNameRefusal::Taken(label) => label.name.clone(),
            other => format!("{other:?}"),
        })?;
        for new in renames {
            let mut labels = labels.iter_mut();
            labels.find(|l| l.id == new.label_id).unwrap().name = new.name;
        }
        Ok(labels.into_iter().map(|label| label.name).collect())
    }

    #[test]
    fn a_rename_moves_those_nested_under_it_or_none() {
        let long = "é".repeat(MAX_LABEL_NAME);
        type Nested<'a> = Option<&'a [(u128, &'a str)]>;
        type Case<'a> = (&'a [&'a str], &'a str, Nested<'a>, &'a [&'a str]);
        let moved: [Case; 5] = [
            (
                &["Work", "work/A", "Work/A/B", "Workshop"],
                "Job",
                None,
                &["Job", "Job/A", "Job/A/B", "Workshop"],
            ),
            (
                &["Work", "Work/B", "Work/A/B"],
                "Work/A",
                None,
                &["Work/A", "Work/A/B", "Work/A/A/B"],
            ),
            (&["Up/In", "Up/In/In"], "Up", None, &["Up", "Up/In"]),
            // Only those it is told of, whatever its own name says. One is gone.
            (
                &["Work 2", "Work/A", "Work/B", "Work 2/C"],
                "Job",
                Some(&[(1, "Job/A"), (9, "Job/D")]),
                &["Job", "Job/A", "Work/B", "Work 2/C"],
            ),
            (&["W", "W/A"], "Job", Some(&[]), &["Job", "W/A"]),
        ];
        for (names, to, nested, after) in moved {
            assert_eq!(renamed(names, to, nested).unwrap(), after);
        }
        type Refused<'a> = (&'a [&'a str], &'a str, Nested<'a>, &'a str);
        let refused: [Refused; 5] = [
            (&["Work", "Job"], "JOB", None, "Job"),
            (&["Work", "Work/A", "Job/a"], "Job", None, "Job/a"),
            (
                &["W", "W/A", "Work/A"],
                "Job",
                Some(&[(1, "Job/A"), (2, "job/a")]),
                "W/A",
            ),
            (&["Inbox"], "Post", None, "System"),
            (&["W", "W/A"], &long, None, "TooLong"),
        ];
        for (names, to, nested, why) in refused {
            assert_eq!(renamed(names, to, nested).unwrap_err(), why);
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
