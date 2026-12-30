//! The records and enums that cross to Swift, and their conversions from
//! and to the engine's own types.
//!
//! IDs cross as Foundation's `UUID`, which a custom type maps to `Uuid`
//! through its string, so the app can't send one that won't parse. Times
//! cross as UniFFI's timestamp, a Swift `Date`: the engine's own
//! `SystemTime`s as they are, and the protocol's RFC 3339 times, such as a
//! Row's `received_at`, parsed. A token pair's expiry times stay strings:
//! the app only keeps the pair and hands it back.

use std::time::{Duration, SystemTime};

use posthouse_engine::auth as engine_auth;
use posthouse_engine::bodies as engine_bodies;
use posthouse_engine::engine as eng;
use posthouse_engine::log as engine_log;
use posthouse_engine::lost_changes as engine_lost;
use posthouse_engine::store as engine_store;
use posthouse_protocol as protocol;
use uuid::Uuid;

/// What a call can fail with.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error, uniffi::Error)]
pub enum EngineError {
    #[error("the server can't be reached, or is busy")]
    Offline,
    /// Signed out, or a sign-in that was refused.
    #[error("signed out")]
    SignedOut,
    #[error("this app version is no longer supported")]
    UpgradeRequired,
    #[error("not found")]
    NotFound,
    /// A sign-in refused for now, after too many tries.
    #[error("too many tries; try again later")]
    TryLater { retry_at: SystemTime },
    /// The store is a newer engine's, so the app must be updated to open it.
    /// Nothing in the data directory has changed.
    #[error("a newer version of the app made the store")]
    StoreTooNew,
    /// There is a store, but it isn't known to be the User's who signed in:
    /// it can't be read, or is another's. Nothing was deleted.
    #[error("the store isn't known to be this User's")]
    StoreNotConfirmed,
    /// A Label can't have that name, or can't change. Nothing has.
    #[error("the Label was refused")]
    LabelRefused { refusal: LabelRefusal },
    /// The draft would be larger than the server takes. It is kept here.
    #[error("the draft is too large to save")]
    DraftTooLarge,
    /// The draft holds more than plain text, files and what it quotes, such as other HTML, which
    /// this version would lose.
    #[error("this version can't edit the draft")]
    DraftNotPlain,
    /// The draft waits to be sent, so it can't be written on.
    #[error("the draft is being sent")]
    DraftSending,
    /// The draft can't be sent as it is. Nothing has changed.
    #[error("the draft can't be sent as it is")]
    SendRefused { refusal: SendRefusal },
    /// The file wasn't attached, and the draft is as it was.
    #[error("the file can't be attached")]
    FileRefused { refusal: FileRefusal },
    /// This Device has no room for a download.
    #[error("there is no room on this Device")]
    DiskFull,
    /// `cancel_attachment` or `cancel_beginning` was called.
    #[error("cancelled")]
    Cancelled,
    #[error("a bug: {reason}")]
    Bug { reason: String },
}

impl From<eng::EngineError> for EngineError {
    fn from(error: eng::EngineError) -> EngineError {
        match error {
            eng::EngineError::Offline => EngineError::Offline,
            eng::EngineError::SignedOut => EngineError::SignedOut,
            eng::EngineError::UpgradeRequired => EngineError::UpgradeRequired,
            eng::EngineError::NotFound => EngineError::NotFound,
            eng::EngineError::TryLater { retry_at } => EngineError::TryLater { retry_at },
            eng::EngineError::StoreTooNew => EngineError::StoreTooNew,
            eng::EngineError::StoreNotConfirmed => EngineError::StoreNotConfirmed,
            eng::EngineError::LabelRefused(refusal) => EngineError::LabelRefused {
                refusal: refusal.into(),
            },
            eng::EngineError::DraftTooLarge => EngineError::DraftTooLarge,
            eng::EngineError::DraftNotPlain => EngineError::DraftNotPlain,
            eng::EngineError::DraftSending => EngineError::DraftSending,
            eng::EngineError::SendRefused(refusal) => EngineError::SendRefused {
                refusal: refusal.into(),
            },
            eng::EngineError::FileRefused(refusal) => EngineError::FileRefused {
                refusal: refusal.into(),
            },
            eng::EngineError::DiskFull => EngineError::DiskFull,
            eng::EngineError::Cancelled => EngineError::Cancelled,
            eng::EngineError::Bug { reason } => EngineError::Bug { reason },
        }
    }
}

impl From<engine_store::Error> for EngineError {
    fn from(error: engine_store::Error) -> EngineError {
        eng::EngineError::from(error).into()
    }
}

// Swift's side, `UUID`, is set in uniffi.toml. Swift sends `uuidString`,
// in upper case, which parses as well as the engine's lower case.
uniffi::custom_type!(Uuid, String, {
    remote,
    lower: |id| id.to_string(),
    try_lift: |text| Ok(Uuid::parse_str(&text)?),
});

/// A time the server sent, as the store keeps it: RFC 3339, in UTC.
fn time(text: &str) -> Result<SystemTime, EngineError> {
    read_time(text).ok_or_else(|| EngineError::Bug {
        reason: "the store holds a time it can't read".into(),
    })
}

/// `humantime` reads no year before 1970, so an earlier one is read 400
/// years on, which the calendar repeats exactly, and moved back.
fn read_time(text: &str) -> Option<SystemTime> {
    const CYCLE: Duration = Duration::from_secs(146_097 * 86_400);
    let year = text
        .get(..4)
        .filter(|y| y.bytes().all(|b| b.is_ascii_digit()))?;
    let year: u16 = year.parse().ok()?;
    if year >= 1970 {
        return humantime::parse_rfc3339(text).ok();
    }
    let later = format!("{}{}", year + 400, text.get(4..)?);
    humantime::parse_rfc3339(&later).ok()?.checked_sub(CYCLE)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum Platform {
    Mac,
    Ios,
}

impl From<Platform> for protocol::Platform {
    fn from(platform: Platform) -> protocol::Platform {
        match platform {
            Platform::Mac => protocol::Platform::Mac,
            Platform::Ios => protocol::Platform::Ios,
        }
    }
}

/// The app's version, sent with every request as `Posthouse-App`.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct AppVersion {
    pub platform: Platform,
    /// Such as `1.4.0`.
    pub version: String,
    /// Such as `212`.
    pub build: String,
}

impl From<AppVersion> for posthouse_engine::sync::AppVersion {
    fn from(app: AppVersion) -> Self {
        Self {
            platform: app.platform.into(),
            version: app.version,
            build: app.build,
        }
    }
}

/// Where the engine keeps its data and which server it syncs with.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct EngineConfig {
    /// The engine's own directory. It is deleted on sign-out.
    pub data_dir: String,
    /// Such as `https://posthouse.email`.
    pub server_url: String,
    pub app: AppVersion,
    /// The User who has just signed in, and the server's History, as
    /// `Auth.kept_store` named them. A store that isn't known to be theirs
    /// fails with `StoreNotConfirmed`; any other is told both. `None` at
    /// launch, when the tokens were kept with the store.
    pub signed_in: Option<SignedIn>,
}

