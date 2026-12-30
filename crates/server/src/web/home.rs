//! The signed-in home page, and signing out.

use askama::Template;
use axum::extract::State;
use axum::http::header::SET_COOKIE;
use axum::response::{IntoResponse, Redirect, Response};

use uuid::Uuid;

use super::session::{self, WebSession};
use super::{PageError, render};
use crate::audit::Caller;
use crate::checks::records::Stage;
use crate::state::AppState;

struct DomainRow {
    id: Uuid,
    name: String,
    stage: Stage,
    /// Another Workspace has proved the name.
    taken: bool,
    /// The stage it last dropped back from, until it climbs again.
    dropped_from: Option<Stage>,
}

impl DomainRow {
    fn stage_name(&self) -> &'static str {
        self.stage.name()
    }
}

/// A Mailbox that the User has access to.
struct MailboxRow {
    id: Uuid,
    /// Its primary Address, if it has one.
    address: Option<String>,
    name: Option<String>,
}

impl MailboxRow {
    fn address(&self) -> &str {
        self.address.as_deref().unwrap_or("A mailbox of yours")
    }
}

#[derive(Template)]
#[template(path = "home.html")]
struct HomePage {
    sign_in_address: String,
    domains: Vec<DomainRow>,
    mailboxes: Vec<MailboxRow>,
    any_unverified: bool,
    passkeys: i64,
    workspaces: i64,
}

pub async fn home(
    State(state): State<AppState>,
    session: WebSession,
) -> Result<Response, PageError> {
    let mut conn = state.db.acquire().await?;
    let user = sqlx::query!(
        r#"SELECT u.sign_in_address,
                  (SELECT count(*) FROM passkeys p WHERE p.user_id = u.id) AS "passkeys!",
                  (SELECT count(*) FROM workspace_members m WHERE m.user_id = u.id)
                      AS "workspaces!"
           FROM users u WHERE u.id = $1"#,
        session.user_id
    )
    .fetch_one(&mut *conn)
    .await?;
    let domains = sqlx::query!(
        r#"SELECT d.id, d.name, d.stage, d.dropped_from,
                  d.stage = 'unverified' AND EXISTS (
                      SELECT 1 FROM domains o
                      WHERE o.name = d.name AND o.id <> d.id AND o.stage <> 'unverified'
                  ) AS "taken!"
           FROM domains d
           JOIN workspace_members m ON m.workspace_id = d.workspace_id
           WHERE m.user_id = $1 ORDER BY d.name"#,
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
            id: row.id,
            name: row.name,
            stage,
            taken: row.taken,
            dropped_from: row.dropped_from.as_deref().and_then(Stage::parse),
        })
    })
    .collect::<Result<Vec<_>, PageError>>()?;
    let mailboxes = sqlx::query_as!(
        MailboxRow,
        r#"SELECT m.id, m.name,
                  (SELECT a.local_part || '@' || d.name
                   FROM addresses a JOIN domains d ON d.id = a.domain_id
                   WHERE a.mailbox_id = m.id AND a.is_primary) AS address
           FROM mailboxes m JOIN mailbox_access x ON x.mailbox_id = m.id
           WHERE x.user_id = $1 ORDER BY 3, m.id"#,
        session.user_id
    )
    .fetch_all(&mut *conn)
    .await?;
    Ok(render(&HomePage {
        sign_in_address: user.sign_in_address,
        mailboxes,
        passkeys: user.passkeys,
        workspaces: user.workspaces,
        any_unverified: domains
            .iter()
            .any(|domain| domain.stage == Stage::Unverified && !domain.taken),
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
