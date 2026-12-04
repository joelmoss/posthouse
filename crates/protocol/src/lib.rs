//! Sync and API types shared by the engine and the server
//! (docs/specs/sync-protocol.md). Plain data, no I/O.
//!
//! Times are RFC 3339 strings in UTC, such as `"2026-12-02T09:14:07Z"`, and
//! versions are whole numbers below 2⁵³.

use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// `GET /v1/me`: what the User can open (section 3).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Me {
    pub user: UserSummary,
    pub workspaces: Vec<WorkspaceSummary>,
    pub mailboxes: Vec<MailboxSummary>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserSummary {
    pub id: Uuid,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceSummary {
    pub id: Uuid,
    pub name: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MailboxSummary {
    pub id: Uuid,
    pub workspace_id: Uuid,
    /// `None` while the Mailbox has no primary address.
    pub primary_address: Option<String>,
    pub version: i64,
}

/// A message on the live connection, `/v1/live` (section 8). Never carries
/// mail content.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Nudge {
    /// The Mailbox now has this version.
    Mailbox { mailbox_id: Uuid, version: i64 },
    /// The User's Workspaces, Mailboxes or settings changed.
    Me,
}

/// Someone named in a Message's address fields.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Person {
    pub name: Option<String>,
    pub address: String,
}

/// An attachment of a Message, found when the server parsed it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attachment {
    /// The MIME part it is, such as `"2"` or `"1.3"`.
    pub part: String,
    pub filename: Option<String>,
    /// Its MIME type.
    #[serde(rename = "type")]
    pub content_type: String,
    /// In bytes.
    pub size: i64,
}

/// A yes-or-no fact about a Message (section 6).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Flag {
    Read,
    Starred,
    Answered,
}

/// What a system label is, whatever its name or language.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LabelRole {
    Inbox,
    Sent,
    Drafts,
    Junk,
    Trash,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Label {
    pub id: Uuid,
    pub version: i64,
    /// Unique within the Mailbox, ignoring case. `/` nests one Label under
    /// another.
    pub name: String,
    /// `None` for a Label that isn't a system label.
    pub role: Option<LabelRole>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Message {
    pub id: Uuid,
    pub thread_id: Uuid,
    pub version: i64,
    /// The content hash of its raw message.
    pub raw: String,
    /// The raw message's size, in bytes.
    pub size: i64,
    pub received_at: String,
    /// Its `Date` header, if it had a readable one.
    pub date: Option<String>,
    pub from: Vec<Person>,
    pub to: Vec<Person>,
    pub cc: Vec<Person>,
    pub reply_to: Vec<Person>,
    pub subject: String,
    /// Its `Message-ID` header.
    pub message_id: Option<String>,
    pub snippet: String,
    pub attachments: Vec<Attachment>,
    /// The IDs of the Labels it carries.
    pub labels: Vec<Uuid>,
    pub flags: Vec<Flag>,
}

/// `GET /v1/mailboxes/{id}/labels`: every Label, and the version a first
/// sync starts its changes from (section 5).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Labels {
    pub labels: Vec<Label>,
    pub version: i64,
}

/// `GET /v1/mailboxes/{id}/messages`: a page of Messages, newest first
/// (section 5).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Messages {
    pub messages: Vec<Message>,
    /// `None` on the last page.
    pub next_cursor: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DeletedKind {
    Message,
    Label,
}

/// A deletion marker: something removed from a Mailbox, and the version at
/// which it went.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Deleted {
    pub kind: DeletedKind,
    pub id: Uuid,
    pub version: i64,
}

/// `GET /v1/mailboxes/{id}/changes`: one page of what changed since a version
/// (section 4).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Changes {
    pub labels: Vec<Label>,
    pub messages: Vec<Message>,
    pub deleted: Vec<Deleted>,
    /// `None` on the last page.
    pub next_cursor: Option<String>,
    /// The version the Device has reached, on the last page only.
    pub version: Option<i64>,
}