/// The User who has just signed in, and the History the server was in.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Record)]
pub struct SignedIn {
    pub user_id: Uuid,
    pub history: Uuid,
}

impl From<SignedIn> for engine_store::LastMe {
    fn from(SignedIn { user_id, history }: SignedIn) -> Self {
        Self { user_id, history }
    }
}

impl From<engine_store::LastMe> for SignedIn {
    fn from(engine_store::LastMe { user_id, history }: engine_store::LastMe) -> Self {
        Self { user_id, history }
    }
}

impl From<EngineConfig> for eng::EngineConfig {
    fn from(config: EngineConfig) -> Self {
        Self {
            data_dir: config.data_dir.into(),
            server_url: config.server_url,
            app: config.app.into(),
            signed_in: config.signed_in.map(Into::into),
        }
    }
}

/// The tokens a sign-in returns, which the app keeps in the Keychain.
#[derive(Clone, PartialEq, Eq, uniffi::Record)]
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
            .finish_non_exhaustive()
    }
}

impl From<protocol::TokenPair> for TokenPair {
    fn from(pair: protocol::TokenPair) -> TokenPair {
        TokenPair {
            device_id: pair.device_id,
            access_token: pair.access_token,
            access_expires_at: pair.access_expires_at,
            refresh_token: pair.refresh_token,
            refresh_expires_at: pair.refresh_expires_at,
        }
    }
}

impl From<TokenPair> for protocol::TokenPair {
    fn from(pair: TokenPair) -> Self {
        Self {
            device_id: pair.device_id,
            access_token: pair.access_token,
            access_expires_at: pair.access_expires_at,
            refresh_token: pair.refresh_token,
            refresh_expires_at: pair.refresh_expires_at,
        }
    }
}

/// The Device a sign-in creates, as the app describes it.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct NewDevice {
    /// Shown on the website's list of Devices.
    pub name: String,
    pub platform: Platform,
}

impl From<NewDevice> for protocol::NewDevice {
    fn from(device: NewDevice) -> Self {
        Self {
            name: device.name,
            platform: device.platform.into(),
        }
    }
}

/// The WebAuthn request options the system's passkey sheet needs.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct PasskeyOptions {
    pub challenge_id: Uuid,
    pub challenge: String,
    pub rp_id: String,
    pub timeout_ms: u32,
    pub user_verification: String,
}

impl From<protocol::PasskeyOptions> for PasskeyOptions {
    fn from(options: protocol::PasskeyOptions) -> PasskeyOptions {
        PasskeyOptions {
            challenge_id: options.challenge_id,
            challenge: options.public_key.challenge,
            rp_id: options.public_key.rp_id,
            timeout_ms: options.public_key.timeout_ms,
            user_verification: options.public_key.user_verification,
        }
    }
}

/// A WebAuthn assertion, each field base64url without padding.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct Assertion {
    pub id: String,
    pub client_data_json: String,
    pub authenticator_data: String,
    pub signature: String,
    pub user_handle: String,
}

impl From<Assertion> for protocol::Assertion {
    fn from(a: Assertion) -> Self {
        Self {
            id: a.id,
            client_data_json: a.client_data_json,
            authenticator_data: a.authenticator_data,
            signature: a.signature,
            user_handle: a.user_handle,
        }
    }
}

/// A Mailbox the store holds.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct Mailbox {
    pub id: Uuid,
    pub workspace_id: Uuid,
    /// `None` while the Mailbox has no primary address.
    pub primary_address: Option<String>,
    pub version: i64,
}

impl From<protocol::MailboxSummary> for Mailbox {
    fn from(m: protocol::MailboxSummary) -> Mailbox {
        Mailbox {
            id: m.id,
            workspace_id: m.workspace_id,
            primary_address: m.primary_address,
            version: m.version,
        }
    }
}

/// What a system Label is, whatever its name or language.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum LabelRole {
    Inbox,
    Archive,
    Sent,
    Drafts,
    Junk,
    Trash,
}

impl From<protocol::LabelRole> for LabelRole {
    fn from(role: protocol::LabelRole) -> LabelRole {
        match role {
            protocol::LabelRole::Inbox => LabelRole::Inbox,
            protocol::LabelRole::Archive => LabelRole::Archive,
            protocol::LabelRole::Sent => LabelRole::Sent,
            protocol::LabelRole::Drafts => LabelRole::Drafts,
            protocol::LabelRole::Junk => LabelRole::Junk,
            protocol::LabelRole::Trash => LabelRole::Trash,
        }
    }
}

/// A Label, named `MailLabel` so it doesn't clash with SwiftUI's `Label`.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MailLabel {
    pub id: Uuid,
    pub version: i64,
    /// `/` nests one Label under another.
    pub name: String,
    /// `None` for a Label that isn't a system Label.
    pub role: Option<LabelRole>,
}

impl From<protocol::Label> for MailLabel {
    fn from(l: protocol::Label) -> MailLabel {
        MailLabel {
            id: l.id,
            version: l.version,
            name: l.name,
            role: l.role.map(Into::into),
        }
    }
}

/// Why a Label can't have a name, or can't change at all.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum LabelRefusal {
    /// Nothing is left of the name without its spaces and slashes.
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
    /// More are nested under the Label than can be renamed with it.
    TooManyNested,
}

impl From<engine_store::LabelRefusal> for LabelRefusal {
    fn from(refusal: engine_store::LabelRefusal) -> LabelRefusal {
        match refusal {
            engine_store::LabelRefusal::Empty => LabelRefusal::Empty,
            engine_store::LabelRefusal::TooLong => LabelRefusal::TooLong,
            engine_store::LabelRefusal::Taken { name } => LabelRefusal::Taken { name },
            engine_store::LabelRefusal::System => LabelRefusal::System,
            engine_store::LabelRefusal::Gone => LabelRefusal::Gone,
            engine_store::LabelRefusal::TooManyNested => LabelRefusal::TooManyNested,
        }
    }
}

/// A View: one Label of one Mailbox, as the app lists it. Named
/// `MailView` so it doesn't clash with SwiftUI's `View`.
#[derive(Clone, Debug, PartialEq, Eq, Hash, uniffi::Record)]
pub struct MailView {
    pub mailbox_id: Uuid,
    pub label_id: Uuid,
}

impl From<engine_store::View> for MailView {
    fn from(v: engine_store::View) -> MailView {
        MailView {
            mailbox_id: v.mailbox_id,
            label_id: v.label_id,
        }
    }
}

impl From<MailView> for engine_store::View {
    fn from(v: MailView) -> Self {
        Self {
            mailbox_id: v.mailbox_id,
            label_id: v.label_id,
        }
    }
}

