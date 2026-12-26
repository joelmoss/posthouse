//! The rules for Labels that the server and the engine must share, so that what a Device shows
//! before it syncs is what the server will make of it (docs/specs/sync-protocol.md, section 9).

use icu_normalizer::ComposingNormalizerBorrowed;
use uuid::Uuid;

/// The most characters a Label's name has.
pub const MAX_LABEL_NAME: usize = 255;

/// The name to keep for a Label that a person called this. Each part between slashes loses the
/// spaces around it, a run of spaces inside one becomes a single space, and a part with nothing in
/// it goes, so `/Work//Clients /` is `Work/Clients`. Empty if nothing is left. Control characters
/// count as spaces: Postgres can't store some of them, and no list can show any. Letters are
/// composed (NFC), or two names that look the same could both be taken.
pub fn tidy_label_name(name: &str) -> String {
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

/// Whether a tidied name is one a Label can have.
pub fn is_label_name(tidied: &str) -> bool {
    !tidied.is_empty() && tidied.chars().count() <= MAX_LABEL_NAME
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
        assert!(!is_label_name(""));
        // Two bytes each.
        assert!(is_label_name(&"é".repeat(MAX_LABEL_NAME)));
        assert!(!is_label_name(&"é".repeat(MAX_LABEL_NAME + 1)));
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
