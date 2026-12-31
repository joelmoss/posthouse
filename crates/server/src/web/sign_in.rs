//! Signing in on the website: with a passkey, or the sign-in address and
//! password. The same limits on wrong guesses apply as in the apps.

use askama::Template;
use axum::Form;
use axum::extract::State;
use axum::http::StatusCode;
use axum::http::header::SET_COOKIE;
use axum::response::{IntoResponse, Redirect, Response};
use serde::Deserialize;
use uuid::Uuid;

use super::session::{self, WebSession};
use super::{PageError, render};
use crate::audit::{Actor, Caller};
use crate::auth::password;
use crate::problem::SignInRefusal;
use crate::state::AppState;

#[derive(Template, Default)]
#[template(path = "sign_in.html")]
struct SignInPage {
    address: String,
    error: Option<String>,
}

pub async fn form() -> Response {
    render(&SignInPage::default())
}

#[derive(Deserialize)]
pub struct PasswordSignIn {
    address: String,
    password: String,
}

/// Signs in with the sign-in address and password.
pub async fn with_password(
    State(state): State<AppState>,
    caller: Caller,
    earlier: Option<WebSession>,
    Form(form): Form<PasswordSignIn>,
) -> Result<Response, PageError> {
    let user_id = match password::check(&state, &caller, &form.address, &form.password).await {
        Ok(user_id) => user_id,
        Err(problem) => {
            let (status, error) = match problem.sign_in_refusal() {
                Some(SignInRefusal::Wait(seconds)) => {
                    let minutes = seconds.div_ceil(60).max(1);
                    let unit = if minutes == 1 { "minute" } else { "minutes" };
                    (
                        StatusCode::TOO_MANY_REQUESTS,
                        format!("Too many wrong guesses. Try again in {minutes} {unit}."),
                    )
                }
                Some(SignInRefusal::Wrong) => (
                    StatusCode::UNAUTHORIZED,
                    "That address or password isn't right.".to_owned(),
                ),
                None if problem.is_unavailable() => return Err(PageError::UNAVAILABLE),
                None => return Err(PageError::internal("password sign-in failed on our side")),
            };
            let page = SignInPage {
                address: form.address.trim().to_owned(),
                error: Some(error),
            };
            return Ok((status, render(&page)).into_response());
        }
    };
    let session_id = Uuid::now_v7();
    let acting = Actor::web_session(user_id, session_id).by(&caller);
    let mut tx = state.db.begin().await?;
    let cookie = session::start(&mut tx, &acting, session_id, user_id, earlier).await?;
    tx.commit().await?;
    Ok(([(SET_COOKIE, cookie)], Redirect::to("/")).into_response())
}
