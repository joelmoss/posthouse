//! Signing in with the recovery address and password.

mod common;

use axum::http::StatusCode;
use common::*;
use posthouse_server::db::MIGRATOR;
use serde_json::json;
use sqlx::PgPool;

#[sqlx::test(migrator = "MIGRATOR")]
async fn the_right_password_gets_a_token_pair_for_a_new_device(db: PgPool) {
    user(&db, ADDRESS, Some(PASSWORD)).await;
    let app = app(db.clone());

    let response = sign_in_with_password(&app).await;

    assert_eq!(response.status, StatusCode::OK, "{}", response.body);
    let pair = &response.body;
    assert!(pair["access_token"].as_str().unwrap().starts_with("pha_"));
    assert!(pair["refresh_token"].as_str().unwrap().starts_with("phr_"));
    assert!(pair["access_expires_at"].as_str().unwrap().ends_with('Z'));
    assert!(pair["refresh_expires_at"].as_str().unwrap().ends_with('Z'));
    let (name, platform, seen): (String, String, bool) = sqlx::query_as(
        "SELECT name, platform, last_seen_at IS NOT NULL FROM devices WHERE id = $1::uuid",
    )
    .bind(pair["device_id"].as_str().unwrap())
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(
        (name.as_str(), platform.as_str()),
        ("Joel's MacBook Pro", "mac")
    );
    assert!(seen, "a new Device was seen as it signed in");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn the_recovery_address_is_matched_ignoring_case(db: PgPool) {
    user(&db, ADDRESS, Some(PASSWORD)).await;
    let app = app(db);

    let response = post(
        &app,
        "/v1/auth/password",
        json!({ "recovery_address": "Joel@Example.NET", "password": PASSWORD, "device": device() }),
    )
    .await;

    assert_eq!(response.status, StatusCode::OK, "{}", response.body);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_wrong_password_unknown_address_or_passkey_only_user_all_fail_alike(db: PgPool) {
    user(&db, ADDRESS, Some(PASSWORD)).await;
    user(&db, "passkeys@example.net", None).await;
    let app = app(db);

    for (address, password) in [
        (ADDRESS, "wrong"),
        ("nobody@example.net", PASSWORD),
        ("passkeys@example.net", PASSWORD),
    ] {
        let response = post(
            &app,
            "/v1/auth/password",
            json!({ "recovery_address": address, "password": password, "device": device() }),
        )
        .await;

        assert_eq!(response.status, StatusCode::UNAUTHORIZED, "{address}");
        assert_eq!(response.problem(), "sign-in-failed", "{address}");
        assert_eq!(
            response.headers["content-type"], "application/problem+json",
            "{address}"
        );
    }
}
