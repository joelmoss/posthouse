//! The page that shows a Mailbox's name, and changes it. Only Users with access to the Mailbox can
//! open it.

use askama::Template;
use axum::Form;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use serde::Deserialize;
use uuid::Uuid;

use super::session::WebSession;
use super::{PageError, render};
use crate::audit::Caller;
use crate::mailbox_name::{self, MailboxName, Named};
use crate::state::AppState;

#[derive(Template)]
#[template(path = "mailbox.html")]
struct MailboxPage {
    id: Uuid,
    /// Its primary Address, if it has one.
    address: Option<String>,
    /// The name it has, or what was typed.
    name: String,
    error: Option<&'static str>,
}

fn not_found() -> PageError {
    PageError::new(StatusCode::NOT_FOUND, "We couldn't find that mailbox.")
}

async fn find(
    state: &AppState,
    session: &WebSession,
    id: &str,
) -> Result<(Uuid, Named), PageError> {
    let id = id.parse().map_err(|_| not_found())?;
    let mailbox = mailbox_name::find(&state.db, session.user_id, id).await?;
    Ok((id, mailbox.ok_or_else(not_found)?))
}

pub async fn page(
    State(state): State<AppState>,
    session: WebSession,
    Path(id): Path<String>,
) -> Result<Response, PageError> {
    let (id, mailbox) = find(&state, &session, &id).await?;
    Ok(render(&MailboxPage {
        id,
        address: mailbox.address,
        name: mailbox.name.unwrap_or_default(),
        error: None,
    }))
}

#[derive(Deserialize)]
pub struct Rename {
    #[serde(default)]
    name: String,
}

pub async fn rename(
    State(state): State<AppState>,
    caller: Caller,
    session: WebSession,
    Path(id): Path<String>,
    Form(form): Form<Rename>,
) -> Result<Response, PageError> {
    // Before the name is looked at, so that nobody else learns that there is such a Mailbox.
    let (id, mailbox) = find(&state, &session, &id).await?;
    let name = match MailboxName::parse(&form.name) {
        Ok(name) => name,
        Err(error) => {
            let page = MailboxPage {
                id,
                address: mailbox.address,
                name: form.name.trim().to_owned(),
                error: Some(error),
            };
            return Ok((StatusCode::UNPROCESSABLE_ENTITY, render(&page)).into_response());
        }
    };
    let acting = session.actor().by(&caller);
    if !mailbox_name::change(&state.db, &acting, session.user_id, id, &name).await? {
        return Err(not_found());
    }
    Ok(Redirect::to("/").into_response())
}
