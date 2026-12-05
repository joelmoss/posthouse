//! The file Apple's devices fetch to let the apps use passkeys for this
//! domain.

use axum::body::{Body, to_bytes};
use axum::http::header::CONTENT_TYPE;
use axum::http::{Request, StatusCode};
use posthouse_server::http::router;
use posthouse_server::state::{AppState, Settings};
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;

#[tokio::test]
async fn names_the_mac_app_for_passkeys() {
    // The file needs no database.
    let db = PgPool::connect_lazy("postgres://posthouse@127.0.0.1:1/none").unwrap();
    let request = Request::get("/.well-known/apple-app-site-association")
        .body(Body::empty())
        .unwrap();

    let response = router(AppState::new(db, Settings::default()).unwrap())
        .oneshot(request)
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[CONTENT_TYPE], "application/json");
    let body = to_bytes(response.into_body(), 4096).await.unwrap();
    let file: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        file,
        json!({ "webcredentials": { "apps": ["B898J443L9.email.posthouse.mac"] } })
    );
}
