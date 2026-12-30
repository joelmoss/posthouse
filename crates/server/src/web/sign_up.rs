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
use crate::checks::dbl;
use crate::mailbox_name::MailboxName;
use crate::sign_up::{self, Refused, WantedAddress};
use crate::state::AppState;

#[derive(Template, Default)]
#[template(path = "sign_up.html")]
struct SignUpPage {
    name: String,
    name_error: Option<&'static str>,
    address: String,
    address_error: Option<&'static str>,
    /// The name on Spamhaus's blocklist, when that refused the sign-up.
    blocklisted: Option<String>,
    password_error: Option<&'static str>,
}

impl SignUpPage {
    fn address_invalid(&self) -> bool {
        self.address_error.is_some() || self.blocklisted.is_some()
    }
}

pub async fn form() -> Response {
    render(&SignUpPage::default())
}

#[derive(Deserialize)]
pub struct SignUp {
    /// None from a form that was open since before it asked for one.
    #[serde(default)]
    name: String,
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
    let name = MailboxName::parse(&form.name);
    let address = WantedAddress::parse(&form.address);
    let password = sign_up::check_password(&form.password);
    let (name, address) = match (name, address, password) {
        (Ok(name), Ok(address), Ok(())) => (name, address),
        (name, address, password) => {
            let page = SignUpPage {
                name: form.name.trim().to_owned(),
                name_error: name.err(),
                address: form.address.trim().to_owned(),
                address_error: address.err(),
                blocklisted: None,
                password_error: password.err(),
            };
            return Ok((StatusCode::UNPROCESSABLE_ENTITY, render(&page)).into_response());
        }
    };

    // The blocklist is looked up while the password is hashed, and before
    // the sign-up's transaction, so a slow lookup holds no lock.
    let (password_hash, dbl) = tokio::join!(
        hash_password(&form.password),
        dbl::look_up(&state.checks, &address.domain)
    );
    let acting = Actor::SignUp(caller.ip).by(&caller);
    let mut tx = audit::begin(&state.db, &acting).await?;
    let user_id = match sign_up::sign_up(&mut tx, &name, &address, &password_hash, &dbl).await? {
        Ok(user_id) => user_id,
        Err(refused) => {
            let (status, address_error, blocklisted) = match refused {
                Refused::DomainTaken => (
                    StatusCode::CONFLICT,
                    Some(
                        "That domain is already on Posthouse. To get an address there, ask whoever looks after it.",
                    ),
                    None,
                ),
                Refused::Blocklisted(name) => (StatusCode::UNPROCESSABLE_ENTITY, None, Some(name)),
            };
            let page = SignUpPage {
                name: name.as_str().to_owned(),
                name_error: None,
                address: address.address(),
                address_error,
                blocklisted,
                password_error: None,
            };
            return Ok((status, render(&page)).into_response());
        }
    };
    let cookie = session::start(&mut tx, &acting, Uuid::now_v7(), user_id, earlier).await?;
    tx.commit().await?;
    Ok(([(SET_COOKIE, cookie)], Redirect::to("/sign-up/passkey")).into_response())
}

/// Offers a passkey straight after signing up, which the visitor can skip.
/// Either way, they go on to their Domain's records page.
pub async fn passkey(
    State(state): State<AppState>,
    session: WebSession,
) -> Result<Response, PageError> {
    let domain_id = sqlx::query_scalar!(
        "SELECT d.id FROM domains d
         JOIN workspace_members m ON m.workspace_id = d.workspace_id
         WHERE m.user_id = $1 ORDER BY d.created_at LIMIT 1",
        session.user_id
    )
    .fetch_optional(&state.db)
    .await?;
    let next = domain_id.map_or_else(|| "/".into(), |id| format!("/domains/{id}"));
    Ok(render(&AddPasskeyPage {
        after_sign_up: true,
        next,
    }))
}
