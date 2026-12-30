//! Sync and API types shared by the engine and the server
//! (docs/specs/sync-protocol.md). Plain data, no I/O.
//!
//! Times are RFC 3339 strings in UTC, such as `"2026-12-02T09:14:07Z"`, and
//! versions are whole numbers below 2⁵³.

mod label;

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub use label::{
    LabelNameRefusal, MailboxRoles, change_labels_of, free_label_name, is_meant_for,
    is_to_be_deleted, kept_label_name, label_name_key, rename_labels,
};

/// `GET /v1/me`: what the User can open (section 3).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Me {
    pub user: UserSummary,
    /// The history every Mailbox's version belongs to (section 4).
    pub history: Uuid,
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
    /// What people see beside the Address on mail from it. `None` until somebody gives it one, and
    /// from a server from before it was sent.
    #[serde(default)]
    pub name: Option<String>,
    /// Every Address whose mail comes to it, the primary one first. Empty from a server from before
    /// it was sent.
    #[serde(default)]
    pub addresses: Vec<String>,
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
    Archive,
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
    /// Whether it is a draft whose message went already, so that sending it needs a yes. `false`
    /// once somebody has said so. `None` from a server from before this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub was_sent: Option<bool>,
}

/// `GET /v1/mailboxes/{id}/labels`: every Label, and the version a first
/// sync starts its changes from (section 5).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Labels {
    pub labels: Vec<Label>,
    pub version: i64,
    /// The history the version belongs to (section 4).
    pub history: Uuid,
}

/// `GET /v1/mailboxes/{id}/messages`: a page of Messages, newest first
/// (section 5).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Messages {
    pub messages: Vec<Message>,
    /// `None` on the last page.
    pub next_cursor: Option<String>,
    /// The history the page was read in (section 5).
    pub history: Uuid,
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

/// A token pair, from every sign-in and refresh (section 2). Its `Debug`
/// hides the tokens, so a pair can't reach a log by accident.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenPair {
    pub device_id: Uuid,
    pub access_token: String,
    pub access_expires_at: String,
    pub refresh_token: String,
    pub refresh_expires_at: String,
}

impl std::fmt::Debug for TokenPair {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TokenPair")
            .field("device_id", &self.device_id)
            .field("access_expires_at", &self.access_expires_at)
            .field("refresh_expires_at", &self.refresh_expires_at)
            .finish_non_exhaustive()
    }
}

/// The kind of app a Device is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Platform {
    Mac,
    Ios,
}

/// The Device a sign-in creates, as the app describes it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewDevice {
    /// Shown on the website's list of Devices.
    pub name: String,
    pub platform: Platform,
}

/// `POST /v1/auth/passkey/begin`: the challenge to sign.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PasskeyOptions {
    pub challenge_id: Uuid,
    pub public_key: PublicKeyOptions,
}

/// The WebAuthn request options the passkey sheet needs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublicKeyOptions {
    pub challenge: String,
    pub rp_id: String,
    pub timeout_ms: u32,
    pub user_verification: String,
}

/// A WebAuthn assertion, each field base64url without padding.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Assertion {
    pub id: String,
    pub client_data_json: String,
    pub authenticator_data: String,
    pub signature: String,
    pub user_handle: String,
}

/// `POST /v1/auth/passkey/finish`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PasskeySignIn {
    pub challenge_id: Uuid,
    pub credential: Assertion,
    pub device: NewDevice,
}

/// `POST /v1/auth/password`. Its `Debug` hides the address and password.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PasswordSignIn {
    pub sign_in_address: String,
    pub password: String,
    pub device: NewDevice,
}

impl std::fmt::Debug for PasswordSignIn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PasswordSignIn")
            .field("device", &self.device)
            .finish_non_exhaustive()
    }
}

/// `POST /v1/auth/refresh`. Its `Debug` hides the token.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Refresh {
    pub refresh_token: String,
    /// The history in the Device's last `/v1/me`, or `None` if it has had
    /// none. An app from before M2 leaves it out.
    pub history: Option<Uuid>,
}

