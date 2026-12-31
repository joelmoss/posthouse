//! Errors as problem documents (RFC 9457), as the sync spec's section 10
//! lists them, and reading JSON bodies and query strings so that bad ones
//! answer as problems too.

use axum::Json;
use axum::extract::{FromRequest, FromRequestParts, Query, Request};
use axum::http::request::Parts;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use posthouse_protocol::{Addresses, LabelNameRefusal, PROBLEM_PREFIX};
use serde::de::DeserializeOwned;
use uuid::Uuid;

use crate::deliver::Refused;
use crate::{db, jobs};

/// How many seconds to wait before trying again, when the database can't be reached.
pub const DATABASE_RETRY_AFTER: u64 = 5;

#[derive(Debug)]
pub struct Problem {
    status: StatusCode,
    /// The type, after `https://posthouse.email/problems/`; `None` for errors
    /// that are ours, not the caller's, which use `about:blank`.
    kind: Option<&'static str>,
    title: &'static str,
    /// What happened in this case, for people and logs.
    detail: Option<String>,
    /// The Label that has the name asked for.
    label_id: Option<Uuid>,
    /// The recipients that are why, which nothing else here may name.
    addresses: Addresses,
    more: Option<More>,
}

/// A number that a few of them come with. None has two.
#[derive(Clone, Copy, Debug)]
enum More {
    /// What was refused may work after this many seconds, as the `Retry-After` header says.
    After(u64),
    /// It may work from this moment, in Unix seconds, as the document's `retry_at` says.
    At(i64),
    /// The version the Mailbox was at as it was refused, as the document's `version` says.
    Version(i64),
}

/// Why a sign-in was refused, for the website, which says so on a page
/// rather than answering with a problem.
#[derive(Debug, PartialEq, Eq)]
pub enum SignInRefusal {
    /// A wrong address, password or passkey; which, it never says.
    Wrong,
    /// Too many wrong guesses: try again after this many seconds.
    Wait(u64),
}

impl Problem {
    /// The refusal this is, if it is one a sign-in gives.
    pub fn sign_in_refusal(&self) -> Option<SignInRefusal> {
        match (self.kind, self.more) {
            (Some("rate-limited"), Some(More::After(seconds))) => {
                Some(SignInRefusal::Wait(seconds))
            }
            // An address too long to be anyone's is just a wrong one.
            (Some("sign-in-failed" | "bad-request"), _) => Some(SignInRefusal::Wrong),
            _ => None,
        }
    }

    const fn new(status: StatusCode, kind: &'static str, title: &'static str) -> Self {
        Self {
            status,
            kind: Some(kind),
            title,
            detail: None,
            label_id: None,
            addresses: Addresses::NONE,
            more: None,
        }
    }

    pub const fn bad_request() -> Self {
        Self::new(
            StatusCode::BAD_REQUEST,
            "bad-request",
            "The request doesn't match the API",
        )
    }

    pub const fn unauthorized() -> Self {
        Self::new(StatusCode::UNAUTHORIZED, "unauthorized", "Sign-in needed")
    }

    pub const fn sign_in_failed() -> Self {
        Self::new(
            StatusCode::UNAUTHORIZED,
            "sign-in-failed",
            "Couldn't sign in",
        )
    }

    pub const fn device_revoked() -> Self {
        Self::new(
            StatusCode::UNAUTHORIZED,
            "device-revoked",
            "This device is signed out",
        )
    }

    /// The server doesn't know the refresh token, because it was restored from
    /// a backup made before the token was issued. The Device keeps its store.
    pub const fn sign_in_again() -> Self {
        Self::new(
            StatusCode::UNAUTHORIZED,
            "sign-in-again",
            "This device needs to sign in again",
        )
    }

    /// The Device is too far behind, or ahead, to catch up with changes, and
    /// must Resync. The detail says why.
    pub fn changes_expired(detail: String) -> Self {
        Self {
            detail: Some(detail),
            ..Self::new(
                StatusCode::GONE,
                "changes-expired",
                "Too far behind to sync changes",
            )
        }
    }

    /// The Device names another history than the server's.
    pub fn restored() -> Self {
        Self::changes_expired(
            "The server was restored from a backup since the Device synced; resync it.".into(),
        )
    }

    pub const fn not_found() -> Self {
        Self::new(StatusCode::NOT_FOUND, "not-found", "Not found")
    }

    /// The path exists, but not for this method: a bug in the app, not
    /// something it handles, so it has no type of its own.
    pub const fn method_not_allowed() -> Self {
        Self {
            status: StatusCode::METHOD_NOT_ALLOWED,
            kind: None,
            title: "Method not allowed",
            detail: None,
            label_id: None,
            addresses: Addresses::NONE,
            more: None,
        }
    }

