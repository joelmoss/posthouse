//! Access tokens, refreshing, and signing out.

mod common;

use axum::http::StatusCode;
use common::mail::{history, restore};
use common::*;
use posthouse_server::db::MIGRATOR;
use serde_json::{Value, json};
use sqlx::PgPool;

/// A User signed in once with their password: the app and its token pair.
async fn signed_in(db: &PgPool) -> (axum::Router, Value) {
    user(db, ADDRESS, Some(PASSWORD)).await;
    let app = app(db.clone());
    let response = sign_in_with_password(&app).await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.body);
    (app, response.body)
}

fn token<'a>(pair: &'a Value, which: &str) -> &'a str {
    pair[which].as_str().unwrap()
}

async fn devices(db: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM devices")
        .fetch_one(db)
        .await
        .unwrap()
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn signing_out_revokes_the_device(db: PgPool) {
    let (app, pair) = signed_in(&db).await;

    let response = post_signed_in(&app, "/v1/auth/sign-out", token(&pair, "access_token")).await;

    assert_eq!(response.status, StatusCode::NO_CONTENT);
    assert_eq!(devices(&db).await, 0);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_request_without_a_valid_access_token_is_unauthorized(db: PgPool) {
    let (app, pair) = signed_in(&db).await;
    sqlx::query("UPDATE access_tokens SET expires_at = now() - interval '1 second'")
        .execute(&db)
        .await
        .unwrap();

    let no_token = send(
        &app,
        request("POST", "/v1/auth/sign-out")
            .body(axum::body::Body::empty())
            .unwrap(),
    )
    .await;
    let unknown = post_signed_in(&app, "/v1/auth/sign-out", "pha_nothing").await;
    let expired = post_signed_in(&app, "/v1/auth/sign-out", token(&pair, "access_token")).await;

    for response in [no_token, unknown, expired] {
        assert_eq!(response.status, StatusCode::UNAUTHORIZED);
        assert_eq!(response.problem(), "unauthorized");
    }
    assert_eq!(devices(&db).await, 1);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn refreshing_marks_when_the_device_was_last_seen(db: PgPool) {
    let (app, pair) = signed_in(&db).await;
    sqlx::query("UPDATE devices SET last_seen_at = now() - interval '2 hours'")
        .execute(&mut setup(&db).await)
        .await
        .unwrap();

    let response = post(
        &app,
        "/v1/auth/refresh",
        json!({ "refresh_token": token(&pair, "refresh_token") }),
    )
    .await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.body);

    let recent: bool =
        sqlx::query_scalar("SELECT last_seen_at > now() - interval '1 minute' FROM devices")
            .fetch_one(&db)
            .await
            .unwrap();
    assert!(recent);
}

async fn refresh(app: &axum::Router, refresh_token: &str) -> Response {
    post(
        app,
        "/v1/auth/refresh",
        json!({ "refresh_token": refresh_token }),
    )
    .await
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn refreshing_gets_a_new_pair_and_the_old_access_token_keeps_working(db: PgPool) {
    let (app, first) = signed_in(&db).await;

    let response = refresh(&app, token(&first, "refresh_token")).await;

    assert_eq!(response.status, StatusCode::OK, "{}", response.body);
    let second = &response.body;
    assert_eq!(second["device_id"], first["device_id"]);
    assert_ne!(token(second, "access_token"), token(&first, "access_token"));
    assert_ne!(
        token(second, "refresh_token"),
        token(&first, "refresh_token")
    );
    let old_access = post_signed_in(&app, "/v1/auth/sign-out", token(&first, "access_token")).await;
    assert_eq!(old_access.status, StatusCode::NO_CONTENT);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn an_unknown_or_expired_refresh_token_means_the_device_is_signed_out(db: PgPool) {
    let (app, pair) = signed_in(&db).await;
    sqlx::query("UPDATE refresh_tokens SET expires_at = now() - interval '1 second'")
        .execute(&db)
        .await
        .unwrap();

    // Shaped like a refresh token, but never issued.
    let unknown = format!("phr_{}", "A".repeat(43));
    for refresh_token in [unknown.as_str(), token(&pair, "refresh_token")] {
        let response = refresh(&app, refresh_token).await;

        assert_eq!(response.status, StatusCode::UNAUTHORIZED);
        assert_eq!(response.problem(), "device-revoked");
    }
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_used_refresh_token_coming_back_revokes_the_device(db: PgPool) {
    let (app, first) = signed_in(&db).await;
    let second = refresh(&app, token(&first, "refresh_token")).await.body;
    let third = refresh(&app, token(&second, "refresh_token")).await.body;
    assert!(third["refresh_token"].is_string());

    // The first refresh token's successor has been used: this is a copy.
    let response = refresh(&app, token(&first, "refresh_token")).await;

    assert_eq!(response.problem(), "device-revoked");
    assert_eq!(devices(&db).await, 0);
    let thief_lost_too = refresh(&app, token(&third, "refresh_token")).await;
    assert_eq!(thief_lost_too.problem(), "device-revoked");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_retry_within_a_minute_gets_a_fresh_pair_and_the_lost_one_is_discarded(db: PgPool) {
    let (app, first) = signed_in(&db).await;
    let lost = refresh(&app, token(&first, "refresh_token")).await.body;

    let retry = refresh(&app, token(&first, "refresh_token")).await;

    assert_eq!(retry.status, StatusCode::OK, "{}", retry.body);
    assert_eq!(devices(&db).await, 1);
    let lost_access = post_signed_in(&app, "/v1/auth/sign-out", token(&lost, "access_token")).await;
    assert_eq!(lost_access.problem(), "unauthorized");
    let next = refresh(&app, token(&retry.body, "refresh_token")).await;
    assert_eq!(next.status, StatusCode::OK, "{}", next.body);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_discarded_refresh_token_that_comes_back_revokes_the_device(db: PgPool) {
    let (app, first) = signed_in(&db).await;
    let lost = refresh(&app, token(&first, "refresh_token")).await.body;
    let retry = refresh(&app, token(&first, "refresh_token")).await.body;

    // Whoever holds the discarded pair, the app or a thief, it comes back.
    let response = refresh(&app, token(&lost, "refresh_token")).await;

    assert_eq!(response.problem(), "device-revoked");
    assert_eq!(devices(&db).await, 0);
    assert_eq!(
        refresh(&app, token(&retry, "refresh_token"))
            .await
            .problem(),
        "device-revoked"
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_retry_after_the_minute_revokes_the_device(db: PgPool) {
    let (app, first) = signed_in(&db).await;
    refresh(&app, token(&first, "refresh_token")).await;
    sqlx::query("UPDATE refresh_tokens SET used_at = now() - interval '61 seconds' WHERE used_at IS NOT NULL")
        .execute(&db)
        .await
        .unwrap();

    let response = refresh(&app, token(&first, "refresh_token")).await;

    assert_eq!(response.problem(), "device-revoked");
    assert_eq!(devices(&db).await, 0);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_refresh_waits_for_its_device_before_locking_its_refresh_token(db: PgPool) {
    let (app, pair) = signed_in(&db).await;
    // Signing out holds the Device, then deletes its refresh tokens. A refresh
    // that took them first would wait on the Device, and one would fail.
    let mut sign_out = db.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM devices FOR UPDATE")
        .execute(&mut *sign_out)
        .await
        .unwrap();
    let refreshing = {
        let (app, refresh_token) = (app.clone(), token(&pair, "refresh_token").to_owned());
        tokio::spawn(async move { refresh(&app, &refresh_token).await })
    };
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;

    let free = sqlx::query("SELECT 1 FROM refresh_tokens FOR UPDATE NOWAIT")
        .execute(&mut *sign_out)
        .await;

    assert!(
        free.is_ok(),
        "the refresh locked its token before the Device"
    );
    sign_out.rollback().await.unwrap();
    let response = refreshing.await.unwrap();
    assert_eq!(response.status, StatusCode::OK, "{}", response.body);
}

/// The refresh an app from M2 on sends, with the history in its last
/// `/v1/me`.
async fn refresh_in(app: &axum::Router, refresh_token: &str, history: Value) -> Response {
    let body = json!({ "refresh_token": refresh_token, "history": history });
    post(app, "/v1/auth/refresh", body).await
}

/// A sign-in whose Device a restore lost: the backup was made before it.
async fn lost_by_a_restore(db: &PgPool) -> (axum::Router, Value, Value) {
    let (app, pair) = signed_in(db).await;
    let before = json!(history(db).await);
    sqlx::query("DELETE FROM devices")
        .execute(&mut setup(db).await)
        .await
        .unwrap();
    restore(db).await;
    (app, pair, before)
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_token_a_restore_lost_means_signing_in_again(db: PgPool) {
    let (app, pair, before) = lost_by_a_restore(&db).await;

    let response = refresh_in(&app, token(&pair, "refresh_token"), before).await;

    assert_eq!(response.status, StatusCode::UNAUTHORIZED);
    assert_eq!(response.problem(), "sign-in-again");
}

/// An app from before M2 leaves the history out, and a Device that has had
/// no `/v1/me` sends null. Neither holds anything the server lacks.
#[sqlx::test(migrator = "MIGRATOR")]
async fn an_unknown_token_with_no_history_means_the_device_is_signed_out(db: PgPool) {
    let (app, pair, _) = lost_by_a_restore(&db).await;

    let left_out = refresh(&app, token(&pair, "refresh_token")).await;
    let null = refresh_in(&app, token(&pair, "refresh_token"), Value::Null).await;

    assert_eq!(left_out.problem(), "device-revoked");
    assert_eq!(null.problem(), "device-revoked");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_device_revoked_in_the_current_history_is_signed_out(db: PgPool) {
    let (app, pair) = signed_in(&db).await;
    let current = json!(history(&db).await);
    post_signed_in(&app, "/v1/auth/sign-out", token(&pair, "access_token")).await;

    let response = refresh_in(&app, token(&pair, "refresh_token"), current).await;

    assert_eq!(response.problem(), "device-revoked");
}

/// A restore the token survived changes nothing: the token still works once,
/// and one that comes back was copied.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_known_token_is_judged_the_same_in_any_history(db: PgPool) {
    let (app, first) = signed_in(&db).await;
    let before = json!(history(&db).await);
    restore(&db).await;

    let second = refresh_in(&app, token(&first, "refresh_token"), before.clone()).await;
    assert_eq!(second.status, StatusCode::OK, "{}", second.body);
    let third = token(&second.body, "refresh_token").to_owned();
    refresh_in(&app, &third, before.clone()).await;
    let reused = refresh_in(&app, token(&first, "refresh_token"), before).await;

    assert_eq!(reused.problem(), "device-revoked");
    assert_eq!(devices(&db).await, 0);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_history_that_isnt_a_uuid_is_a_bad_request(db: PgPool) {
    let (app, pair) = signed_in(&db).await;

    let response = refresh_in(&app, token(&pair, "refresh_token"), json!("not-one")).await;

    assert_eq!(response.problem(), "bad-request");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_garbled_refresh_token_is_a_bad_request(db: PgPool) {
    let (app, _) = signed_in(&db).await;

    for garbled in ["", "nonsense", "pha_wrong-kind-of-token", "phr_short"] {
        let response = refresh(&app, garbled).await;

        assert_eq!(response.problem(), "bad-request", "{garbled:?}");
    }
    assert_eq!(devices(&db).await, 1);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn the_bearer_scheme_is_matched_ignoring_case(db: PgPool) {
    let (app, pair) = signed_in(&db).await;
    let sign_out = request("POST", "/v1/auth/sign-out")
        .header(
            "authorization",
            format!("bearer {}", token(&pair, "access_token")),
        )
        .body(axum::body::Body::empty())
        .unwrap();

    let response = send(&app, sign_out).await;

    assert_eq!(response.status, StatusCode::NO_CONTENT, "{}", response.body);
}