/// Someone named in a Message's address fields.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct Person {
    pub name: Option<String>,
    pub address: String,
}

impl From<protocol::Person> for Person {
    fn from(p: protocol::Person) -> Person {
        Person {
            name: p.name,
            address: p.address,
        }
    }
}

fn people(people: Vec<protocol::Person>) -> Vec<Person> {
    people.into_iter().map(Into::into).collect()
}

/// A Thread as a View lists it. In the Trash View it describes the Thread's Messages in Trash, and
/// in any other the rest: "its Messages" below.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct Row {
    pub thread_id: Uuid,
    /// What the View sorts by: the newest `received_at` among the Messages
    /// carrying its Label.
    pub sorted_at: SystemTime,
    /// The newest Message's `received_at`.
    pub received_at: SystemTime,
    pub subject: String,
    pub snippet: String,
    /// Everyone in `from`, `to` and `cc` of its Messages, each address once.
    pub people: Vec<Person>,
    pub message_count: i64,
    /// Whether any of its Messages lacks the Read Flag.
    pub unread: bool,
    /// Whether any of its Messages is Starred.
    pub starred: bool,
    /// Whether any of its Messages waits to be sent.
    #[uniffi(default = false)]
    pub is_sending: bool,
    /// Whether any of its Messages has an attachment.
    #[uniffi(default = false)]
    pub has_attachments: bool,
}

impl TryFrom<engine_store::Row> for Row {
    type Error = EngineError;

    fn try_from(r: engine_store::Row) -> Result<Row, EngineError> {
        Ok(Row {
            thread_id: r.thread_id,
            sorted_at: time(&r.sorted_at)?,
            received_at: time(&r.received_at)?,
            subject: r.subject,
            snippet: r.snippet,
            people: people(r.people),
            message_count: r.message_count,
            unread: r.unread,
            starred: r.starred,
            is_sending: r.is_sending,
            has_attachments: r.has_attachments,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum Flag {
    Read,
    Starred,
    Answered,
}

impl From<protocol::Flag> for Flag {
    fn from(flag: protocol::Flag) -> Flag {
        match flag {
            protocol::Flag::Read => Flag::Read,
            protocol::Flag::Starred => Flag::Starred,
            protocol::Flag::Answered => Flag::Answered,
        }
    }
}

impl From<Flag> for protocol::Flag {
    fn from(flag: Flag) -> protocol::Flag {
        match flag {
            Flag::Read => protocol::Flag::Read,
            Flag::Starred => protocol::Flag::Starred,
            Flag::Answered => protocol::Flag::Answered,
        }
    }
}

/// Labels, by ID, to add to and remove from some Messages.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct LabelChange {
    pub message_ids: Vec<Uuid>,
    pub add: Vec<Uuid>,
    pub remove: Vec<Uuid>,
}

impl From<engine_store::LabelChange> for LabelChange {
    fn from(change: engine_store::LabelChange) -> LabelChange {
        LabelChange {
            message_ids: change.message_ids,
            add: change.add,
            remove: change.remove,
        }
    }
}

impl From<LabelChange> for engine_store::LabelChange {
    fn from(change: LabelChange) -> Self {
        Self {
            message_ids: change.message_ids,
            add: change.add,
            remove: change.remove,
        }
    }
}

/// A Message to delete for good, as the person saw it when they were asked.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct UnwantedMessage {
    pub message_id: Uuid,
    /// The `raw` it had, if it was a draft.
    pub draft: Option<String>,
}

impl From<UnwantedMessage> for engine_store::Unwanted {
    fn from(unwanted: UnwantedMessage) -> Self {
        Self {
            message_id: unwanted.message_id,
            draft: unwanted.draft,
        }
    }
}

/// What a change of Labels did, for an undo.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct LabelsDone {
    /// What it did to the Messages it altered, whose opposite is an undo.
    pub changes: Vec<LabelChange>,
    /// What an undo or a redo of it names it by. `None` if it altered nothing.
    pub at: Option<i64>,
}

impl From<engine_store::LabelsDone> for LabelsDone {
    fn from(done: engine_store::LabelsDone) -> LabelsDone {
        LabelsDone {
            changes: done.changes.into_iter().map(Into::into).collect(),
            at: done.at.map(Into::into),
        }
    }
}

/// What setting or clearing a Flag did, for an undo.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct FlagDone {
    /// Those that didn't show it so already.
    pub message_ids: Vec<Uuid>,
    /// What an undo or a redo of it names it by. `None` if it altered nothing.
    pub at: Option<i64>,
}

impl From<engine_store::FlagDone> for FlagDone {
    fn from(done: engine_store::FlagDone) -> FlagDone {
        FlagDone {
            message_ids: done.message_ids,
            at: done.at.map(Into::into),
        }
    }
}

/// An Action the outbox gave up, whose effect has gone.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct DroppedAction {
    /// Which one, for `forget_dropped_actions`.
    pub position: i64,
    /// The Flags it set and cleared, and on how many Messages.
    pub add: Vec<Flag>,
    pub remove: Vec<Flag>,
    /// The Labels it added and removed, but for any that had gone.
    pub add_labels: Vec<MailLabel>,
    pub remove_labels: Vec<MailLabel>,
    /// What it did to a Label itself, if that is what it was for.
    pub label_change: Option<DroppedLabelChange>,
    pub message_count: u32,
    /// The subject of the first of them, if the store held it.
    pub subject: Option<String>,
    /// Whether it was a save of a draft. What was typed is still here, and is saved again when it
    /// next changes, or the app next opens.
    pub saves_draft: bool,
    /// Whether it was to delete them for good.
    #[uniffi(default = false)]
    pub deletes_forever: bool,
    pub reason: DropReason,
    /// What became of a message that wasn't sent, if it was to send one.
    #[uniffi(default = None)]
    pub unsent: Option<Unsent>,
    /// Whose mail it was for. `None` for one from an engine that didn't note it.
    #[uniffi(default = None)]
    pub mailbox_id: Option<Uuid>,
}

/// A message that wasn't sent.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct Unsent {
    pub why: UnsentReason,
    /// The draft that has its text now, for its window to be opened again. `None` if that has gone
    /// since.
    pub draft: Option<StrandedDraft>,
}