    /// A `Range` that starts past the end of a download. A Device asks
    /// only for bytes it knows are there, so this has no type of its own.
    pub const fn range_not_satisfiable() -> Self {
        Self {
            status: StatusCode::RANGE_NOT_SATISFIABLE,
            kind: None,
            title: "Range not satisfiable",
            detail: None,
            label_id: None,
            addresses: Addresses::NONE,
            more: None,
        }
    }

    pub const fn too_large() -> Self {
        Self::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            "too-large",
            "The request is too large",
        )
    }

    /// The bytes uploaded aren't those of the hash they were sent under.
    pub const fn hash_mismatch() -> Self {
        Self::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "hash-mismatch",
            "The upload doesn't match its hash",
        )
    }

    /// An Action's rejection: the Mailbox doesn't hold the raw message it names. Whether another
    /// does, it never says.
    pub const fn raw_not_uploaded() -> Self {
        Self::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "raw-not-uploaded",
            "The message it names isn't uploaded",
        )
    }

    /// A send's rejection: that draft has a Delivery.
    pub const fn already_sent() -> Self {
        Self::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "already-sent",
            "This message was sent already",
        )
    }

    /// A send's rejection: the draft is gone, is no draft any more, or says something else.
    pub const fn draft_changed() -> Self {
        Self::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "draft-changed",
            "The draft isn't as it was when it was sent",
        )
    }

    /// A send's rejection: someone deleted the draft, and can still take it out of Trash.
    pub const fn draft_in_trash() -> Self {
        Self::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "draft-in-trash",
            "The draft is in Trash",
        )
    }

    /// A send's rejection: the draft's message went already, and nobody was asked whether it goes
    /// again. The Mailbox is at `version`.
    pub fn repeat_not_agreed(version: i64) -> Self {
        Self {
            more: Some(More::Version(version)),
            ..Self::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "repeat-not-agreed",
                "This message went already, and nobody has agreed that it goes again",
            )
        }
    }

    /// An Action's rejection: it names more Messages than one may.
    pub const fn too_many_messages() -> Self {
        Self::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            "too-large",
            "Too many messages to change at once",
        )
    }

    /// An Action's rejection: another Label has the name. A person's own is named, so the Device
    /// can use it in place of the one it made.
    fn label_name_taken(label_id: Option<Uuid>) -> Self {
        Self {
            label_id,
            ..Self::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "label-name-taken",
                "Another label has that name",
            )
        }
    }

    /// An Action's rejection: the name won't do, or the server can't take it.
    pub fn label_name(refusal: LabelNameRefusal<'_>) -> Self {
        match refusal {
            LabelNameRefusal::Empty | LabelNameRefusal::TooLong => Self::label_name_invalid(),
            LabelNameRefusal::Taken(label) => {
                Self::label_name_taken(label.role.is_none().then_some(label.id))
            }
            LabelNameRefusal::System => Self::system_label("System labels can't be renamed"),
        }
    }

    /// An Action's rejection. The app refuses such a name first.
    const fn label_name_invalid() -> Self {
        Self::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "label-name-invalid",
            "A label's name can't be empty, or longer than 255 characters",
        )
    }

    /// An Action's rejection, titled with what it would have done.
    pub const fn system_label(title: &'static str) -> Self {
        Self::new(StatusCode::UNPROCESSABLE_ENTITY, "system-label", title)
    }

    pub fn rate_limited(retry_after_seconds: u64) -> Self {
        Self {
            more: Some(More::After(retry_after_seconds)),
            ..Self::new(
                StatusCode::TOO_MANY_REQUESTS,
                "rate-limited",
                "Too many attempts",
            )
        }
    }

    /// The server can't take this now. The Device waits longer each time, for this alone.
    pub const fn unavailable() -> Self {
        Self::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "unavailable",
            "The server is busy",
        )
    }

    /// Whether the server can't take this now, but may soon.
    pub fn is_unavailable(&self) -> bool {
        self.status == StatusCode::SERVICE_UNAVAILABLE
    }

    /// Whether something went wrong on our side, so it may work next time.
    pub fn is_ours(&self) -> bool {
        self.status.is_server_error()
    }

    /// Something went wrong on our side. The details go to the log, not the caller.
    pub fn internal(error: impl std::fmt::Display) -> Self {
        tracing::error!("{error}");
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            kind: None,
            title: "Something went wrong",
            detail: None,
            label_id: None,
            addresses: Addresses::NONE,
            more: None,
        }
    }
}

/// `unavailable` when the database can't be reached, and our own failure otherwise.
impl From<sqlx::Error> for Problem {
    fn from(error: sqlx::Error) -> Self {
        if !db::is_unreachable(&error) {
            return Self::internal(error);
        }
        tracing::error!("{error}");
        Self {
            more: Some(More::After(DATABASE_RETRY_AFTER)),
            ..Self::unavailable()
        }
    }
}

