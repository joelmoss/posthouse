//! The records and enums that cross to Swift, and their conversions from
//! and to the engine's own types.
//!
//! IDs cross as `String`, and are parsed here. Times cross as UniFFI's
//! timestamp, a Swift `Date`: the engine's own `SystemTime`s as they are, and
//! the protocol's RFC 3339 times, such as a Row's `received_at`, parsed. A
//! token pair's expiry times stay strings: the app only keeps the pair and
//! hands it back.

use std::time::{Duration, SystemTime};

use posthouse_engine::bodies as engine_bodies;
use posthouse_engine::engine as eng;
use posthouse_engine::log as engine_log;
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
            eng::EngineError::Bug { reason } => EngineError::Bug { reason },
        }
    }
}

impl From<engine_store::Error> for EngineError {
    fn from(error: engine_store::Error) -> EngineError {
        EngineError::Bug {
            reason: error.to_string(),
        }
    }
}

/// An ID from the app. One that won't parse names nothing the engine
/// holds, so it is `NotFound`.
pub(crate) fn id(text: &str) -> Result<Uuid, EngineError> {
    Uuid::parse_str(text).map_err(|_| EngineError::NotFound)
}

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
    let year: u16 = text.get(..4)?.parse().ok()?;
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
}

impl From<EngineConfig> for eng::EngineConfig {
    fn from(config: EngineConfig) -> Self {
        Self {
            data_dir: config.data_dir.into(),
            server_url: config.server_url,
            app: config.app.into(),
        }
    }
}

/// The tokens a sign-in returns, which the app keeps in the Keychain.
#[derive(Clone, PartialEq, Eq, uniffi::Record)]
pub struct TokenPair {
    pub device_id: String,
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
            device_id: pair.device_id.to_string(),
            access_token: pair.access_token,
            access_expires_at: pair.access_expires_at,
            refresh_token: pair.refresh_token,
            refresh_expires_at: pair.refresh_expires_at,
        }
    }
}

impl TryFrom<TokenPair> for protocol::TokenPair {
    type Error = EngineError;