/// Why a message wasn't sent.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum UnsentReason {
    /// Another Device had sent the draft.
    AlreadySent,
    /// Another Device had changed or deleted the draft.
    DraftChanged,
    /// Another Device had moved the draft to Trash.
    DraftInTrash,
    /// Its message went already, which this Device had yet to hear, so nobody was asked whether it
    /// goes a second time. Sending the draft asks now.
    RepeatNotAgreed,
    /// The Workspace may not send.
    SendingNotAllowed,
    /// The address it is from doesn't belong to its Mailbox.
    FromNotAllowed,
    /// We are looking at the Domain it is from, and it may not send meanwhile.
    DomainInReview,
    /// We looked at the Domain it is from, and decided that it may not send.
    DomainRefused,
    /// The Domain it is from isn't set up to send.
    DomainNotReady,
    NoRecipients,
    /// Somebody it is to has no address, or not one that mail can be sent to.
    BadRecipients,
    TooManyRecipients,
    /// These of its recipients, as it has them, are addresses that our own mail server reported
    /// don't exist.
    SuppressedAddresses {
        addresses: Vec<String>,
    },
    /// It would take the Workspace past the recipients that it may send to in a day. It may go from
    /// `retry_at` at the soonest, or never if that is `None`, since it is to too many by itself.
    DailyLimit {
        retry_at: Option<SystemTime>,
    },
    TooLarge,
    /// The User can't open its Mailbox any more.
    MailboxGone,
    /// It waited over 90 days. It may have been sent all the same, if an answer was lost.
    TooOld,
    /// For another reason, which the server gives for people.
    Other {
        title: String,
    },
}

impl From<&engine_store::DropReason> for UnsentReason {
    fn from(reason: &engine_store::DropReason) -> UnsentReason {
        let problem = match reason {
            engine_store::DropReason::Rejected(problem) => problem,
            engine_store::DropReason::MailboxGone => return UnsentReason::MailboxGone,
            engine_store::DropReason::TooOld => return UnsentReason::TooOld,
            engine_store::DropReason::SentElsewhere => return UnsentReason::AlreadySent,
            engine_store::DropReason::DeletedElsewhere => return UnsentReason::DraftChanged,
        };
        match problem.name() {
            Some("already-sent") => UnsentReason::AlreadySent,
            Some("draft-changed") => UnsentReason::DraftChanged,
            Some("draft-in-trash") => UnsentReason::DraftInTrash,
            Some("repeat-not-agreed") => UnsentReason::RepeatNotAgreed,
            Some("sending-not-allowed") => UnsentReason::SendingNotAllowed,
            Some("from-not-allowed") => UnsentReason::FromNotAllowed,
            Some("domain-in-review") => UnsentReason::DomainInReview,
            Some("domain-refused") => UnsentReason::DomainRefused,
            Some("domain-not-ready") => UnsentReason::DomainNotReady,
            Some("no-recipients") => UnsentReason::NoRecipients,
            Some("bad-recipients") => UnsentReason::BadRecipients,
            Some("too-many-recipients") => UnsentReason::TooManyRecipients,
            Some("suppressed-address") if !problem.addresses.is_empty() => {
                UnsentReason::SuppressedAddresses {
                    addresses: problem.addresses.0.clone(),
                }
            }
            // One that an app from before `retry_at` kept has none, and only its title to tell.
            Some("daily-limit") if problem.retry_at.is_some() => UnsentReason::DailyLimit {
                // One before 1970 has passed, which is all that matters of it.
                retry_at: problem.retry_at.map(|seconds| {
                    SystemTime::UNIX_EPOCH + Duration::from_secs(seconds.max(0).unsigned_abs())
                }),
            },
            Some("too-many-for-any-day") => UnsentReason::DailyLimit { retry_at: None },
            Some("too-large") => UnsentReason::TooLarge,
            // `bad-message` too, which only a bug here brings.
            _ => UnsentReason::Other {
                title: problem.title.clone(),
            },
        }
    }
}

/// Why a draft can't be sent as it is, found on this Device.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum SendRefusal {
    /// There is nobody in To, Cc or Bcc.
    NobodyNamed,
    /// This isn't an address, or not one that mail can be sent to: as it was typed, and where.
    BadRecipient { field: RecipientField, text: String },
    /// It names this many people, and one message may be sent to 1,000.
    TooManyRecipients { count: u32 },
    /// It is larger than the server takes.
    TooLarge,
    /// It is in Trash.
    InTrash,
    /// Its message went already, perhaps from another Device. The person is to be asked whether it
    /// goes a second time.
    AlreadySent,
}