impl std::fmt::Debug for Refresh {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Refresh").finish_non_exhaustive()
    }
}

/// The most Actions one batch holds (section 9).
pub const MAX_ACTIONS: usize = 100;

/// The most Messages one Action names (section 9).
pub const MAX_ACTION_MESSAGES: usize = 1000;

/// The largest raw message a Device may upload, in bytes: 25 MB (section 7). Many providers refuse
/// more.
pub const MAX_RAW_BYTES: usize = 25 * 1024 * 1024;

/// How many days the server remembers an Action's result, and the longest the
/// engine keeps one to send (section 9). Were the engine's longer, an Action
/// sent again could be applied twice.
pub const ACTION_DAYS: u16 = 90;

/// `POST /v1/mailboxes/{id}/actions`: a batch from the outbox, in order
/// (section 9).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Actions {
    /// The history the Device believes the server is in. In another one, the
    /// server refuses the batch.
    pub history: Uuid,
    pub actions: Vec<Action>,
    /// Whether the Device takes the results of only the first of them, when the server fails part
    /// way. An engine from before that takes such an answer for a bug.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub some_results: bool,
}

/// Something a User did to mail on a Device. Its ID, which the Device
/// creates, is also its idempotency key.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Action {
    pub id: Uuid,
    #[serde(flatten)]
    pub change: Change,
}

/// What an Action does. Applying it depends only on the state it is applied to.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Change {
    /// Adds and removes Labels, by ID, on each Message. A Label in both lists is removed.
    ChangeLabels {
        message_ids: Vec<Uuid>,
        add: Vec<Uuid>,
        remove: Vec<Uuid>,
        /// The `raw` that each draft among them had for the person who chose this. One with another
        /// by now, or that has been sent, is passed over ([`is_meant_for`]). An app from before
        /// this leaves it out.
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        drafts: BTreeMap<Uuid, String>,
    },
    /// Sets and clears Flags on each Message. A Flag in both lists is
    /// cleared.
    ChangeFlags {
        message_ids: Vec<Uuid>,
        add: Vec<Flag>,
        remove: Vec<Flag>,
    },
    /// Removes Messages for good, but for any that isn't in Trash by the time this is applied
    /// ([`is_to_be_deleted`]).
    DeleteForever {
        message_ids: Vec<Uuid>,
        /// The `raw` that each draft among them had for the person who chose this. A draft that has
        /// another by now, or that isn't here, stays.
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        drafts: BTreeMap<Uuid, String>,
    },
    /// Makes a Label, with the ID the Device chose.
    CreateLabel { label_id: Uuid, name: String },
    /// Renames a Label and those that the Device showed nested under it, all or none. Any other
    /// stays where it is, whatever its name.
    RenameLabel {
        label_id: Uuid,
        name: String,
        nested: Vec<NewName>,
    },
    /// Takes the Label off every Message, and removes it.
    DeleteLabel { label_id: Uuid },
    /// Makes a draft, or puts a new raw message in the place of the one it has. The raw message
    /// must be uploaded already.
    SaveDraft {
        /// The draft's ID, which the Device chose.
        message_id: Uuid,
        /// The `raw` of the draft that this was written from, or `None` for a new one.
        base_raw: Option<String>,
        /// The content hash of the raw message to keep.
        raw: String,
        /// Whether the Device has the draft as one whose message went already. The server goes by
        /// it only for a draft that it knows nothing of, as after a restore.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        was_sent: bool,
        /// Whether the person has agreed that this goes though its message went already. From then
        /// on no Device asks.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        may_repeat: bool,
    },
    /// Sends a draft. It becomes the sent Message: it loses Drafts and gains Sent.
    Send {
        /// The draft, which must be saved already.
        message_id: Uuid,
        /// The `raw` it must still have, which is the whole message to send.
        raw: String,
        /// The Message this replies to, which gains Answered.
        answers: Option<Uuid>,
        /// The history the Device was in when it first tried this send, on every retry.
        first_tried_in: Uuid,
        /// Whether the person has agreed that this goes though its message went already. With
        /// `false`, such a draft is refused. An app from before this leaves it out, and isn't
        /// refused, since it would have no way to ask.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        may_repeat: Option<bool>,
    },
}