/// As the database's error, if it is one.
impl From<jobs::Error> for Problem {
    fn from(error: jobs::Error) -> Self {
        match error.downcast::<sqlx::Error>() {
            Ok(error) => Self::from(*error),
            Err(error) => Self::internal(error),
        }
    }
}

/// A send's rejection, or our own failure if something broke. The detail is the operator's wording,
/// which holds no address.
impl From<Refused> for Problem {
    fn from(refused: Refused) -> Self {
        let detail = Some(refused.to_string());
        let mut addresses = Addresses::NONE;
        let mut more = None;
        let (kind, title) = match refused {
            Refused::Failed(error) => return Self::from(error),
            Refused::NotAllowed => ("sending-not-allowed", "Sending isn't allowed"),
            Refused::InReview => ("domain-in-review", "The domain is being looked at"),
            Refused::DomainRefused => (
                "domain-refused",
                "The domain can't send mail with Posthouse",
            ),
            Refused::From | Refused::NoSuchAddress => (
                "from-not-allowed",
                "This message can't be sent from its From address",
            ),
            Refused::NotSendingReady => ("domain-not-ready", "The domain isn't ready to send"),
            Refused::NoRecipients => ("no-recipients", "The message is to nobody"),
            Refused::WithoutAddress(_) | Refused::BadRecipients(_) => (
                "bad-recipients",
                "Somebody it is to has an address that mail can't be sent to",
            ),
            Refused::TooManyRecipients(_) => ("too-many-recipients", "The message is to too many"),
            Refused::NotAHeader => ("bad-message", "The message's headers can't be read"),
            Refused::AnotherSender => ("bad-message", "The message names another sender"),
            Refused::Suppressed(who) => {
                addresses = who;
                // An app from before this shows only the title.
                (
                    "suppressed-address",
                    "Somebody it is to has an address that doesn't exist",
                )
            }
            Refused::DailyLimit {
                retry_at: Some(at), ..
            } => {
                more = Some(More::At(at));
                (
                    "daily-limit",
                    "The message would pass the limit on how many people can be sent mail in a day",
                )
            }
            Refused::DailyLimit { retry_at: None, .. } => (
                "too-many-for-any-day",
                "The message is to more people than can be sent mail in a day",
            ),
        };
        Self {
            detail,
            addresses,
            more,
            ..Self::new(StatusCode::UNPROCESSABLE_ENTITY, kind, title)
        }
    }
}

/// The problem document, as an answer or an Action's result carries it.
impl From<Problem> for posthouse_protocol::Problem {
    fn from(problem: Problem) -> Self {
        Self {
            kind: match problem.kind {
                Some(kind) => format!("{PROBLEM_PREFIX}{kind}"),
                None => "about:blank".into(),
            },
            title: problem.title.into(),
            status: problem.status.as_u16(),
            detail: problem.detail,
            label_id: problem.label_id,
            addresses: problem.addresses,
            retry_at: match problem.more {
                Some(More::At(at)) => Some(at),
                _ => None,
            },
            version: match problem.more {
                Some(More::Version(version)) => Some(version),
                _ => None,
            },
        }
    }
}

impl IntoResponse for Problem {
    fn into_response(self) -> Response {
        let (status, more) = (self.status, self.more);
        let document = posthouse_protocol::Problem::from(self);
        let mut response = (status, Json(document)).into_response();
        let headers = response.headers_mut();
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/problem+json"),
        );
        if let Some(More::After(seconds)) = more {
            headers.insert(header::RETRY_AFTER, HeaderValue::from(seconds));
        }
        response
    }
}

/// A query string. One that doesn't fit `T`, such as a field given twice,
/// answers `bad-request`.
pub struct ApiQuery<T>(pub T);

impl<T: DeserializeOwned, S: Send + Sync> FromRequestParts<S> for ApiQuery<T> {
    type Rejection = Problem;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Problem> {
        Query::<T>::from_request_parts(parts, state)
            .await
            .map(|Query(value)| Self(value))
            .map_err(|_| Problem::bad_request())
    }
}

/// A JSON request body. A body that isn't valid JSON for `T` answers
/// `bad-request`, and one over the size limit `too-large`.
pub struct ApiJson<T>(pub T);

impl<T: DeserializeOwned, S: Send + Sync> FromRequest<S> for ApiJson<T> {
    type Rejection = Problem;

    async fn from_request(request: Request, state: &S) -> Result<Self, Problem> {
        match Json::<T>::from_request(request, state).await {
            Ok(Json(value)) => Ok(Self(value)),
            Err(rejection) if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE => {
                Err(Problem::too_large())
            }
            Err(_) => Err(Problem::bad_request()),
        }
    }
}