impl From<engine_store::SendRefusal> for SendRefusal {
    fn from(refusal: engine_store::SendRefusal) -> SendRefusal {
        match refusal {
            engine_store::SendRefusal::NobodyNamed => SendRefusal::NobodyNamed,
            engine_store::SendRefusal::BadRecipient { field, text } => SendRefusal::BadRecipient {
                field: field.into(),
                text,
            },
            engine_store::SendRefusal::TooManyRecipients { count } => {
                SendRefusal::TooManyRecipients {
                    count: u32::try_from(count).unwrap_or(u32::MAX),
                }
            }
            engine_store::SendRefusal::TooLarge => SendRefusal::TooLarge,
            engine_store::SendRefusal::InTrash => SendRefusal::InTrash,
            engine_store::SendRefusal::AlreadySent => SendRefusal::AlreadySent,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum RecipientField {
    To,
    Cc,
    Bcc,
}

impl From<engine_store::RecipientField> for RecipientField {
    fn from(field: engine_store::RecipientField) -> RecipientField {
        match field {
            engine_store::RecipientField::To => RecipientField::To,
            engine_store::RecipientField::Cc => RecipientField::Cc,
            engine_store::RecipientField::Bcc => RecipientField::Bcc,
        }
    }
}

/// Making, renaming or deleting a Label. A name is `None` if the Label had gone.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum DroppedLabelChange {
    Make { name: String },
    Rename { from: Option<String>, to: String },
    Delete { name: Option<String> },
}

impl From<engine_store::DroppedAction> for DroppedAction {
    fn from(dropped: engine_store::DroppedAction) -> DroppedAction {
        let (mut add, mut remove) = (Vec::new(), Vec::new());
        let (mut add_labels, mut remove_labels) = (Vec::new(), Vec::new());
        let mut label_change = None;
        let saves_draft = matches!(&dropped.change, protocol::Change::SaveDraft { .. });
        let deletes_forever = matches!(&dropped.change, protocol::Change::DeleteForever { .. });
        let message_count = u32::try_from(dropped.change.message_ids().len()).unwrap_or(u32::MAX);
        // The server names the Label that has the name only if this one can give way to it.
        let other_used = matches!(
            &dropped.reason,
            engine_store::DropReason::Rejected(why) if why.label_id.is_some()
        );
        let unsent = matches!(&dropped.change, protocol::Change::Send { .. }).then(|| Unsent {
            why: UnsentReason::from(&dropped.reason),
            draft: dropped
                .mailbox_id
                .zip(dropped.draft)
                .map(|(mailbox_id, draft)| StrandedDraft {
                    mailbox_id,
                    draft: draft.into(),
                }),
        });
        let mut reason = dropped.reason.into();
        let own_name = || dropped.labels.first().map(|label| label.name.clone());
        match dropped.change {
            protocol::Change::SaveDraft { .. }
            | protocol::Change::Send { .. }
            | protocol::Change::DeleteForever { .. } => {}
            protocol::Change::ChangeFlags {
                add: set,
                remove: cleared,
                ..
            } => {
                add = set.into_iter().map(Into::into).collect();
                remove = cleared.into_iter().map(Into::into).collect();
            }
            protocol::Change::CreateLabel { name, .. } => {
                label_change = Some(DroppedLabelChange::Make { name });
                if other_used {
                    reason = DropReason::OtherLabelUsed;
                }
            }
            protocol::Change::RenameLabel { name: to, .. } => {
                let from = own_name();
                label_change = Some(DroppedLabelChange::Rename { from, to });
            }
            protocol::Change::DeleteLabel { .. } => {
                label_change = Some(DroppedLabelChange::Delete { name: own_name() });
            }
            protocol::Change::ChangeLabels {
                remove: taken_off, ..
            } => {
                for label in dropped.labels {
                    let removed = taken_off.contains(&label.id);
                    let list = if removed {
                        &mut remove_labels
                    } else {
                        &mut add_labels
                    };
                    list.push(label.into());
                }
            }
        }
        DroppedAction {
            position: dropped.position,
            add,
            remove,
            add_labels,
            remove_labels,
            label_change,
            message_count,
            subject: dropped.subject,
            saves_draft,
            deletes_forever,
            reason,
            unsent,
            mailbox_id: dropped.mailbox_id,
        }
    }
}

/// Why the outbox gave up an Action.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum DropReason {
    /// The server rejected it, and says why, for people.
    Rejected { title: String },
    /// Another Device had given a Label the name of the one it made. That Label is used in its
    /// place, on the mail this one was put on too.
    OtherLabelUsed,
    /// Its Mailbox was deleted, or this User can't open it any more.
    MailboxGone,
    /// It waited over 90 days, longer than the server remembers Actions.
    TooOld,
}

impl From<engine_store::DropReason> for DropReason {
    fn from(reason: engine_store::DropReason) -> DropReason {
        match reason {
            engine_store::DropReason::Rejected(why) => DropReason::Rejected { title: why.title },
            engine_store::DropReason::MailboxGone => DropReason::MailboxGone,
            engine_store::DropReason::TooOld => DropReason::TooOld,
            engine_store::DropReason::SentElsewhere => DropReason::Rejected {
                title: "The draft had been sent from another device".into(),
            },
            engine_store::DropReason::DeletedElsewhere => DropReason::Rejected {
                title: "The draft had been deleted on another device".into(),
            },
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct Attachment {
    /// The MIME part it is, such as `2` or `1.3`.
    pub part: String,
    pub filename: Option<String>,
    pub content_type: String,
    /// In bytes.
    pub size: i64,
}

impl From<protocol::Attachment> for Attachment {
    fn from(a: protocol::Attachment) -> Attachment {
        Attachment {
            part: a.part,
            filename: a.filename,
            content_type: a.content_type,
            size: a.size,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct Message {
    pub id: Uuid,
    pub thread_id: Uuid,
    pub version: i64,
    /// The content hash of its raw message, which changes each time a draft is saved.
    pub raw: String,
    /// The raw message's size, in bytes.
    pub size: i64,
    pub received_at: SystemTime,
    /// Its `Date` header, if it had a readable one.
    pub date: Option<SystemTime>,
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
    /// Whether it is a draft that waits to be sent.
    #[uniffi(default = false)]
    pub is_sending: bool,
}

impl TryFrom<protocol::Message> for Message {
    type Error = EngineError;

    fn try_from(m: protocol::Message) -> Result<Message, EngineError> {
        Ok(Message {
            id: m.id,
            thread_id: m.thread_id,
            version: m.version,
            raw: m.raw,
            size: m.size,
            received_at: time(&m.received_at)?,
            date: m.date.as_deref().and_then(read_time),
            from: people(m.from),
            to: people(m.to),
            cc: people(m.cc),
            reply_to: people(m.reply_to),
            subject: m.subject,
            message_id: m.message_id,
            snippet: m.snippet,
            attachments: m.attachments.into_iter().map(Into::into).collect(),
            labels: m.labels,
            flags: m.flags.into_iter().map(Into::into).collect(),
            is_sending: false,
        })
    }
}

/// A Message's body, sanitised for the web view.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct Body {
    /// A whole HTML document.
    pub html: String,
    /// Whether the body asked for remote content, loaded or not.
    pub has_remote_content: bool,
}

impl From<engine_bodies::Body> for Body {
    fn from(b: engine_bodies::Body) -> Body {
        Body {
            html: b.html,
            has_remote_content: b.has_remote_content,
        }
    }
}

/// What a person types into a draft. Recipients are people between commas, semicolons or line
/// breaks, finished or not.
#[derive(Clone, Debug, Default, PartialEq, Eq, uniffi::Record)]
pub struct DraftContent {
    pub to: String,
    pub cc: String,
    pub bcc: String,
    pub subject: String,
    pub text: String,
}

impl From<DraftContent> for engine_store::DraftContent {
    fn from(c: DraftContent) -> engine_store::DraftContent {
        engine_store::DraftContent {
            to: c.to,
            cc: c.cc,
            bcc: c.bcc,
            subject: c.subject,
            text: c.text,
        }
    }
}

/// A draft to go on writing.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct OpenDraft {
    /// What to call it by from now on, whatever becomes of its Message.
    pub id: Uuid,
    pub content: DraftContent,
    /// Those attached to it, in order.
    #[uniffi(default = [])]
    pub files: Vec<AttachedFile>,
    /// What it answers or forwards, if it does.
    #[uniffi(default = None)]
    pub quote: Option<Quote>,
    /// The files of what it forwards that it was begun without, each with why. The person is to be
    /// told. Only this Device knows, so there are none for a forward that was begun on another.
    #[uniffi(default = [])]
    pub left_out: Vec<LeftOutFile>,
}

/// A file of the original that a forward was begun without.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct LeftOutFile {
    pub name: String,
    /// In bytes.
    pub size: u64,
    pub why: WhyLeftOut,
}

/// Why a forward was begun without a file of the original.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum WhyLeftOut {
    /// The message would be too large to send with it.
    TooLarge,
    /// As many as a forward begins with came before it.
    TooMany { most: u32 },
}

impl From<engine_store::LeftOut> for LeftOutFile {
    fn from(file: engine_store::LeftOut) -> LeftOutFile {
        LeftOutFile {
            name: file.name,
            size: file.size,
            why: match file.why {
                engine_store::WhyLeftOut::TooLarge => WhyLeftOut::TooLarge,
                engine_store::WhyLeftOut::TooMany => WhyLeftOut::TooMany {
                    most: u32::try_from(eng::MOST_FILES).unwrap_or(u32::MAX),
                },
            },
        }
    }
}

/// Whom a reply goes to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum ReplyTo {
    /// Whoever sent the original.
    Sender,
    /// Everyone else it went to as well.
    Everyone,
}

impl From<ReplyTo> for engine_store::ReplyTo {
    fn from(to: ReplyTo) -> engine_store::ReplyTo {
        match to {
            ReplyTo::Sender => engine_store::ReplyTo::Sender,
            ReplyTo::Everyone => engine_store::ReplyTo::Everyone,
        }
    }
}

/// The original under a reply or a forward, to be shown and never changed.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct Quote {
    /// Such as `On 28 Dec 2026 at 10:04, Grace Hopper <grace@example.org> wrote:`. For a forward it
    /// is several lines: that it is one, then who the original is from, when, its subject and to whom.
    pub attribution: String,
    /// A whole sanitised document to show read-only, without the attribution. Its CSP blocks remote
    /// content. Its own pictures are `data:` URLs, or `posthouse-part:` ones that name the draft:
    /// `part` serves those, given the draft's ID as the Message's.
    pub html: String,
    pub has_remote_content: bool,
    /// Whether some of the original was left out, since the message would be too large to send with
    /// it. The person is to be told. Only this Device knows, so it is false for a draft that
    /// was begun on another.
    pub is_shortened: bool,
}

impl From<engine_store::Quote> for Quote {
    fn from(quote: engine_store::Quote) -> Quote {
        Quote {
            attribution: quote.attribution,
            html: quote.html,
            has_remote_content: quote.has_remote_content,
            is_shortened: quote.is_shortened,
        }
    }
}

/// A file attached to a draft.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct AttachedFile {
    pub id: Uuid,
    pub name: String,
    /// Its MIME type.
    pub content_type: String,
    /// In bytes.
    pub size: u64,
}

