//! `GET /v1/me`: the Workspaces and Mailboxes a User can open
//! (docs/specs/sync-protocol.md, section 3).

use axum::Json;
use axum::extract::State;
use posthouse_protocol::{MailboxSummary, Me, UserSummary, WorkspaceSummary};

use crate::auth::guard::SignedIn;
use crate::history;
use crate::problem::Problem;
use crate::state::AppState;

/// The Workspaces the User is a member of, and the Mailboxes they can open,
/// each with its current version.
pub async fn me(State(state): State<AppState>, signed_in: SignedIn) -> Result<Json<Me>, Problem> {
    let history = history::current(&mut *state.db.acquire().await?).await?;
    let workspaces = sqlx::query_as!(
        WorkspaceSummary,
        "SELECT w.id, w.name FROM workspaces w
         JOIN workspace_members m ON m.workspace_id = w.id
         WHERE m.user_id = $1 ORDER BY w.id",
        signed_in.user_id
    )
    .fetch_all(&state.db)
    .await?;
    let mailboxes = sqlx::query_as!(
        MailboxSummary,
        r#"SELECT m.id, m.workspace_id, m.name, m.version,
                  (SELECT a.local_part || '@' || d.name
                   FROM addresses a JOIN domains d ON d.id = a.domain_id
                   WHERE a.mailbox_id = m.id AND a.is_primary) AS primary_address,
                  ARRAY(SELECT a.local_part || '@' || d.name
                        FROM addresses a JOIN domains d ON d.id = a.domain_id
                        WHERE a.mailbox_id = m.id
                        ORDER BY a.is_primary DESC, 1) AS "addresses!"
           FROM mailboxes m JOIN mailbox_access x ON x.mailbox_id = m.id
           WHERE x.user_id = $1 ORDER BY m.id"#,
        signed_in.user_id
    )
    .fetch_all(&state.db)
    .await?;
    Ok(Json(Me {
        user: UserSummary {
            id: signed_in.user_id,
        },
        history,
        workspaces,
        mailboxes,
    }))
}
