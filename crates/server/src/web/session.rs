//! Website sessions: a User signed in to posthouse.email in a browser. Not a
//! Device.
//!
//! The cookie holds a random token, and the server keeps only its SHA-256.
//! A session lasts 30 days from the browser's last visit; the server decides
//! when it ends, so the cookie itself is kept for as long as browsers allow.

use axum::extract::{FromRequestParts, OptionalFromRequestParts};
use axum::http::header::{COOKIE, SET_COOKIE};
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderValue};
use axum::response::{IntoResponse, Redirect, Response};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use crate::audit::{self, Actor, Caller, Event, Via};
use crate::auth::tokens::{Token, digest};
use crate::problem::Problem;
use crate::state::AppState;

/// `__Host-` makes browsers insist on Secure, a path of `/` and no Domain, so
/// no other site under posthouse.email can set or read it.
pub const COOKIE_NAME: &str = "__Host-session";

const PREFIX: &str = "phs_";

/// What every session cookie says besides its value.
const ATTRIBUTES: &str = "Path=/; Secure; HttpOnly; SameSite=Lax";

/// The longest a browser keeps a cookie: Chrome's limit, 400 days.
const COOKIE_MAX_AGE_SECONDS: u32 = 400 * 24 * 60 * 60;

/// How long a session lasts after the browser's last visit.
const SESSION_DAYS: i32 = 30;

/// A browser's signed-in session.
pub struct WebSession {
    pub id: Uuid,
    pub user_id: Uuid,
}

/// Starts the session `session_id` for the User, ending the browser's
/// earlier one, so a shared browser keeps no session from whoever used it
/// before. Records both, by `actor`. Run it in a transaction, so the session
/// only exists if everything else the transaction does is kept. Returns the
/// `Set-Cookie` value that hands it to the browser.
pub async fn start(
    conn: &mut PgConnection,
    actor: &Actor,
    caller: &Caller,
    session_id: Uuid,
    user_id: Uuid,
    earlier: Option<WebSession>,
) -> sqlx::Result<HeaderValue> {
    if let Some(earlier) = earlier {
        end(&mut *conn, actor, caller, &earlier).await?;
    }
    let token = Token::new(PREFIX);
    sqlx::query!(
        "INSERT INTO web_sessions (id, token_hash, user_id, expires_at, last_seen_at)
         VALUES ($1, $2, $3, now() + make_interval(days => $4), now())",
        session_id,
        token.hash,
        user_id,
        SESSION_DAYS
    )
    .execute(&mut *conn)
    .await?;
    let via = Via::WebSession(session_id);
    audit::record(conn, actor, Some(caller), Event::SignIn { user_id, via }).await?;
    Ok(cookie(&token.secret, COOKIE_MAX_AGE_SECONDS))
}

/// The `Set-Cookie` value that removes the session cookie.
pub fn cleared() -> HeaderValue {
    cookie("", 0)
}

fn cookie(value: &str, max_age_seconds: u32) -> HeaderValue {
    let cookie = format!("{COOKIE_NAME}={value}; {ATTRIBUTES}; Max-Age={max_age_seconds}");
    HeaderValue::from_str(&cookie).expect("a token is plain ASCII")
}

/// Ends the session, and records that, by `actor`, if it hadn't ended
/// already.
pub async fn end(
    conn: &mut PgConnection,
    actor: &Actor,
    caller: &Caller,
    session: &WebSession,
) -> sqlx::Result<()> {
    let ended = sqlx::query!("DELETE FROM web_sessions WHERE id = $1", session.id)
        .execute(&mut *conn)
        .await?;
    // Another request may have ended it first, and recorded that.
    if ended.rows_affected() == 0 {
        return Ok(());
    }
    let event = Event::SignOut {
        user_id: session.user_id,
        via: Via::WebSession(session.id),
    };
    audit::record(conn, actor, Some(caller), event).await
}

/// Deletes the sessions that have expired, recording each as ended by the
/// clean-up.
pub async fn end_expired(db: &PgPool) -> sqlx::Result<()> {
    let mut tx = db.begin().await?;
    let ended =
        sqlx::query!("DELETE FROM web_sessions WHERE expires_at <= now() RETURNING id, user_id")
            .fetch_all(&mut *tx)
            .await?;
    for session in ended {
        let event = Event::SignOut {
            user_id: session.user_id,
            via: Via::WebSession(session.id),
        };
        audit::record(&mut tx, &Actor::CleanUp, None, event).await?;
    }
    tx.commit().await
}

impl WebSession {
    /// The session's User, acting through it.
    pub fn actor(&self) -> Actor {
        Actor::web_session(self.user_id, self.id)
    }
}

/// The session cookie's token, if the request carries one.
fn token(headers: &HeaderMap) -> Option<&str> {
    headers
        .get_all(COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
        .find(|(name, _)| *name == COOKIE_NAME)
        .map(|(_, value)| value)
        .filter(|value| !value.is_empty())
}

impl OptionalFromRequestParts<AppState> for WebSession {
    type Rejection = Problem;

    /// The current session, if the request has one that hasn't expired. Each
    /// visit moves its end to 30 days away, writing at most once an hour.
    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Option<Self>, Problem> {
        let Some(token) = token(&parts.headers) else {
            return Ok(None);
        };
        let Some(session) = sqlx::query!(
            "SELECT id, user_id FROM web_sessions WHERE token_hash = $1 AND expires_at > now()",
            digest(token)
        )
        .fetch_optional(&state.db)
        .await?
        else {
            return Ok(None);
        };
        sqlx::query!(
            "UPDATE web_sessions SET expires_at = now() + make_interval(days => $2), last_seen_at = now()
             WHERE id = $1 AND (last_seen_at IS NULL OR last_seen_at < now() - interval '1 hour')",
            session.id,
            SESSION_DAYS
        )
        .execute(&state.db)
        .await?;
        Ok(Some(Self {
            id: session.id,
            user_id: session.user_id,
        }))
    }
}

/// A page that needs a session sends a browser without one to sign in.
pub struct SignInFirst;

impl IntoResponse for SignInFirst {
    fn into_response(self) -> Response {
        let mut response = Redirect::to("/sign-in").into_response();
        response.headers_mut().insert(SET_COOKIE, cleared());
        response
    }
}

impl FromRequestParts<AppState> for WebSession {
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, Response> {
        match <Self as OptionalFromRequestParts<AppState>>::from_request_parts(parts, state).await {
            Ok(Some(session)) => Ok(session),
            Ok(None) => Err(SignInFirst.into_response()),
            Err(problem) => Err(problem.into_response()),
        }
    }
}