impl From<engine_store::AttachedFile> for AttachedFile {
    fn from(file: engine_store::AttachedFile) -> AttachedFile {
        AttachedFile {
            id: file.id,
            name: file.name,
            content_type: file.content_type,
            size: file.size,
        }
    }
}

/// What a file to attach is copied from.
#[derive(Clone, Debug, uniffi::Enum)]
pub enum FileSource {
    Path { path: String },
    Bytes { bytes: Vec<u8> },
}

impl From<FileSource> for engine_store::FileSource {
    fn from(source: FileSource) -> engine_store::FileSource {
        match source {
            FileSource::Path { path } => engine_store::FileSource::Path(path.into()),
            FileSource::Bytes { bytes } => engine_store::FileSource::Bytes(bytes),
        }
    }
}

/// Why a file wasn't attached. The draft is as it was.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum FileRefusal {
    /// The message would be larger than the server takes. A file of `room` bytes would fit.
    TooLarge { room: u64 },
    /// It can't be read: it has gone, is a folder, or belongs to someone else.
    Unreadable,
    /// This Device has no room to keep it.
    DiskFull,
}

impl From<engine_store::FileRefusal> for FileRefusal {
    fn from(refusal: engine_store::FileRefusal) -> FileRefusal {
        match refusal {
            engine_store::FileRefusal::TooLarge { room } => FileRefusal::TooLarge { room },
            engine_store::FileRefusal::Unreadable => FileRefusal::Unreadable,
            engine_store::FileRefusal::DiskFull => FileRefusal::DiskFull,
        }
    }
}

/// What a draft says and has that is too large to save, which the person has agreed to lose.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct GivenUp {
    pub content: DraftContent,
    /// What each file it has is called, in order.
    pub files: Vec<Uuid>,
}

impl From<GivenUp> for engine_store::GivenUp {
    fn from(given_up: GivenUp) -> engine_store::GivenUp {
        engine_store::GivenUp {
            content: given_up.content.into(),
            files: given_up.files,
        }
    }
}

/// How far the upload of a draft's raw message has got, if that is large.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Record)]
pub struct DraftUpload {
    pub mailbox_id: Uuid,
    /// The draft's Message.
    pub message_id: Uuid,
    /// How many bytes of it the server holds.
    pub held: u64,
    pub total: u64,
}

impl From<eng::Upload> for DraftUpload {
    fn from(upload: eng::Upload) -> DraftUpload {
        DraftUpload {
            mailbox_id: upload.mailbox_id,
            message_id: upload.message_id,
            held: upload.held,
            total: upload.total,
        }
    }
}

/// The download of an attachment that somebody waits for.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct AttachmentDownload {
    pub mailbox_id: Uuid,
    pub message_id: Uuid,
    /// The Message's `raw`, whose parts the next is one of.
    pub raw: String,
    /// Which of the Message's attachments it is.
    pub part: String,
    /// How many bytes of it are here.
    pub received: u64,
    pub total: u64,
    /// The connection was lost, and it goes on by itself in a moment.
    pub is_waiting: bool,
}

impl From<eng::AttachmentDownload> for AttachmentDownload {
    fn from(download: eng::AttachmentDownload) -> AttachmentDownload {
        AttachmentDownload {
            mailbox_id: download.id.mailbox_id,
            message_id: download.id.message_id,
            raw: download.id.raw,
            part: download.id.part,
            received: download.received,
            total: download.total,
            is_waiting: download.is_waiting,
        }
    }
}

/// How far what a reply or a forward waits for has got, before it can begin.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct BeginningDownload {
    /// What the app calls the draft that is about to begin.
    pub id: Uuid,
    /// How many bytes of the original's files are here, of those that come along.
    pub received: u64,
    pub total: u64,
    /// The connection was lost, and it goes on by itself in a moment.
    pub is_waiting: bool,
}

impl From<eng::BeginningDownload> for BeginningDownload {
    fn from(download: eng::BeginningDownload) -> BeginningDownload {
        BeginningDownload {
            id: download.id,
            received: download.received,
            total: download.total,
            is_waiting: download.is_waiting,
        }
    }
}

impl From<engine_store::OpenDraft> for OpenDraft {
    fn from(draft: engine_store::OpenDraft) -> OpenDraft {
        let c = draft.content;
        OpenDraft {
            id: draft.id,
            content: DraftContent {
                to: c.to,
                cc: c.cc,
                bcc: c.bcc,
                subject: c.subject,
                text: c.text,
            },
            files: draft.files.into_iter().map(Into::into).collect(),
            quote: draft.quote.map(Into::into),
            left_out: draft.left_out.into_iter().map(Into::into).collect(),
        }
    }
}

/// A draft that shows in no Mailbox, for its window to be opened again.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct StrandedDraft {
    pub mailbox_id: Uuid,
    pub draft: OpenDraft,
}

/// How far a draft has got.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Record)]
pub struct DraftState {
    /// The Message it is now.
    pub message_id: Uuid,
    pub place: DraftPlace,
    /// Whether it shows in the Mailbox, so that it can be opened from there again.
    pub is_listed: bool,
    pub in_trash: bool,
    /// Whether the Message is what another Device or window made of the draft, or has gone. It is
    /// so until something written here is saved, whatever `place` says.
    #[uniffi(default = false)]
    pub is_replaced: bool,
    /// How long its raw message is with all it has now, in bytes.
    #[uniffi(default = 0)]
    pub length: u64,
    /// Whether that is more than the server takes, so that it can't be saved or sent.
    #[uniffi(default = false)]
    pub is_too_large: bool,
    /// The size of the largest file there is still room for.
    #[uniffi(default = 0)]
    pub room: u64,
}

