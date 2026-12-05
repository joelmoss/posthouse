//! The hourly clean-up of expired sign-in records, and of sign-ups whose
//! Domain was never verified.

mod common;

use axum::Router;
use axum::http::StatusCode;
use common::web::sign_up;
use common::*;
use posthouse_server::cleanup;
use posthouse_server::db::MIGRATOR;
use posthouse_server::state::{AppState, Settings};
use serde_json::json;
use sqlx::PgPool;

async fn count(db: &PgPool, sql: &'static str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(db).await.unwrap()
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn expired_tokens_and_challenges_are_removed_and_live_ones_kept(db: PgPool) {
    user(&db, ADDRESS, Some(PASSWORD)).await;
    let app = app(db.clone());
    sign_in_with_password(&app).await;
    sign_in_with_password(&app).await;
    sqlx::query(
        "INSERT INTO auth_challenges (state, expires_at) VALUES
         ('{}', now() - interval '1 second'), ('{}', now() + interval '1 minute')",
    )
    .execute(&db)
    .await
    .unwrap();
    // One Device's access token has run out; the other's is still good.
    sqlx::query(
        "UPDATE access_tokens SET expires_at = now() - interval '1 second'
         WHERE device_id = (SELECT id FROM devices ORDER BY created_at, id LIMIT 1)",
    )
    .execute(&db)
    .await
    .unwrap();

    cleanup::run(&db).await.unwrap();

    assert_eq!(count(&db, "SELECT count(*) FROM access_tokens").await, 1);
    assert_eq!(count(&db, "SELECT count(*) FROM refresh_tokens").await, 2);
    assert_eq!(count(&db, "SELECT count(*) FROM auth_challenges").await, 1);
    assert_eq!(count(&db, "SELECT count(*) FROM devices").await, 2);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_device_whose_refresh_token_has_expired_is_removed(db: PgPool) {
    user(&db, ADDRESS, Some(PASSWORD)).await;
    let app = app(db.clone());
    sign_in_with_password(&app).await;
    sign_in_with_password(&app).await;
    sqlx::query(
        "UPDATE refresh_tokens SET expires_at = now() - interval '1 second'
         WHERE device_id = (SELECT id FROM devices ORDER BY created_at, id LIMIT 1)",
    )
    .execute(&db)
    .await
    .unwrap();

    cleanup::run(&db).await.unwrap();

    assert_eq!(count(&db, "SELECT count(*) FROM devices").await, 1);
    assert_eq!(count(&db, "SELECT count(*) FROM refresh_tokens").await, 1);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn the_clean_up_waits_for_a_device_before_locking_its_tokens(db: PgPool) {
    user(&db, ADDRESS, Some(PASSWORD)).await;
    sign_in_with_password(&app(db.clone())).await;
    // The Device can no longer refresh, so the clean-up deletes it.
    for expire in [
        "UPDATE access_tokens SET expires_at = now() - interval '1 second'",
        "UPDATE refresh_tokens SET expires_at = now() - interval '1 second'",
    ] {
        sqlx::query(expire).execute(&db).await.unwrap();
    }
    // Signing out holds the Device, then deletes its tokens. A clean-up that
    // took the tokens first would wait on it, and one would fail.
    let mut sign_out = db.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM devices FOR UPDATE")
        .execute(&mut *sign_out)
        .await
        .unwrap();
    let cleaning = {
        let db = db.clone();
        tokio::spawn(async move { cleanup::run(&db).await })
    };
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;

    let free = sqlx::query("SELECT 1 FROM access_tokens FOR UPDATE NOWAIT")
        .execute(&mut *sign_out)
        .await;

    assert!(
        free.is_ok(),
        "the clean-up locked tokens before their Device"
    );
    sign_out.rollback().await.unwrap();
    cleaning.await.unwrap().unwrap();
    assert_eq!(count(&db, "SELECT count(*) FROM devices").await, 0);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn deletion_markers_are_kept_for_30_days(db: PgPool) {
    let (app, joel, token) = signed_in_user(&db).await;
    let mailbox = mail::own_mailbox(&db, joel).await;
    for subject in ["Old", "Recent"] {
        let id = mail::message(&db, mailbox, subject, "2026-11-01T08:00:00Z", &[]).await;
        mail::delete_message(&db, mailbox, id).await;
    }
    // The first deletion, at version 2, was 31 days ago.
    sqlx::query(
        "UPDATE deletion_markers SET deleted_at = now() - interval '31 days' WHERE version = 2",
    )
    .execute(&db)
    .await
    .unwrap();

    cleanup::run(&db).await.unwrap();

    assert_eq!(count(&db, "SELECT count(*) FROM deletion_markers").await, 1);
    let behind = get_signed_in(
        &app,
        &format!("/v1/mailboxes/{mailbox}/changes?since=1"),
        &token,
    )
    .await;
    assert_eq!(behind.problem(), "changes-expired");
    let in_step = get_signed_in(
        &app,
        &format!("/v1/mailboxes/{mailbox}/changes?since=2"),
        &token,
    )
    .await;
    assert_eq!(
        in_step.status,
        axum::http::StatusCode::OK,
        "{}",
        in_step.body
    );
}

async fn signs_in(app: &Router, address: &str) -> bool {
    let response = post(
        app,
        "/v1/auth/password",
        json!({ "sign_in_address": address, "password": PASSWORD, "device": device() }),
    )
    .await;
    response.status == StatusCode::OK
}

/// Makes a sign-up look `days` old.
async fn age(db: &PgPool, domain: &str, days: i32) {
    sqlx::query(
        "UPDATE workspaces SET created_at = now() - make_interval(days => $2)
         WHERE id = (SELECT workspace_id FROM domains WHERE name = $1)",
    )
    .bind(domain)
    .bind(days)
    .execute(&mut setup(db).await)
    .await
    .unwrap();
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_sign_up_whose_domain_is_unverified_after_14_days_is_deleted(db: PgPool) {
    let app = app(db.clone());
    sign_up(&app, "old@old.example", PASSWORD).await;
    sign_up(&app, "new@new.example", PASSWORD).await;
    sign_up(&app, "proven@proven.example", PASSWORD).await;
    age(&db, "old.example", 15).await;
    age(&db, "new.example", 13).await;
    age(&db, "proven.example", 15).await;
    // Step 6 proves ownership; until it exists, the test does.
    sqlx::query("UPDATE domains SET stage = 'verified' WHERE name = 'proven.example'")
        .execute(&mut setup(&db).await)
        .await
        .unwrap();

    cleanup::run(&db).await.unwrap();

    assert!(!signs_in(&app, "old@old.example").await);
    assert!(signs_in(&app, "new@new.example").await);
    assert!(signs_in(&app, "proven@proven.example").await);
    assert_eq!(count(&db, "SELECT count(*) FROM workspaces").await, 2);
    assert_eq!(count(&db, "SELECT count(*) FROM mailboxes").await, 2);
    assert_eq!(count(&db, "SELECT count(*) FROM domains").await, 2);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn expired_website_sessions_are_removed(db: PgPool) {
    let app = app(db.clone());
    sign_up(&app, "first@example.com", PASSWORD).await;
    sign_up(&app, "second@example.com", PASSWORD).await;
    sqlx::query(
        "UPDATE web_sessions SET expires_at = now() - interval '1 second'
         WHERE id = (SELECT id FROM web_sessions ORDER BY created_at, id LIMIT 1)",
    )
    .execute(&db)
    .await
    .unwrap();

    cleanup::run(&db).await.unwrap();

    assert_eq!(count(&db, "SELECT count(*) FROM web_sessions").await, 1);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn an_old_workspace_with_no_domain_is_kept(db: PgPool) {
    sqlx::query("INSERT INTO workspaces (name, created_at) VALUES ('No domain', now() - interval '15 days')")
        .execute(&mut setup(&db).await)
        .await
        .unwrap();

    cleanup::run(&db).await.unwrap();

    assert_eq!(count(&db, "SELECT count(*) FROM workspaces").await, 1);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn dead_jobs_are_deleted_after_30_days(db: PgPool) {
    sqlx::query(
        "INSERT INTO jobs (kind, key, dead_at) VALUES
         ('old', 'dead 31 days', now() - interval '31 days'),
         ('young', 'dead 29 days', now() - interval '29 days'),
         ('waiting', 'pending', NULL)",
    )
    .execute(&db)
    .await
    .unwrap();

    cleanup::run(&db).await.unwrap();

    let kept: Vec<String> = sqlx::query_scalar("SELECT key FROM jobs ORDER BY key")
        .fetch_all(&db)
        .await
        .unwrap();
    assert_eq!(kept, ["dead 29 days", "pending"]);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn each_run_records_the_clean_ups_heartbeat(db: PgPool) {
    let state = AppState::new(db.clone(), Settings::default()).unwrap();
    let hourly = tokio::spawn(cleanup::every_hour(state));

    let mut beats = 0;
    for _ in 0..100 {
        beats = count(
            &db,
            "SELECT count(*) FROM heartbeats WHERE name = 'clean-up'",
        )
        .await;
        if beats > 0 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    hourly.abort();

    assert_eq!(beats, 1, "the first run recorded no heartbeat");
}
