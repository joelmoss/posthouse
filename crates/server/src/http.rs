//! The HTTP routes: the API and, later, the website.

use axum::Router;
use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::get;
use sqlx::PgPool;
use std::time::Duration;

pub fn router(db: PgPool) -> Router {
    Router::new().route("/health", get(health)).with_state(db)
}

/// For monitoring: healthy while Postgres answers within two seconds.
async fn health(State(db): State<PgPool>) -> StatusCode {
    let answer = tokio::time::timeout(Duration::from_secs(2), sqlx::query("SELECT 1").execute(&db));
    match answer.await {
        Ok(Ok(_)) => StatusCode::OK,
        _ => StatusCode::SERVICE_UNAVAILABLE,
    }
}
