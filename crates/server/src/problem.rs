//! Errors as problem documents (RFC 9457), as the sync spec's section 10
//! lists them, and reading JSON bodies so that bad ones answer as problems too.

use axum::Json;
use axum::extract::{FromRequest, Request};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::de::DeserializeOwned;
use serde_json::json;

#[derive(Debug)]
pub struct Problem {
    status: StatusCode,
    /// The type, after `https://posthouse.email/problems/`; `None` for errors
    /// that are ours, not the caller's, which use `about:blank`.
    kind: Option<&'static str>,
    title: &'static str,
    retry_after_seconds: Option<u64>,
}

impl Problem {
    const fn new(status: StatusCode, kind: &'static str, title: &'static str) -> Self {
        Self {
            status,
            kind: Some(kind),
            title,
            retry_after_seconds: None,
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

    /// The Device is too far behind, or ahead, to catch up with changes, and
    /// must Resync.
    pub const fn changes_expired() -> Self {
        Self::new(
            StatusCode::GONE,
            "changes-expired",
            "Too far behind to catch up",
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
            retry_after_seconds: None,
        }
    }

    pub const fn too_large() -> Self {
        Self::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            "too-large",
            "The request is too large",
        )
    }

    pub fn rate_limited(retry_after_seconds: u64) -> Self {
        Self {
            retry_after_seconds: Some(retry_after_seconds),
            ..Self::new(
                StatusCode::TOO_MANY_REQUESTS,
                "rate-limited",
                "Too many attempts",
            )
        }
    }

    /// Something went wrong on our side. The details go to the log, not the caller.
    pub fn internal(error: impl std::fmt::Display) -> Self {
        tracing::error!("{error}");
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            kind: None,
            title: "Something went wrong",
            retry_after_seconds: None,
        }
    }
}

impl From<sqlx::Error> for Problem {
    fn from(error: sqlx::Error) -> Self {
        Self::internal(error)
    }
}

impl IntoResponse for Problem {
    fn into_response(self) -> Response {
        let kind = match self.kind {
            Some(kind) => format!("https://posthouse.email/problems/{kind}"),
            None => "about:blank".into(),
        };
        let body = json!({ "type": kind, "title": self.title, "status": self.status.as_u16() });
        let mut response = (self.status, Json(body)).into_response();
        let headers = response.headers_mut();
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/problem+json"),
        );
        if let Some(seconds) = self.retry_after_seconds {
            headers.insert(header::RETRY_AFTER, HeaderValue::from(seconds));
        }
        response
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