    /// A pair whose Device ID won't parse can't sign anything in, so it is
    /// `SignedOut`: the app shows the sign-in screen.
    fn try_from(pair: TokenPair) -> Result<Self, EngineError> {
        Ok(Self {
            device_id: Uuid::parse_str(&pair.device_id).map_err(|_| EngineError::SignedOut)?,
            access_token: pair.access_token,
            access_expires_at: pair.access_expires_at,
            refresh_token: pair.refresh_token,
            refresh_expires_at: pair.refresh_expires_at,
        })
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
    pub challenge_id: String,
    pub challenge: String,
    pub rp_id: String,
    pub timeout_ms: u32,
    pub user_verification: String,
}

impl From<protocol::PasskeyOptions> for PasskeyOptions {
    fn from(options: protocol::PasskeyOptions) -> PasskeyOptions {
        PasskeyOptions {
            challenge_id: options.challenge_id.to_string(),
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
    pub id: String,
    pub workspace_id: String,
    /// `None` while the Mailbox has no primary address.
    pub primary_address: Option<String>,
    pub version: i64,
}

impl From<protocol::MailboxSummary> for Mailbox {
    fn from(m: protocol::MailboxSummary) -> Mailbox {
        Mailbox {
            id: m.id.to_string(),
            workspace_id: m.workspace_id.to_string(),
            primary_address: m.primary_address,
            version: m.version,
        }
    }
}

/// What a system Label is, whatever its name or language.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum LabelRole {
    Inbox,
    Sent,
    Drafts,
    Junk,
    Trash,
}

impl From<protocol::LabelRole> for LabelRole {
    fn from(role: protocol::LabelRole) -> LabelRole {
        match role {
            protocol::LabelRole::Inbox => LabelRole::Inbox,
            protocol::LabelRole::Sent => LabelRole::Sent,
            protocol::LabelRole::Drafts => LabelRole::Drafts,
            protocol::LabelRole::Junk => LabelRole::Junk,
            protocol::LabelRole::Trash => LabelRole::Trash,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct Label {
    pub id: String,
    pub version: i64,
    /// `/` nests one Label under another.
    pub name: String,
    /// `None` for a Label that isn't a system Label.
    pub role: Option<LabelRole>,
}

impl From<protocol::Label> for Label {
    fn from(l: protocol::Label) -> Label {
        Label {
            id: l.id.to_string(),
            version: l.version,
            name: l.name,
            role: l.role.map(Into::into),
        }
    }
}

/// One Label of one Mailbox, as the app lists it.
#[derive(Clone, Debug, PartialEq, Eq, Hash, uniffi::Record)]
pub struct View {
    pub mailbox_id: String,
    pub label_id: String,
}

impl From<engine_store::View> for View {
    fn from(v: engine_store::View) -> View {
        View {
            mailbox_id: v.mailbox_id.to_string(),
            label_id: v.label_id.to_string(),
        }
    }
}

impl TryFrom<&View> for engine_store::View {
    type Error = EngineError;

    fn try_from(v: &View) -> Result<Self, EngineError> {
        Ok(Self {
            mailbox_id: id(&v.mailbox_id)?,
            label_id: id(&v.label_id)?,
        })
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

/// A Thread as a View lists it.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct Row {
    pub thread_id: String,
    /// What the View sorts by: the newest `received_at` among the Messages
    /// carrying its Label.
    pub sorted_at: SystemTime,
    /// The newest Message's `received_at`.
    pub received_at: SystemTime,
    pub subject: String,
    pub snippet: String,
    /// Everyone in `from`, `to` and `cc` of any Message, each address once.
    pub people: Vec<Person>,
    pub message_count: i64,
    /// Whether any Message lacks the Read Flag.
    pub unread: bool,
}

impl TryFrom<engine_store::Row> for Row {
    type Error = EngineError;

    fn try_from(r: engine_store::Row) -> Result<Row, EngineError> {
        Ok(Row {
            thread_id: r.thread_id.to_string(),
            sorted_at: time(&r.sorted_at)?,
            received_at: time(&r.received_at)?,
            subject: r.subject,
            snippet: r.snippet,
            people: people(r.people),
            message_count: r.message_count,
            unread: r.unread,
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
    pub id: String,
    pub thread_id: String,
    pub version: i64,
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
    pub labels: Vec<String>,
    pub flags: Vec<Flag>,
}

impl TryFrom<protocol::Message> for Message {
    type Error = EngineError;

    fn try_from(m: protocol::Message) -> Result<Message, EngineError> {
        Ok(Message {
            id: m.id.to_string(),
            thread_id: m.thread_id.to_string(),
            version: m.version,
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
            labels: m.labels.iter().map(Uuid::to_string).collect(),
            flags: m.flags.into_iter().map(Into::into).collect(),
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
    /// Up to date, as far as the engine knows.
    Idle,
    Syncing,
    /// No answer, or the server is busy; the engine tries again then.
    Offline {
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
            eng::SyncStatus::Offline { retry_at } => SyncStatus::Offline { retry_at },
            eng::SyncStatus::UpgradeRequired => SyncStatus::UpgradeRequired,
            eng::SyncStatus::Failing { reason } => SyncStatus::Failing { reason },
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum SignedOutReason {
    /// `sign_out()` was called.
    SignedOut,
    /// The server revoked the Device, or its refresh token expired.
    DeviceRevoked,
}

impl From<eng::SignedOutReason> for SignedOutReason {
    fn from(reason: eng::SignedOutReason) -> SignedOutReason {
        match reason {
            eng::SignedOutReason::SignedOut => SignedOutReason::SignedOut,
            eng::SignedOutReason::DeviceRevoked => SignedOutReason::DeviceRevoked,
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

    #[test]
    fn an_id_that_wont_parse_is_not_found() {
        assert_eq!(id("not-a-uuid"), Err(EngineError::NotFound));
        let view = View {
            mailbox_id: Uuid::nil().to_string(),
            label_id: "nope".into(),
        };
        assert_eq!(
            engine_store::View::try_from(&view),
            Err(EngineError::NotFound)
        );
    }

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
        }
    }

    /// Seconds from 1970, negative before it.
    fn unix(t: SystemTime) -> i64 {
        match t.duration_since(SystemTime::UNIX_EPOCH) {
            Ok(after) => i64::try_from(after.as_secs()).unwrap(),
            Err(before) => -i64::try_from(before.duration().as_secs()).unwrap(),
        }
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
    }

    #[test]
    fn a_token_pair_whose_device_id_wont_parse_is_signed_out() {
        let pair = TokenPair {
            device_id: "nope".into(),
            access_token: String::new(),
            access_expires_at: String::new(),
            refresh_token: String::new(),
            refresh_expires_at: String::new(),
        };
        assert_eq!(
            protocol::TokenPair::try_from(pair).err(),
            Some(EngineError::SignedOut)
        );
    }
}
