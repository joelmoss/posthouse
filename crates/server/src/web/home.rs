//! The signed-in home page, and signing out.

use askama::Template;
use axum::extract::State;
use axum::http::header::SET_COOKIE;
use axum::response::{IntoResponse, Redirect, Response};

use super::session::{self, WebSession};
use super::{PageError, render};
use crate::audit::Caller;
use crate::state::AppState;

/// A Domain's stage, as stored.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Stage {
    Unverified,
    Verified,
    SendingReady,
    Receiving,
}

impl Stage {
    fn parse(stored: &str) -> Option<Self> {
        match stored {
            "unverified" => Some(Self::Unverified),
            "verified" => Some(Self::Verified),
            "sending_ready" => Some(Self::SendingReady),
            "receiving" => Some(Self::Receiving),
            _ => None,
        }
    }

    /// As the glossary names it.
    fn name(self) -> &'static str {
        match self {
            Self::Unverified => "Unverified",
            Self::Verified => "Verified",
            Self::SendingReady => "Sending-ready",
            Self::Receiving => "Receiving",
        }
    }
}

struct DomainRow {
    name: String,
    stage: Stage,
}

#[derive(Template)]
#[template(path = "home.html")]
struct HomePage {
    sign_in_address: String,
    domains: Vec<DomainRow>,
    any_unverified: bool,
    passkeys: i64,
}

pub async fn home(
    State(state): State<AppState>,
    session: WebSession,
) -> Result<Response, PageError> {
    let mut conn = state.db.acquire().await?;
    let user = sqlx::query!(
        r#"SELECT u.sign_in_address,
                  (SELECT count(*) FROM passkeys p WHERE p.user_id = u.id) AS "passkeys!"
           FROM users u WHERE u.id = $1"#,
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
    .map(|row| {
        // The database allows only the four stages.
        let stage = Stage::parse(&row.stage)
            .ok_or_else(|| PageError::internal(format!("unknown Domain stage {}", row.stage)))?;
        Ok(DomainRow {
            name: row.name,
            stage,
        })
    })
    .collect::<Result<Vec<_>, PageError>>()?;
    Ok(render(&HomePage {
        sign_in_address: user.sign_in_address,
        passkeys: user.passkeys,
        any_unverified: domains
            .iter()
            .any(|domain| domain.stage == Stage::Unverified),
        domains,
    }))
}

/// Ends this browser's session, if it has one, and forgets its cookie.
pub async fn sign_out(
    State(state): State<AppState>,
    caller: Caller,
    session: Option<WebSession>,
) -> Result<Response, PageError> {
    if let Some(session) = session {
        let mut tx = state.db.begin().await?;
        session::end(&mut tx, &session.actor().by(&caller), &session).await?;
        tx.commit().await?;
    }
    Ok(([(SET_COOKIE, session::cleared())], Redirect::to("/sign-in")).into_response())
}