impl Change {
    /// The Messages it names. Deleting a Label names none, whatever carries it.
    pub fn message_ids(&self) -> &[Uuid] {
        match self {
            Change::ChangeLabels { message_ids, .. }
            | Change::ChangeFlags { message_ids, .. }
            | Change::DeleteForever { message_ids, .. } => message_ids,
            Change::SaveDraft { message_id, .. } | Change::Send { message_id, .. } => {
                std::slice::from_ref(message_id)
            }
            Change::CreateLabel { .. }
            | Change::RenameLabel { .. }
            | Change::DeleteLabel { .. } => &[],
        }
    }
}

/// A Label's new name.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewName {
    pub label_id: Uuid,
    pub name: String,
}

/// What became of each Action in a batch, in the same order. If the server failed part way, only
/// those before that are here, and the Device sends the rest again.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionResults {
    pub results: Vec<ActionResult>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionResult {
    /// The Action's ID.
    pub id: Uuid,
    #[serde(flatten)]
    pub outcome: ActionOutcome,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "lowercase")]
pub enum ActionOutcome {
    /// The Mailbox's version once it was applied.
    Applied {
        version: i64,
        /// Where a `save_draft` was kept, or a `send` from before a restore, if not in the draft
        /// it names.
        #[serde(flatten)]
        saved: Option<SavedAs>,
    },
    /// The server had seen this ID before, and gave this result then.
    Duplicate { original: Box<ActionResult> },
    /// It changed nothing, and never will under this ID.
    Rejected { problem: Problem },
}

/// A save kept as a draft of its own, so that neither its text nor what it would have replaced is
/// lost.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedAs {
    /// The draft that holds it.
    pub saved_as: Uuid,
    pub saved_because: SavedBecause,
}

/// Why a save couldn't go in the draft it names.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SavedBecause {
    /// It isn't as it was when this was written: another Device has saved it since.
    Changed,
    /// It is gone, or is no draft any more.
    Deleted,
    Sent,
}

/// Where every problem type lives; the part after it names the problem.
pub const PROBLEM_PREFIX: &str = "https://posthouse.email/problems/";

/// An error, as a problem document (RFC 9457, section 10).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Problem {
    /// Such as `https://posthouse.email/problems/changes-expired`, or
    /// `about:blank` for the server's own errors.
    #[serde(rename = "type")]
    pub kind: String,
    pub title: String,
    pub status: u16,
    /// For people and logs; often left out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// With `label-name-taken`, the person's Label that has the name; left out for a System label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label_id: Option<Uuid>,
    /// With `suppressed-address`, the recipients that are why, as the message has them.
    #[serde(default, skip_serializing_if = "Addresses::is_empty")]
    pub addresses: Addresses,
    /// With `daily-limit`, the earliest it could be sent, in Unix seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_at: Option<i64>,
    /// With `repeat-not-agreed`, the Mailbox's version as that was so.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<i64>,
}

/// Addresses that people are to be shown. Its `Debug` says only how many, so they can't reach a log
/// by accident.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Addresses(pub Vec<String>);

impl Addresses {
    pub const NONE: Self = Self(Vec::new());

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl std::fmt::Debug for Addresses {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Addresses({})", self.0.len())
    }
}

impl Problem {
    /// The part of the type after [`PROBLEM_PREFIX`], such as
    /// `changes-expired`.
    pub fn name(&self) -> Option<&str> {
        self.kind.strip_prefix(PROBLEM_PREFIX)
    }
}
