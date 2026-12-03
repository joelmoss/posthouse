//! What every API request must be, and how long a caller waits after too many
//! failed sign-ins.

mod common;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use common::*;
use posthouse_server::auth::limits::Limits;
use posthouse_server::db::MIGRATOR;
use posthouse_server::state::Settings;
use serde_json::{Value, json};
use sqlx::PgPool;
use std::net::SocketAddr;
use std::time::Duration;

fn sign_in_body(device: Value) -> Value {
    json!({ "recovery_address": ADDRESS, "password": PASSWORD, "device": device })
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn every_api_request_names_the_app_and_its_version(db: PgPool) {
    user(&db, ADDRESS, Some(PASSWORD)).await;
    let app = app(db);

    for header in [
        None,
        Some("mac"),
        Some("mac 1.4 (212)"),
        Some("android 1.4.0 (212)"),
    ] {
        let mut request =
            Request::post("/v1/auth/password").header("content-type", "application/json");
        if let Some(header) = header {
            request = request.header("posthouse-app", header);
        }
        let response = send(
            &app,
            request
                .body(Body::from(sign_in_body(device()).to_string()))
                .unwrap(),
        )
        .await;

        assert_eq!(response.status, StatusCode::BAD_REQUEST, "{header:?}");
        assert_eq!(response.problem(), "bad-request", "{header:?}");
    }
    let ios = Request::post("/v1/auth/password")
        .header("content-type", "application/json")
        .header("posthouse-app", "ios 2.0.1 (7)")
        .body(Body::from(sign_in_body(device()).to_string()))
        .unwrap();
    assert_eq!(send(&app, ios).await.status, StatusCode::OK);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_request_that_does_not_match_the_api_is_a_bad_request(db: PgPool) {
    user(&db, ADDRESS, Some(PASSWORD)).await;
    let app = app(db);
    let malformed = request("POST", "/v1/auth/password")
        .header("content-type", "application/json")
        .body(Body::from("{ not json"))
        .unwrap();

    let responses = [
        send(&app, malformed).await,
        post(
            &app,
            "/v1/auth/password",
            sign_in_body(json!({ "name": "", "platform": "mac" })),
        )
        .await,
        post(
            &app,
            "/v1/auth/password",
            sign_in_body(json!({ "name": "   ", "platform": "mac" })),
        )
        .await,
        post(
            &app,
            "/v1/auth/password",
            sign_in_body(json!({ "name": "x".repeat(101), "platform": "mac" })),
        )
        .await,
        post(
            &app,
            "/v1/auth/password",
            sign_in_body(json!({ "name": "Pixel", "platform": "android" })),
        )
        .await,
    ];

    for response in responses {
        assert_eq!(
            response.status,
            StatusCode::BAD_REQUEST,
            "{}",
            response.body
        );
        assert_eq!(response.problem(), "bad-request");
    }
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_request_body_over_64_kb_is_too_large(db: PgPool) {
    let app = app(db);
    let body = sign_in_body(json!({ "name": "x".repeat(70_000), "platform": "mac" }));

    let response = post(&app, "/v1/auth/password", body).await;

    assert_eq!(response.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(response.problem(), "too-large");
}

fn tight_limits() -> Settings {
    Settings {
        limits: Limits {
            per_recovery_address: 2,
            per_ip: 3,
            window: Duration::from_secs(60),
            ..Limits::default()
        },
        ..Settings::default()
    }
}

async fn wrong_password(app: &axum::Router, address: &str) -> Response {
    post(
        app,
        "/v1/auth/password",
        json!({ "recovery_address": address, "password": "wrong", "device": device() }),
    )
    .await
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn too_many_failures_for_one_address_make_it_wait(db: PgPool) {
    user(&db, ADDRESS, Some(PASSWORD)).await;
    let app = app_with(db, tight_limits(), CALLER.into());
    wrong_password(&app, ADDRESS).await;
    wrong_password(&app, ADDRESS).await;

    // Even the right password waits until the window ends.
    let response = sign_in_with_password(&app).await;

    assert_eq!(response.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(response.problem(), "rate-limited");
    let wait: u64 = response.headers["retry-after"]
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!((1..=61).contains(&wait), "{wait}");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn too_many_failures_from_one_ip_address_make_it_wait(db: PgPool) {
    user(&db, ADDRESS, Some(PASSWORD)).await;
    let app = app_with(db, tight_limits(), CALLER.into());
    for address in ["a@example.net", "b@example.net", "c@example.net"] {
        wrong_password(&app, address).await;
    }

    let response = sign_in_with_password(&app).await;

    assert_eq!(response.problem(), "rate-limited");
}

/// A wrong guess for the address, as Caddy passes it on from the IP address.
fn forwarded(ip: &str, address: &str) -> Request<Body> {
    request("POST", "/v1/auth/password")
        .header("content-type", "application/json")
        .header("x-forwarded-for", ip)
        .body(Body::from(
            json!({ "recovery_address": address, "password": "wrong", "device": device() })
                .to_string(),
        ))
        .unwrap()
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn behind_caddy_failures_count_against_the_forwarded_ip_address(db: PgPool) {
    user(&db, ADDRESS, Some(PASSWORD)).await;
    let caddy: SocketAddr = ([127, 0, 0, 1], 40000).into();
    let app = app_with(db, tight_limits(), caddy);
    let from = forwarded;
    for address in ["a@example.net", "b@example.net", "c@example.net"] {
        send(&app, from("198.51.100.1", address)).await;
    }

    let blocked = send(&app, from("198.51.100.1", "d@example.net")).await;
    let other_caller = send(&app, from("198.51.100.2", "d@example.net")).await;

    assert_eq!(blocked.problem(), "rate-limited");
    assert_eq!(other_caller.problem(), "sign-in-failed");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_forwarded_ip_address_from_elsewhere_is_ignored(db: PgPool) {
    user(&db, ADDRESS, Some(PASSWORD)).await;
    let app = app_with(db, tight_limits(), CALLER.into());
    for (n, address) in ["a@example.net", "b@example.net", "c@example.net"]
        .iter()
        .enumerate()
    {
        // A caller can't dodge the limit by claiming to be someone else.
        let spoofed = request("POST", "/v1/auth/password")
            .header("content-type", "application/json")
            .header("x-forwarded-for", format!("198.51.100.{n}"))
            .body(Body::from(
                json!({ "recovery_address": address, "password": "wrong", "device": device() })
                    .to_string(),
            ))
            .unwrap();
        send(&app, spoofed).await;
    }

    assert_eq!(sign_in_with_password(&app).await.problem(), "rate-limited");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn an_unknown_path_or_method_answers_with_a_problem(db: PgPool) {
    let app = app(db);

    let unknown_path = send(
        &app,
        request("GET", "/v1/nothing-here")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    let wrong_method = send(
        &app,
        request("GET", "/v1/auth/password")
            .body(Body::empty())
            .unwrap(),
    )
    .await;

    assert_eq!(unknown_path.status, StatusCode::NOT_FOUND);
    assert_eq!(unknown_path.problem(), "not-found");
    assert_eq!(wrong_method.status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(
        wrong_method.headers["content-type"],
        "application/problem+json"
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn guesses_sent_at_once_still_count_against_the_limit(db: PgPool) {
    user(&db, ADDRESS, Some(PASSWORD)).await;
    let app = app_with(db, tight_limits(), CALLER.into());

    let mut guesses = tokio::task::JoinSet::new();
    for _ in 0..6 {
        let app = app.clone();
        guesses.spawn(async move { wrong_password(&app, ADDRESS).await });
    }
    let responses = guesses.join_all().await;

    let checked = responses
        .iter()
        .filter(|response| response.problem() == "sign-in-failed")
        .count();
    assert_eq!(checked, 2, "only the address's limit of guesses is checked");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn sign_ins_that_succeed_do_not_count_against_the_limit(db: PgPool) {
    user(&db, ADDRESS, Some(PASSWORD)).await;
    let app = app_with(db, tight_limits(), CALLER.into());

    for _ in 0..3 {
        let response = sign_in_with_password(&app).await;
        assert_eq!(response.status, StatusCode::OK, "{}", response.body);
    }
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn an_ipv6_caller_is_counted_by_its_64_block(db: PgPool) {
    let caddy: SocketAddr = ([127, 0, 0, 1], 40000).into();
    let app = app_with(db, tight_limits(), caddy);
    // One home connection has a whole /64 to pick addresses from.
    for (ip, address) in [
        ("2001:db8::1", "a@example.net"),
        ("2001:db8::2", "b@example.net"),
        ("2001:db8::3", "c@example.net"),
    ] {
        send(&app, forwarded(ip, address)).await;
    }

    let same_block = send(&app, forwarded("2001:db8::ffff:1", "d@example.net")).await;
    let next_block = send(&app, forwarded("2001:db8:0:1::1", "d@example.net")).await;

    assert_eq!(same_block.problem(), "rate-limited");
    assert_eq!(next_block.problem(), "sign-in-failed");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_recovery_address_too_long_to_exist_is_a_bad_request(db: PgPool) {
    let app = app(db);
    let address = format!("{}@example.net", "x".repeat(250));

    let response = post(
        &app,
        "/v1/auth/password",
        json!({ "recovery_address": address, "password": "wrong", "device": device() }),
    )
    .await;

    assert_eq!(response.problem(), "bad-request");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_server_error_does_not_count_as_a_guess(db: PgPool) {
    user(&db, ADDRESS, Some(PASSWORD)).await;
    let app = app_with(db.clone(), tight_limits(), CALLER.into());
    sqlx::query("ALTER TABLE users RENAME TO users_away")
        .execute(&db)
        .await
        .unwrap();
    for _ in 0..3 {
        let response = sign_in_with_password(&app).await;
        assert_eq!(response.status, StatusCode::INTERNAL_SERVER_ERROR);
    }
    sqlx::query("ALTER TABLE users_away RENAME TO users")
        .execute(&db)
        .await
        .unwrap();

    let response = sign_in_with_password(&app).await;

    assert_eq!(response.status, StatusCode::OK, "{}", response.body);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn responses_are_compressed_when_the_request_allows_it(db: PgPool) {
    let (app, joel, token) = signed_in_user(&db).await;
    common::mail::own_mailbox(&db, joel).await;
    let me = request("GET", "/v1/me")
        .header("authorization", format!("Bearer {token}"))
        .header("accept-encoding", "zstd")
        .body(Body::empty())
        .unwrap();

    let response = tower::ServiceExt::oneshot(app, me).await.unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["content-encoding"], "zstd");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn behind_caddy_on_an_ipv6_socket_failures_count_against_each_ipv4_caller(db: PgPool) {
    user(&db, ADDRESS, Some(PASSWORD)).await;
    // Listening on [::], IPv4 addresses arrive written as IPv6.
    let caddy: SocketAddr = "[::ffff:127.0.0.1]:40000".parse().unwrap();
    let app = app_with(db, tight_limits(), caddy);
    for address in ["a@example.net", "b@example.net", "c@example.net"] {
        send(&app, forwarded("::ffff:198.51.100.1", address)).await;
    }

    let blocked = send(&app, forwarded("198.51.100.1", "d@example.net")).await;
    let other_caller = send(&app, forwarded("::ffff:198.51.100.2", "d@example.net")).await;

    assert_eq!(blocked.problem(), "rate-limited");
    assert_eq!(other_caller.problem(), "sign-in-failed");
}
