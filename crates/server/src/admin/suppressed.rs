//! The addresses a Workspace can't send to, and clearing one (docs/sending-mail.md, "Suppressed
//! addresses").
//!
//! Each is somebody a message was to. It is shown in the list here and nowhere else: a page's
//! address, a form, a log and the audit trail name it by its row's ID.

use askama::Template;
use axum::extract::rejection::{FormRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use axum::{Extension, Form};
use serde::Deserialize;
use sqlx::PgConnection;
use uuid::Uuid;

use super::{Operator, REASON_LENGTH, TIMES, wrong_with_reason};
use crate::sending;
use crate::state::AppState;
use crate::suppressed::{self, Suppressed, Which};
use crate::web::{PageError, render};

/// How many addresses a page holds.
const PAGE: i64 = 50;

/// A page of a Workspace's.
struct Listed {
    workspace_id: Uuid,
    workspace: String,
    addresses: Vec<Suppressed>,
    page: u32,
    more: bool,
}

/// One that wasn't cleared, for what was wrong with the reason.
struct Refused {
    id: Uuid,
    reason: String,
    error: String,
}

#[derive(Default, Template)]
#[template(path = "admin/suppressed.html")]
struct SuppressedPage {
    /// The Workspace asked for, as it was typed.
    asked: String,
    /// What is wrong with it.
    error: Option<&'static str>,
    listed: Option<Listed>,
    refused: Option<Refused>,
    /// Whether one was just cleared.
    done: bool,
    /// Whether the one to clear was gone, so nothing was changed.
    already: bool,
}

impl SuppressedPage {
    fn refused_for(&self, id: &Uuid) -> Option<&Refused> {
        self.refused.as_ref().filter(|refused| refused.id == *id)
    }

    fn reason_length(&self) -> usize {
        REASON_LENGTH
    }
}

/// A page of the Workspace's, or nothing if there is no such Workspace.
async fn find(
    conn: &mut PgConnection,
    workspace_id: Uuid,
    page: u32,
) -> sqlx::Result<Option<Listed>> {
    let Some(workspace) =
        sqlx::query_scalar!("SELECT name FROM workspaces WHERE id = $1", workspace_id)
            .fetch_optional(&mut *conn)
            .await?
    else {
        return Ok(None);
    };
    let offset = i64::from(page - 1) * PAGE;
    // One more than a page holds, to know if there are more.
    let mut addresses = suppressed::page(conn, workspace_id, Some(PAGE + 1), offset, TIMES).await?;
    let more = addresses.len() as i64 > PAGE;
    addresses.truncate(PAGE as usize);
    Ok(Some(Listed {
        workspace_id,
        workspace,
        addresses,
        page,
        more,
    }))
}

#[derive(Deserialize)]
pub struct ListQuery {
    #[serde(default)]
    workspace: String,
    page: Option<u32>,
    #[serde(default)]
    done: bool,
}

pub async fn list(
    State(state): State<AppState>,
    query: Result<Query<ListQuery>, QueryRejection>,
) -> Result<Response, PageError> {
    let Query(query) = query
        .map_err(|_| PageError::new(StatusCode::BAD_REQUEST, "That page address isn't right."))?;
    // Postgres can't take a NUL.
    let asked = query.workspace.trim().replace('\0', "");
    if asked.is_empty() {
        return Ok(render(&SuppressedPage::default()));
    }
    let refuse = |asked, error| {
        let page = SuppressedPage {
            asked,
            error: Some(error),
            ..Default::default()
        };
        Ok((StatusCode::UNPROCESSABLE_ENTITY, render(&page)).into_response())
    };
    if asked.contains('@') {
        // Not shown again, so that nobody sends it once more. The form keeps a browser from it.
        return refuse(
            String::new(),
            "Give the Domain alone, or the Workspace's ID, with no address.",
        );
    }
    let mut conn = state.db.acquire().await?;
    let listed = match sending::find_workspace(&mut conn, &asked).await? {
        Some(id) => find(&mut conn, id, query.page.unwrap_or(1).max(1)).await?,
        None => None,
    };
    if listed.is_none() {
        return refuse(
            asked,
            "No Workspace has that ID, or has that Domain past Unverified.",
        );
    }
    Ok(render(&SuppressedPage {
        asked,
        listed,
        done: query.done,
        ..Default::default()
    }))
}

#[derive(Deserialize)]
pub struct ClearForm {
    workspace: Uuid,
    /// The page it was on.
    page: u32,
    #[serde(default)]
    reason: String,
}

/// Lets the Workspace send to an address again, for the reason given.
pub async fn clear(
    State(state): State<AppState>,
    Extension(operator): Extension<Operator>,
    Path(id): Path<Uuid>,
    form: Result<Form<ClearForm>, FormRejection>,
) -> Result<Response, PageError> {
    let Form(form) =
        form.map_err(|_| PageError::new(StatusCode::BAD_REQUEST, "We couldn't read that form."))?;
    let workspace_id = form.workspace;
    let mut page = form.page.max(1);
    let reason = form.reason.trim();
    let error = wrong_with_reason(reason, "Say why you're clearing it.").or_else(|| {
        // The audit trail keeps the reason, and must never say who a message was to.
        reason.contains('@').then(|| {
            "Give a reason with no address in it, since the audit trail keeps it.".to_owned()
        })
    });
    if error.is_none() {
        let acting = operator.acting(reason);
        if suppressed::clear(&state.db, workspace_id, Which::Id(id), &acting).await? {
            let list = format!("/suppressed?workspace={workspace_id}&page={page}&done=true");
            return Ok(Redirect::to(&list).into_response());
        }
    }
    let mut conn = state.db.acquire().await?;
    let mut refused = None;
    if let Some(error) = error
        && let Some(before) = suppressed::position(&mut conn, workspace_id, id).await?
    {
        // Others may have been cleared since, so it may be on another page by now.
        page = u32::try_from(before / PAGE + 1).unwrap_or(page);
        refused = Some(Refused {
            id,
            reason: reason.to_owned(),
            error,
        });
    }
    let listed = find(&mut conn, workspace_id, page).await?.ok_or_else(|| {
        PageError::new(StatusCode::NOT_FOUND, "There's no such Workspace any more.")
    })?;
    // What happened matters more than what is wrong with the reason.
    let already = refused.is_none();
    let page = SuppressedPage {
        asked: workspace_id.to_string(),
        listed: Some(listed),
        refused,
        already,
        ..Default::default()
    };
    let status = match already {
        true => StatusCode::CONFLICT,
        false => StatusCode::UNPROCESSABLE_ENTITY,
    };
    Ok((status, render(&page)).into_response())
}
