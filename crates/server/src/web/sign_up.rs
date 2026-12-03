//! The sign-up pages: the form, and the offer of a passkey that follows it.

use askama::Template;
use axum::Form;
use axum::extract::State;
use axum::http::StatusCode;
use axum::http::header::SET_COOKIE;
use axum::response::{IntoResponse, Redirect, Response};
use serde::Deserialize;
use uuid::Uuid;

use super::session::{self, WebSession};
use super::{AddPasskeyPage, PageError, render};
use crate::audit::{self, Actor, Caller};
use crate::auth::limits::Key;
use crate::auth::password::hash_password;
use crate::sign_up::{self, Refused, WantedAddress};
use crate::state::AppState;

#[derive(Template, Default)]
#[template(path = "sign_up.html")]
struct SignUpPage {
    address: String,
    address_error: Option<&'static str>,
    password_error: Option<&'static str>,
}

pub async fn form() -> Response {
    render(&SignUpPage::default())
}

#[derive(Deserialize)]
pub struct SignUp {
    address: String,
    password: String,
}

/// Signs someone up, and signs them in on this browser.
pub async fn submit(
    State(state): State<AppState>,
    caller: Caller,
    earlier: Option<WebSession>,
    Form(form): Form<SignUp>,
) -> Result<Response, PageError> {
    match state.limiter.attempt(&[Key::sign_up(caller.ip)]) {
        Ok(attempt) => attempt.keep(),
        Err(_) => {
            return Err(PageError::new(
                StatusCode::TOO_MANY_REQUESTS,
                "Too many sign-ups from your network. Wait a few minutes, then try again.",
            ));
        }
    }
    let address = WantedAddress::parse(&form.address);
    let password = sign_up::check_password(&form.password);
    let address = match (address, password) {
        (Ok(address), Ok(())) => address,
        (address, password) => {
            let page = SignUpPage {
                address: form.address.trim().to_owned(),
                address_error: address.err(),
                password_error: password.err(),
            };
            return Ok((StatusCode::UNPROCESSABLE_ENTITY, render(&page)).into_response());
        }
    };

    let password_hash = hash_password(&form.password).await;
    let actor = Actor::SignUp(caller.ip);
    let mut tx = audit::begin(&state.db, &actor, Some(&caller)).await?;
    let user_id = match sign_up::sign_up(&mut tx, &address, &password_hash).await? {
        Ok(user_id) => user_id,
        Err(Refused::DomainTaken) => {
            let page = SignUpPage {
                address: address.address(),
                address_error: Some(
                    "That domain is already on Posthouse. To get an address there, ask whoever looks after it.",
                ),
                password_error: None,
            };
            return Ok((StatusCode::CONFLICT, render(&page)).into_response());
        }
    };
    let cookie = session::start(&mut tx, &actor, &caller, Uuid::now_v7(), user_id, earlier).await?;
    tx.commit().await?;
    Ok(([(SET_COOKIE, cookie)], Redirect::to("/sign-up/passkey")).into_response())
}

/// Offers a passkey straight after signing up, which the visitor can skip.
pub async fn passkey(_session: WebSession) -> Response {
    render(&AddPasskeyPage {
        after_sign_up: true,
    })
}