/// Where all that has been typed into a draft is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum DraftPlace {
    /// On the server.
    Server,
    /// Here, on its way to the server as soon as that can be reached.
    Waiting,
    /// Here alone, until it is saved: it was never saved, it is too large, the server rejected the
    /// save, or its Mailbox has gone.
    Here,
    /// Here alone too, but the server had it once, and another Device has replaced or deleted it.
    Replaced,
}

impl From<engine_store::DraftState> for DraftState {
    fn from(state: engine_store::DraftState) -> DraftState {
        DraftState {
            message_id: state.message_id,
            is_replaced: state.is_replaced,
            place: match state.place {
                engine_store::DraftPlace::Server => DraftPlace::Server,
                engine_store::DraftPlace::Waiting => DraftPlace::Waiting,
                engine_store::DraftPlace::Here => DraftPlace::Here,
                engine_store::DraftPlace::Replaced => DraftPlace::Replaced,
            },
            is_listed: state.is_listed,
            in_trash: state.in_trash,
            length: state.length,
            is_too_large: state.room.is_none(),
            room: state.room.unwrap_or(0),
        }
    }
}

/// One MIME part of a Message, decoded, for the `posthouse-part:` scheme.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct Part {
    /// Its MIME type, such as `image/png`.
    pub content_type: String,
    /// The `charset` of a text part, in lower case.
    pub charset: Option<String>,
    pub bytes: Vec<u8>,
}

