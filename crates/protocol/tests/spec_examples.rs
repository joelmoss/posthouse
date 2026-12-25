//! Every JSON example in docs/specs/sync-protocol.md, read into the shared types and written back
//! out (section 12 of the spec). The examples come from the spec itself, so a new one fails here
//! until `EXAMPLES` says which type it is.

use std::path::Path;

use posthouse_protocol::*;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

/// What an example is.
enum Example {
    /// The shared type of this name.
    Is(&'static str),
    /// Apple's envelope around a shared type, which is at this JSON pointer.
    Holds(&'static str, &'static str),
    /// A type that isn't built yet, and why. No shared type may read it and know any field of it
    /// but `id`.
    NotBuilt(&'static str),
    /// A list, at the first JSON pointer, that the shared type of this name doesn't read yet, and
    /// why. The items at these places in it are read as the second type, and no other is.
    Partly {
        whole: &'static str,
        list: &'static str,
        item: &'static str,
        read: &'static [usize],
        why: &'static str,
    },
    /// The shared type of this name, but for these fields, which it doesn't know yet, and why.
    IsBut(&'static str, &'static [&'static str], &'static str),
}
use Example::{Holds, Is, IsBut, NotBuilt, Partly};

/// Each example in the spec, in order, under the heading it follows.
const EXAMPLES: &[(&str, Example)] = &[
    ("Passkey (the default)", Is("PasskeyOptions")),
    ("Passkey (the default)", Is("PasskeySignIn")),
    ("Password (the fallback)", Is("PasswordSignIn")),
    ("Token pair", Is("TokenPair")),
    ("Refreshing and signing out", Is("Refresh")),
    ("3. What a User can open", Is("Me")),
    ("Asking for changes", Is("Changes")),
    ("Asking for changes", Is("Changes")),
    ("First sync", Is("Labels")),
    ("First sync", Is("Messages")),
    ("The live connection", Is("Nudge")),
    ("The live connection", Is("Nudge")),
    ("Silent push", Holds("/posthouse", "Nudge")),
    (
        "Sending the outbox",
        Partly {
            whole: "Actions",
            list: "/actions",
            item: "Action",
            read: &[0, 1],
            why: "`rename_label` comes in #137",
        },
    ),
    ("Sending the outbox", Is("ActionResults")),
    ("The Actions", Is("Action")),
    ("Drafts", NotBuilt("`save_draft` comes in #140")),
    (
        "Drafts",
        IsBut(
            "ActionResult",
            &["saved_as", "saved_because"],
            "they come in #142",
        ),
    ),
    ("Sending", NotBuilt("`send` comes in #143")),
    ("10. Errors and busy servers", Is("Problem")),
];

type Rewrite = fn(&Value) -> Result<Value, String>;

macro_rules! types {
    ($($name:ident),* $(,)?) => {
        &[$((stringify!($name), rewrite::<$name> as Rewrite)),*]
    };
}

/// Every shared type, so an example listed as not built is tried against all of them.
/// `every_shared_type_is_listed` keeps it whole.
const TYPES: &[(&str, Rewrite)] = types![
    Action,
    ActionOutcome,
    ActionResult,
    ActionResults,
    Actions,
    Assertion,
    Attachment,
    Change,
    Changes,
    Deleted,
    DeletedKind,
    Flag,
    Label,
    LabelRole,
    Labels,
    MailboxSummary,
    Me,
    Message,
    Messages,
    NewDevice,
    Nudge,
    PasskeyOptions,
    PasskeySignIn,
    PasswordSignIn,
    Person,
    Platform,
    Problem,
    PublicKeyOptions,
    Refresh,
    TokenPair,
    UserSummary,
    WorkspaceSummary,
];

/// Reads the example as a `T` and writes it back.
fn rewrite<T: Serialize + DeserializeOwned>(example: &Value) -> Result<Value, String> {
    let read: T = serde_json::from_value(example.clone()).map_err(|e| e.to_string())?;
    serde_json::to_value(&read).map_err(|e| e.to_string())
}

/// Whether the type reads the example and writes the same back. A field either side doesn't know
/// is lost or added on the way, so it comes out different.
fn reads_as(name: &str, example: &Value) -> Result<(), String> {
    let (_, rewrite) = TYPES
        .iter()
        .find(|(listed, _)| *listed == name)
        .unwrap_or_else(|| panic!("{name} isn't in TYPES"));
    let written = rewrite(example)?;
    if written == *example {
        Ok(())
    } else {
        Err(format!("it comes back as {written:#}"))
    }
}

/// The example's own fields that a type reading it knows: those it writes back. None if it can't
/// read it.
///
/// `id` doesn't count. Almost every object has one, so a type such as `UserSummary`, which needs
/// nothing else, reads them all by accident. Any other field says the type is for this example,
/// even if it loses the rest, which is the drift to find.
fn fields_known(rewrite: Rewrite, example: &Value) -> Vec<&str> {
    let (Some(fields), Ok(written)) = (example.as_object(), rewrite(example)) else {
        return vec![];
    };
    fields
        .keys()
        .map(String::as_str)
        .filter(|field| *field != "id" && written.get(field).is_some())
        .collect()
}

struct Found {
    heading: String,
    /// The line in the spec its block starts on.
    line: usize,
    json: Value,
}

/// Every JSON example in the spec, with the heading above it.
fn examples_in(spec: &str) -> Vec<Found> {
    let mut found = Vec::new();
    let mut heading = "";
    // The open block's language, first line and text.
    let mut block: Option<(&str, usize, String)> = None;
    for (line, text) in (1..).zip(spec.lines()) {
        // A block inside a list is indented.
        let fence = text.trim_start().strip_prefix("```");
        match (&mut block, fence) {
            (None, Some(language)) => block = Some((language.trim(), line, String::new())),
            (None, None) if text.starts_with('#') => heading = text.trim_start_matches('#').trim(),
            (None, None) => {}
            (Some((_, _, body)), None) => {
                body.push_str(text);
                body.push('\n');
            }
            (Some(_), Some(_)) => {
                let (language, line, body) = block.take().expect("matched above");
                if language != "json" {
                    assert!(
                        !body.trim_start().starts_with(['{', '[']),
                        "line {line}: mark this JSON block as ```json, so it is tested"
                    );
                    continue;
                }
                let json = serde_json::from_str(&body)
                    .unwrap_or_else(|e| panic!("line {line}: the example isn't JSON: {e}"));
                found.push(Found {
                    heading: heading.into(),
                    line,
                    json,
                });
            }
        }
    }
    assert!(block.is_none(), "the spec's last block never ends");
    found
}

#[test]
fn every_example_in_the_spec_reads_into_its_type_and_back() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/specs/sync-protocol.md");
    let found = examples_in(&std::fs::read_to_string(path).unwrap());

    let headings: Vec<&str> = found.iter().map(|f| f.heading.as_str()).collect();
    let listed: Vec<&str> = EXAMPLES.iter().map(|(heading, _)| *heading).collect();
    assert_eq!(
        headings, listed,
        "the spec's examples (left) aren't the ones EXAMPLES lists (right)"
    );

    let mut wrong = Vec::new();
    for (found, (heading, example)) in found.iter().zip(EXAMPLES) {
        let at = format!("line {}, under \"{heading}\"", found.line);
        match example {
            Is(name) => {
                if let Err(why) = reads_as(name, &found.json) {
                    wrong.push(format!("{at}: not a {name}: {why}"));
                }
            }
            Holds(pointer, name) => {
                let held = found.json.pointer(pointer).unwrap_or(&Value::Null);
                if let Err(why) = reads_as(name, held) {
                    wrong.push(format!("{at}: no {name} at {pointer}: {why}"));
                }
            }
            Partly {
                whole,
                list,
                item,
                read,
                why,
            } => {
                if reads_as(whole, &found.json).is_ok() {
                    wrong.push(format!(
                        "{at}: listed as read in part ({why}), but {whole} reads it all now; list \
                         it as Is(\"{whole}\")"
                    ));
                }
                let items = found.json.pointer(list).and_then(Value::as_array);
                for (place, json) in items.expect("a list").iter().enumerate() {
                    match (read.contains(&place), reads_as(item, json)) {
                        (true, Err(e)) => wrong.push(format!("{at}: {place} isn't a {item}: {e}")),
                        (false, Ok(())) => {
                            wrong.push(format!("{at}: {item} reads {place} now; list it as read"));
                        }
                        _ => {}
                    }
                }
            }
            IsBut(name, missing, why) => {
                let mut known = found.json.clone();
                for field in *missing {
                    let taken = known
                        .as_object_mut()
                        .and_then(|fields| fields.remove(*field));
                    assert!(taken.is_some(), "{at}: it has no {field}");
                }
                if let Err(e) = reads_as(name, &known) {
                    wrong.push(format!("{at}: not a {name}, even without {missing:?}: {e}"));
                }
                let (_, rewrite) = TYPES.iter().find(|(listed, _)| listed == name).unwrap();
                let now = fields_known(*rewrite, &found.json);
                if missing.iter().any(|field| now.contains(field)) {
                    wrong.push(format!("{at}: {name} knows one of {missing:?} now ({why})"));
                }
            }
            NotBuilt(reason) => {
                for (name, rewrite) in TYPES {
                    let known = fields_known(*rewrite, &found.json);
                    if !known.is_empty() {
                        wrong.push(format!(
                            "{at}: listed as not built ({reason}), but {name} reads its {} now; \
                             list it as Is(\"{name}\")",
                            known.join(", ")
                        ));
                    }
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// A type for an example listed as not built is noticed even if it loses a field, and one that
/// reads only its `id` isn't taken for it.
#[test]
fn a_type_that_loses_a_field_is_still_noticed() {
    #[derive(Serialize, serde::Deserialize)]
    struct Forgetful {
        id: String,
        status: String,
        version: i64,
    }
    let result = serde_json::json!({
        "id": "0193a4f2-7c1e-7b3a-9d2e-5f6a7b8c9d33",
        "status": "applied",
        "version": 1046,
        "saved_as": "0193a4f2-7c1e-7b3a-9d2e-5f6a7b8c9d14"
    });

    assert_eq!(
        fields_known(rewrite::<Forgetful>, &result),
        ["status", "version"]
    );
    assert!(rewrite::<UserSummary>(&result).is_ok());
    assert!(fields_known(rewrite::<UserSummary>, &result).is_empty());
}

/// Without this, a type built for an example listed as not built could go unnoticed.
#[test]
fn every_shared_type_is_listed() {
    let folder = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut declared: Vec<String> = Vec::new();
    for file in std::fs::read_dir(folder).unwrap() {
        let source = std::fs::read_to_string(file.unwrap().path()).unwrap();
        declared.extend(source.lines().filter_map(|line| {
            let rest = line
                .strip_prefix("pub struct ")
                .or_else(|| line.strip_prefix("pub enum "))?;
            let name = rest.split(|c: char| !c.is_alphanumeric()).next()?;
            Some(name.to_owned())
        }));
    }
    declared.sort_unstable();

    let mut listed: Vec<&str> = TYPES.iter().map(|(name, _)| *name).collect();
    listed.sort_unstable();
    assert_eq!(
        declared, listed,
        "crates/protocol's types (left), TYPES (right)"
    );
}
