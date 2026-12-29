//! What the API tests share: the app as a client sees it, and Users to sign in.
#![allow(dead_code)]

pub mod admin;
pub mod checks;
pub mod device;
pub mod live;
pub mod mail;
pub mod operator;
pub mod passkey;
pub mod postfix;
pub mod reports;
pub mod reviews;
pub mod sender;
pub mod web;

use axum::Router;
use axum::body::Body;
use axum::extract::connect_info::MockConnectInfo;
use axum::http::{HeaderMap, Request, StatusCode};
use http_body_util::BodyExt;
use posthouse_server::auth::password;
use posthouse_server::http::router;
use posthouse_server::state::{AppState, Settings};
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool};
use std::net::SocketAddr;
use tower::ServiceExt;
use uuid::Uuid;

/// Where requests come from unless a test says otherwise: not this machine,
/// so the server ignores any X-Forwarded-For.
pub const CALLER: ([u8; 4], u16) = ([203, 0, 113, 7], 50000);

pub const APP_VERSION: &str = "mac 1.0.0 (1)";

/// Waits for the next day to begin, by the database's clock and in UTC, if it is about to. For a
/// test that needs everything it does to be on one day.
pub async fn stay_within_a_day(db: &PgPool) {
    let left: f64 = sqlx::query_scalar(
        "SELECT extract(epoch FROM date_trunc('day', clock_timestamp(), 'UTC')
                                   + interval '1 day' - clock_timestamp())::float8",
    )
    .fetch_one(db)
    .await
    .unwrap();
    if left < 30.0 {
        tokio::time::sleep(std::time::Duration::from_secs_f64(left + 0.1)).await;
    }
}

pub fn app(db: PgPool) -> Router {
    app_with(db, Settings::default(), CALLER.into())
}

/// The app, its domain checks answered by stand-ins that find every name
/// clean.
pub fn app_with(db: PgPool, settings: Settings, peer: SocketAddr) -> Router {
    let mut state = AppState::new(db, settings).expect("valid settings");
    let stand_ins = checks::StandIns::default();
    state.checks = stand_ins.checks();
    state.storage = stand_ins.storage();
    router(state).layer(MockConnectInfo(peer))
}

/// The app, its domain checks answered by these stand-ins.
pub fn app_checked(db: PgPool, stand_ins: &checks::StandIns) -> Router {
    let mut state = AppState::new(db, Settings::default()).expect("valid settings");
    state.checks = stand_ins.checks();
    state.storage = stand_ins.storage();
    router(state).layer(MockConnectInfo(SocketAddr::from(CALLER)))
}

/// The app for a state a test also uses directly, its domain checks
/// answered by stand-ins that find every name clean.
pub fn app_for(mut state: AppState) -> Router {
    let stand_ins = checks::StandIns::default();
    state.checks = stand_ins.checks();
    state.storage = stand_ins.storage();
    router(state).layer(MockConnectInfo(SocketAddr::from(CALLER)))
}

pub struct Response {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: Value,
}

impl Response {
    /// The problem type, after `/problems/`.
    pub fn problem(&self) -> &str {
        self.body["type"]
            .as_str()
            .and_then(|t| t.strip_prefix("https://posthouse.email/problems/"))
            .unwrap_or_else(|| panic!("not a problem: {}", self.body))
    }
}

pub async fn send(app: &Router, request: Request<Body>) -> Response {
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let body = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| panic!("not JSON ({status}): {}", String::from_utf8_lossy(&bytes)))
    };
    Response {
        status,
        headers,
        body,
    }
}

/// A request as the Mac app sends it.
pub fn request(method: &str, path: &str) -> axum::http::request::Builder {
    Request::builder()
        .method(method)
        .uri(path)
        .header("posthouse-app", APP_VERSION)
}

pub async fn post(app: &Router, path: &str, body: Value) -> Response {
    let request = request("POST", path)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    send(app, request).await
}

pub async fn get_signed_in(app: &Router, path: &str, access_token: &str) -> Response {
    let request = request("GET", path)
        .header("authorization", format!("Bearer {access_token}"))
        .body(Body::empty())
        .unwrap();
    send(app, request).await
}

/// A User signed in with their password: the app, their ID and the access
/// token.
pub async fn signed_in_user(db: &PgPool) -> (Router, Uuid, String) {
    let user = user(db, ADDRESS, Some(PASSWORD)).await;
    let app = app(db.clone());
    let response = sign_in_with_password(&app).await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.body);
    let token = response.body["access_token"].as_str().unwrap().to_owned();
    (app, user, token)
}

pub async fn post_signed_in(app: &Router, path: &str, access_token: &str) -> Response {
    let request = request("POST", path)
        .header("authorization", format!("Bearer {access_token}"))
        .body(Body::empty())
        .unwrap();
    send(app, request).await
}

pub fn device() -> Value {
    json!({ "name": "Joel's MacBook Pro", "platform": "mac" })
}

/// A connection of its own for a test's setup, acting as an operator would
/// in a fix made by hand. It never goes back to the pool, so the server's
/// own writes still have to name who is acting.
pub async fn setup(db: &PgPool) -> PgConnection {
    let mut conn = db.acquire().await.unwrap().detach();
    sqlx::query("SET posthouse.actor = 'operator: test setup'")
        .execute(&mut conn)
        .await
        .unwrap();
    conn
}

pub async fn user(db: &PgPool, sign_in_address: &str, password: Option<&str>) -> Uuid {
    let hash = match password {
        Some(password) => Some(password::hash_password(password).await),
        None => None,
    };
    sqlx::query_scalar(
        "INSERT INTO users (sign_in_address, password_hash) VALUES ($1, $2) RETURNING id",
    )
    .bind(sign_in_address)
    .bind(hash)
    .fetch_one(&mut setup(db).await)
    .await
    .unwrap()
}

pub const ADDRESS: &str = "joel@example.net";
pub const PASSWORD: &str = "correct horse battery staple";

pub async fn sign_in_with_password(app: &Router) -> Response {
    post(
        app,
        "/v1/auth/password",
        json!({ "sign_in_address": ADDRESS, "password": PASSWORD, "device": device() }),
    )
    .await
}