impl From<engine_bodies::Part> for Part {
    fn from(p: engine_bodies::Part) -> Part {
        Part {
            content_type: p.content_type,
            charset: p.charset,
            bytes: p.bytes,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum SyncStatus {
    /// Up to date, and new mail would be heard of.
    Idle,
    Syncing,
    /// All is synced, but the live connection is down, so new mail wouldn't be heard of. The engine
    /// keeps trying to open it.
    Connecting,
    /// No answer, or the server is busy; the engine tries again then.
    Offline {
        retry_at: SystemTime,
    },
    /// All else is synced, but a draft couldn't be saved; the engine tries again then.
    DraftsWaiting {
        retry_at: SystemTime,
    },
    /// The server no longer supports this app version.
    UpgradeRequired,
    /// Something went wrong that waiting may not fix.
    Failing {
        reason: String,
    },
}

impl From<eng::SyncStatus> for SyncStatus {
    fn from(status: eng::SyncStatus) -> SyncStatus {
        match status {
            eng::SyncStatus::Idle => SyncStatus::Idle,
            eng::SyncStatus::Syncing => SyncStatus::Syncing,
            eng::SyncStatus::Connecting => SyncStatus::Connecting,
            eng::SyncStatus::Offline { retry_at } => SyncStatus::Offline { retry_at },
            eng::SyncStatus::DraftsWaiting { retry_at } => SyncStatus::DraftsWaiting { retry_at },
            eng::SyncStatus::UpgradeRequired => SyncStatus::UpgradeRequired,
            eng::SyncStatus::Failing { reason } => SyncStatus::Failing { reason },
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum SignedOutReason {
    /// `sign_out()` was called.
    SignedOut,
    /// The server revoked the Device, or its refresh token expired. `lost` is how many unsent
    /// Actions went with the store, or `None` if some may have: they couldn't be counted. It is in
    /// `lost_changes` too, unless it is 0.
    DeviceRevoked { lost: Option<u32> },
    /// The server was restored from a backup and no longer knows the tokens,
    /// or they are for someone other than the store's User. The store is
    /// kept, since it may hold what the server doesn't.
    SignInAgain,
}

impl From<eng::SignedOutReason> for SignedOutReason {
    fn from(reason: eng::SignedOutReason) -> SignedOutReason {
        match reason {
            eng::SignedOutReason::SignedOut => SignedOutReason::SignedOut,
            eng::SignedOutReason::DeviceRevoked { lost } => SignedOutReason::DeviceRevoked { lost },
            eng::SignedOutReason::SignInAgain => SignedOutReason::SignInAgain,
        }
    }
}

/// How many unsent Actions went with a store that was deleted.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Record)]
pub struct LostChanges {
    /// `None` if they couldn't be counted, so some may have been lost.
    pub count: Option<u32>,
}

impl From<engine_lost::LostChanges> for LostChanges {
    fn from(lost: engine_lost::LostChanges) -> LostChanges {
        LostChanges { count: lost.count }
    }
}

/// The store an earlier sign-in left, to the User who has just signed in,
/// whom `signed_in` names for `EngineConfig`.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum KeptStore {
    /// The store is this User's, or missing, or holds nothing that is only there. An engine may
    /// open.
    Usable { signed_in: SignedIn },
    /// It is another User's, and deleting it loses whatever the server
    /// hasn't got. These are its Mailboxes' primary addresses. There are none
    /// when only text typed into drafts is left.
    SomeoneElses {
        signed_in: SignedIn,
        addresses: Vec<String>,
    },
    /// There is a store, but it can't be read, or doesn't say whose it is. It
    /// may be anyone's, and may read next time.
    Unreadable { signed_in: SignedIn },
}

impl From<engine_auth::KeptStore> for KeptStore {
    fn from(kept: engine_auth::KeptStore) -> KeptStore {
        use engine_auth::KeptStore as Kept;
        match kept {
            Kept::Usable { signed_in } => KeptStore::Usable {
                signed_in: signed_in.into(),
            },
            Kept::SomeoneElses {
                signed_in,
                addresses,
            } => KeptStore::SomeoneElses {
                signed_in: signed_in.into(),
                addresses,
            },
            Kept::Unreadable { signed_in } => KeptStore::Unreadable {
                signed_in: signed_in.into(),
            },
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum LogLevel {
    Error,
    Warn,
    Info,
    Debug,
    Trace,
}

impl From<engine_log::LogLevel> for LogLevel {
    fn from(level: engine_log::LogLevel) -> LogLevel {
        match level {
            engine_log::LogLevel::Error => LogLevel::Error,
            engine_log::LogLevel::Warn => LogLevel::Warn,
            engine_log::LogLevel::Info => LogLevel::Info,
            engine_log::LogLevel::Debug => LogLevel::Debug,
            engine_log::LogLevel::Trace => LogLevel::Trace,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(date: Option<&str>) -> protocol::Message {
        protocol::Message {
            id: Uuid::nil(),
            thread_id: Uuid::nil(),
            version: 1,
            raw: String::new(),
            size: 0,
            received_at: "2026-12-02T09:14:07Z".into(),
            date: date.map(Into::into),
            from: Vec::new(),
            to: Vec::new(),
            cc: Vec::new(),
            reply_to: Vec::new(),
            subject: String::new(),
            message_id: None,
            snippet: String::new(),
            attachments: Vec::new(),
            labels: Vec::new(),
            flags: Vec::new(),
            was_sent: None,
        }
    }

    /// Seconds from 1970, negative before it.
    fn unix(t: SystemTime) -> i64 {
        match t.duration_since(SystemTime::UNIX_EPOCH) {
            Ok(after) => i64::try_from(after.as_secs()).unwrap(),
            Err(before) => -i64::try_from(before.duration().as_secs()).unwrap(),
        }
    }

    /// Only for a Label being made: one renamed keeps its own name.
    #[test]
    fn a_label_that_gave_way_to_anothers_says_so() {
        let dropped = |change, label_id| {
            DroppedAction::from(engine_store::DroppedAction {
                position: 1,
                mailbox_id: None,
                change,
                labels: vec![protocol::Label {
                    id: Uuid::nil(),
                    version: 1,
                    name: "Work".into(),
                    role: None,
                }],
                subject: None,
                draft: None,
                reason: engine_store::DropReason::Rejected(protocol::Problem {
                    kind: "https://posthouse.email/problems/label-name-taken".into(),
                    title: "Another label has that name".into(),
                    status: 422,
                    detail: None,
                    label_id,
                    addresses: protocol::Addresses::NONE,
                    retry_at: None,
                    version: None,
                }),
            })
        };
        let (label_id, name) = (Uuid::nil(), "Jobs".to_owned());
        let make = protocol::Change::CreateLabel {
            label_id,
            name: name.clone(),
        };
        let rename = protocol::Change::RenameLabel {
            label_id,
            name,
            nested: Vec::new(),
        };
        let refused = DropReason::Rejected {
            title: "Another label has that name".into(),
        };

        let made = dropped(make.clone(), Some(Uuid::max()));
        assert_eq!(made.reason, DropReason::OtherLabelUsed);
        let make_jobs = DroppedLabelChange::Make {
            name: "Jobs".into(),
        };
        assert_eq!(made.label_change, Some(make_jobs));
        assert_eq!(dropped(make, None).reason, refused);
        let renamed = dropped(rename, Some(Uuid::max()));
        assert_eq!(renamed.reason, refused);
        let rename_jobs = DroppedLabelChange::Rename {
            from: Some("Work".into()),
            to: "Jobs".into(),
        };
        assert_eq!(renamed.label_change, Some(rename_jobs));
    }

    /// Whoever sent it hears why, whichever version of the server refuses it.
    #[test]
    fn each_reason_a_message_wasnt_sent_is_told_apart() {
        let why_of = |name: &str, addresses: &[String], retry_at| {
            let dropped = DroppedAction::from(engine_store::DroppedAction {
                position: 1,
                mailbox_id: Some(Uuid::max()),
                change: protocol::Change::Send {
                    message_id: Uuid::nil(),
                    raw: String::new(),
                    answers: None,
                    first_tried_in: Uuid::nil(),
                    may_repeat: None,
                },
                labels: Vec::new(),
                subject: None,
                draft: Some(engine_store::OpenDraft {
                    id: Uuid::nil(),
                    content: engine_store::DraftContent::default(),
                    files: Vec::new(),
                    quote: None,
                    left_out: Vec::new(),
                }),
                reason: engine_store::DropReason::Rejected(protocol::Problem {
                    kind: format!("{}{name}", protocol::PROBLEM_PREFIX),
                    title: "Because".into(),
                    status: 422,
                    detail: None,
                    label_id: None,
                    addresses: protocol::Addresses(addresses.to_vec()),
                    retry_at,
                    version: None,
                }),
            });
            assert_eq!(dropped.mailbox_id, Some(Uuid::max()));
            let unsent = dropped.unsent.unwrap();
            assert_eq!(unsent.draft.unwrap().mailbox_id, Uuid::max());
            unsent.why
        };
        let why = |name: &str| why_of(name, &[], None);
        let known = [
            ("already-sent", UnsentReason::AlreadySent),
            ("draft-changed", UnsentReason::DraftChanged),
            ("draft-in-trash", UnsentReason::DraftInTrash),
            ("repeat-not-agreed", UnsentReason::RepeatNotAgreed),
            ("sending-not-allowed", UnsentReason::SendingNotAllowed),
            ("from-not-allowed", UnsentReason::FromNotAllowed),
            ("domain-in-review", UnsentReason::DomainInReview),
            ("domain-refused", UnsentReason::DomainRefused),
            ("domain-not-ready", UnsentReason::DomainNotReady),
            ("no-recipients", UnsentReason::NoRecipients),
            ("bad-recipients", UnsentReason::BadRecipients),
            ("too-many-recipients", UnsentReason::TooManyRecipients),
            (
                "too-many-for-any-day",
                UnsentReason::DailyLimit { retry_at: None },
            ),
            ("too-large", UnsentReason::TooLarge),
        ];
        for (name, reason) in known {
            assert_eq!(why(name), reason);
        }
        let addresses = vec!["Ann@example.org".to_owned(), "bob@example.org".to_owned()];
        assert_eq!(
            why_of("suppressed-address", &addresses, None),
            UnsentReason::SuppressedAddresses { addresses }
        );
        let UnsentReason::DailyLimit { retry_at } = why_of("daily-limit", &[], Some(1_798_675_200))
        else {
            panic!("not the daily limit");
        };
        assert_eq!(retry_at.map(unix), Some(1_798_675_200));
        // With nobody named, or no time, there is only the title to tell.
        for name in ["bad-message", "suppressed-address", "daily-limit"] {
            let title = "Because".into();
            assert_eq!(why(name), UnsentReason::Other { title });
        }
        let deleted = UnsentReason::from(&engine_store::DropReason::DeletedElsewhere);
        assert_eq!(deleted, UnsentReason::DraftChanged);
    }

    #[test]
    fn the_servers_times_cross_as_timestamps() {
        let m = Message::try_from(message(Some("2026-12-02T09:14:02Z"))).unwrap();
        assert_eq!(unix(m.received_at), 1_796_202_847);
        assert_eq!(unix(m.date.unwrap()), 1_796_202_842);
    }

    #[test]
    fn a_date_header_before_1970_crosses_too() {
        let date = |text| Message::try_from(message(Some(text))).unwrap().date;
        assert_eq!(date("1968-07-21T02:56:15Z").map(unix), Some(-45_695_025));
        assert_eq!(date("1969-12-31T23:59:59Z").map(unix), Some(-1));
        assert_eq!(date("1900-03-01T00:00:00Z").map(unix), Some(-2_203_891_200));
    }

    #[test]
    fn a_date_header_that_wont_read_is_none() {
        let date = |text| Message::try_from(message(Some(text))).unwrap().date;
        assert_eq!(date("yesterday"), None);
        assert_eq!(date("1968-13-01T00:00:00Z"), None);
        assert_eq!(date("+1968-07-21T02:56:15Z"), None);
    }
}
