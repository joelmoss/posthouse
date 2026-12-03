//! The health check that monitoring calls.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use posthouse_server::db::MIGRATOR;
use posthouse_server::http::router;
use posthouse_server::state::{AppState, Settings};
use sqlx::PgPool;
use std::time::Duration;
use tower::ServiceExt;

async fn health(db: PgPool) -> StatusCode {
    let request = Request::get("/health").body(Body::empty()).unwrap();
    router(AppState::new(db, Settings::default()).unwrap())
        .oneshot(request)
        .await
        .unwrap()
        .status()
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn healthy_when_postgres_answers(db: PgPool) {
    assert_eq!(health(db).await, StatusCode::OK);
}

#[tokio::test]
async fn unhealthy_within_seconds_when_postgres_does_not_answer() {
    // Nothing listens on port 1. The pool keeps sqlx's default 30-second wait
    // for a connection, longer than a monitor waits.
    let db = PgPool::connect_lazy("postgres://posthouse@127.0.0.1:1/none").unwrap();

    let status = tokio::time::timeout(Duration::from_secs(5), health(db))
        .await
        .expect("the health check answers within 5 seconds");

    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
}
