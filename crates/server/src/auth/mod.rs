//! Signing in: passwords, passkeys, and the token pairs Devices hold.

pub mod guard;
pub mod limits;
pub mod passkeys;
pub mod password;
pub mod tokens;

use crate::state::AppState;
use axum::Router;
use axum::routing::post;

/// The sign-in calls, under `/v1/auth`.
pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/password", post(password::sign_in))
        .route("/passkey/begin", post(passkeys::begin_sign_in))
        .route("/passkey/finish", post(passkeys::finish_sign_in))
        .route("/refresh", post(tokens::refresh))
        .route("/sign-out", post(tokens::sign_out))
}
