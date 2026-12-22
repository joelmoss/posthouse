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
    /// A type that isn't built yet, and why. No shared type may read it.
    NotBuilt(&'static str),
}
use Example::{Holds, Is, NotBuilt};

/// Each example in the spec, in order, under the heading it follows.
const EXAMPLES: &[(&str, Example)] = &[
    ("Passkey (the default)", Is("PasskeyOptions")),
    ("Passkey (the default)", Is("PasskeySignIn")),
    ("Password (the fallback)", Is("PasswordSignIn")),
    ("Token pair", Is("TokenPair")),
    (
        "Refreshing and signing out",
        NotBuilt("`history` joins the refresh in #155"),
    ),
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
        NotBuilt("Actions come with their endpoint, in #133"),
    ),
    (
        "Sending the outbox",
        NotBuilt("Action results come with their endpoint, in #133"),
    ),
    ("Drafts", NotBuilt("`save_draft` comes in #140")),
    (
        "Drafts",
        NotBuilt("`saved_as` and `saved_because` come in #142"),
    ),
    ("Sending", NotBuilt("`send` comes in #143")),
    ("10. Errors and busy servers", Is("Problem")),
];

type RoundTrip = fn(&Value) -> Result<(), String>;

macro_rules! types {
    ($($name:ident),* $(,)?) => {
        &[$((stringify!($name), round_trip::<$name> as RoundTrip)),*]
    };
}

/// Every shared type, so an example listed as not built is tried against all of them.
/// `every_shared_type_is_listed` keeps it whole.
const TYPES: &[(&str, RoundTrip)] = types![
    Assertion,
    Attachment,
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

/// Reads the example as a `T` and writes it back. A field either side doesn't know is lost or
/// added on the way, so it comes out different.
fn round_trip<T: Serialize + DeserializeOwned>(example: &Value) -> Result<(), String> {
    let read: T = serde_json::from_value(example.clone()).map_err(|e| e.to_string())?;
    let written = serde_json::to_value(&read).map_err(|e| e.to_string())?;
    if written == *example {
        Ok(())
    } else {
        Err(format!("it comes back as {written:#}"))
    }
}

fn reads_as(name: &str, example: &Value) -> Result<(), String> {
    let (_, round_trip) = TYPES
        .iter()
        .find(|(listed, _)| *listed == name)
        .unwrap_or_else(|| panic!("{name} isn't in TYPES"));
    round_trip(example)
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
            NotBuilt(reason) => {
                for (name, round_trip) in TYPES {
                    if round_trip(&found.json).is_ok() {
                        wrong.push(format!(
                            "{at}: listed as not built ({reason}), but {name} reads it now; list \
                             it as Is(\"{name}\")"
                        ));
                    }
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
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
