//! Checking the access token that every signed-in request carries.

use axum::extract::FromRequestParts;
use axum::http::header::AUTHORIZATION;
use axum::http::request::Parts;
use uuid::Uuid;

use super::tokens::digest;
use crate::problem::Problem;
use crate::state::AppState;

/// The Device and User behind a request's access token. A request without a
/// current access token answers `unauthorized`, and the app refreshes.
pub struct SignedIn {
    pub user_id: Uuid,
    pub device_id: Uuid,
}

impl FromRequestParts<AppState> for SignedIn {
    type Rejection = Problem;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, Problem> {
        let token = parts
            .headers
            .get(AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.split_once(' '))
            // The scheme's case doesn't matter (RFC 9110, section 11.1).
            .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
            .map(|(_, token)| token.trim())
            .ok_or_else(Problem::unauthorized)?;
        let signed_in = sqlx::query!(
            "SELECT d.id AS device_id, d.user_id
             FROM access_tokens a JOIN devices d ON d.id = a.device_id
             WHERE a.hash = $1 AND a.expires_at > now()",
            digest(token)
        )
        .fetch_optional(&state.db)
        .await?
        .ok_or_else(Problem::unauthorized)?;
        super::tokens::mark_seen(&state.db, signed_in.device_id).await?;
        Ok(Self {
            user_id: signed_in.user_id,
            device_id: signed_in.device_id,
        })
    }
}
