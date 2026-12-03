//! The signed-in home page, and signing out.

use askama::Template;
use axum::extract::State;
use axum::http::header::SET_COOKIE;
use axum::response::{IntoResponse, Redirect, Response};

use super::session::{self, WebSession};
use super::{PageError, render};
use crate::state::AppState;

struct DomainRow {
    name: String,
    stage: &'static str,
}

#[derive(Template)]
#[template(path = "home.html")]
struct HomePage {
    sign_in_address: String,
    domains: Vec<DomainRow>,
    any_unverified: bool,
}

/// A Domain stage, as the glossary names it.
fn stage_name(stage: &str) -> &'static str {
    match stage {
        "verified" => "Verified",
        "sending_ready" => "Sending-ready",
        "receiving" => "Receiving",
        _ => "Unverified",
    }
}

pub async fn home(
    State(state): State<AppState>,
    session: WebSession,
) -> Result<Response, PageError> {
    let mut conn = state.db.acquire().await?;
    let sign_in_address = sqlx::query_scalar!(
        "SELECT sign_in_address FROM users WHERE id = $1",
        session.user_id
    )
    .fetch_one(&mut *conn)
    .await?;
    let domains = sqlx::query!(
        "SELECT d.name, d.stage FROM domains d
         JOIN workspace_members m ON m.workspace_id = d.workspace_id
         WHERE m.user_id = $1 ORDER BY d.name",
        session.user_id
    )
    .fetch_all(&mut *conn)
    .await?
    .into_iter()
    .map(|row| DomainRow {
        stage: stage_name(&row.stage),
        name: row.name,
    })
    .collect::<Vec<_>>();
    Ok(render(&HomePage {
        sign_in_address,
        any_unverified: domains.iter().any(|domain| domain.stage == "Unverified"),
        domains,
    }))
}

/// Ends this browser's session, if it has one, and forgets its cookie.
pub async fn sign_out(
    State(state): State<AppState>,
    session: Option<WebSession>,
) -> Result<Response, PageError> {
    if let Some(session) = session {
        let mut conn = state.db.acquire().await?;
        session::end(&mut conn, session.id).await?;
    }
    Ok(([(SET_COOKIE, session::cleared())], Redirect::to("/sign-in")).into_response())
}
