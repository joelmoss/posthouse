//! Passkeys on the website, through its script: adding one for the signed-in
//! User, and signing in with one. The script shows `message` from a failed
//! answer.

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use axum::http::header::SET_COOKIE;
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::json;
use uuid::Uuid;
use webauthn_rs::prelude::RegisterPublicKeyCredential;

use super::session::{self, WebSession};
use super::{AddPasskeyPage, PageError, render};
use crate::audit::{Actor, Caller, Via};
use crate::auth::passkeys::{self, Assertion, RegistrationError};
use crate::problem::{Problem, SignInRefusal};
use crate::state::AppState;

/// How a passkey added on the website is listed until its User renames it.
const PASSKEY_NAME: &str = "Added on the website";

fn failed(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({ "message": message }))).into_response()
}

/// The page for adding a passkey later.
pub async fn add_page(_session: WebSession) -> Response {
    render(&AddPasskeyPage {
        after_sign_up: false,
        next: "/".into(),
    })
}

/// Begins adding a passkey: the options for `navigator.credentials.create`.
pub async fn begin(
    State(state): State<AppState>,
    session: Option<WebSession>,
) -> Result<Response, Problem> {
    let Some(session) = session else {
        return Err(Problem::unauthorized());
    };
    let address = sqlx::query_scalar!(
        "SELECT sign_in_address FROM users WHERE id = $1",
        session.user_id
    )
    .fetch_one(&state.db)
    .await?;
    let (challenge_id, options) = passkeys::begin_registration(&state, session.user_id, &address)
        .await
        .map_err(registration_problem)?;
    Ok(
        Json(json!({ "challenge_id": challenge_id, "public_key": options.public_key }))
            .into_response(),
    )
}

fn registration_problem(error: RegistrationError) -> Problem {
    match error {
        RegistrationError::Database(error) => Problem::from(error),
        _ => Problem::internal("couldn't begin registering a passkey"),
    }
}

#[derive(Deserialize)]
pub struct NewPasskey {
    challenge_id: Uuid,
    credential: RegisterPublicKeyCredential,
}

/// Finishes adding a passkey, with the browser's answer in its JSON form.
pub async fn finish(
    State(state): State<AppState>,
    caller: Caller,
    session: Option<WebSession>,
    Json(request): Json<NewPasskey>,
) -> Result<Response, Problem> {
    let Some(session) = session else {
        return Err(Problem::unauthorized());
    };
    let result = passkeys::finish_registration(
        &state,
        &caller,
        request.challenge_id,
        session.user_id,
        Via::WebSession(session.id),
        PASSKEY_NAME,
        &request.credential,
    )
    .await;
    Ok(match result {
        Ok(_) => StatusCode::NO_CONTENT.into_response(),
        Err(RegistrationError::NotDiscoverable) => failed(
            StatusCode::UNPROCESSABLE_ENTITY,
            "That passkey can't sign in on its own. Save one in iCloud Keychain or a password manager instead.",
        ),
        Err(RegistrationError::Failed) => failed(
            StatusCode::BAD_REQUEST,
            "That didn't work. Try adding the passkey again.",
        ),
        Err(RegistrationError::Database(error)) => return Err(Problem::from(error)),
    })
}

#[derive(Deserialize)]
pub struct PasskeySignIn {
    challenge_id: Uuid,
    credential: Assertion,
}

/// Signs in with a passkey, and starts a session for this browser.
pub async fn sign_in(
    State(state): State<AppState>,
    caller: Caller,
    earlier: Option<WebSession>,
    Json(request): Json<PasskeySignIn>,
) -> Result<Response, PageError> {
    let session_id = Uuid::now_v7();
    let via = Via::WebSession(session_id);
    let signed_in = passkeys::sign_in(
        &state,
        &caller,
        via,
        request.challenge_id,
        request.credential,
    )
    .await;
    let user_id = match signed_in {
        Ok(user_id) => user_id,
        Err(problem) => {
            return match problem.sign_in_refusal() {
                Some(SignInRefusal::Wait(_)) => Ok(failed(
                    StatusCode::TOO_MANY_REQUESTS,
                    "Too many tries. Wait a few minutes, then try again.",
                )),
                Some(SignInRefusal::Wrong) => Ok(failed(
                    StatusCode::UNAUTHORIZED,
                    "That passkey didn't sign you in. Try again, or use your password.",
                )),
                None if problem.is_unavailable() => Err(PageError::UNAVAILABLE),
                None => Err(PageError::internal("passkey sign-in failed on our side")),
            };
        }
    };
    let acting = Actor::user(user_id, via).by(&caller);
    let mut tx = state.db.begin().await?;
    let cookie = session::start(&mut tx, &acting, session_id, user_id, earlier).await?;
    tx.commit().await?;
    Ok(([(SET_COOKIE, cookie)], StatusCode::NO_CONTENT).into_response())
}
