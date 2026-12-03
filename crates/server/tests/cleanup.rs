//! The hourly clean-up of expired sign-in records.

mod common;

use common::*;
use posthouse_server::cleanup;
use posthouse_server::db::MIGRATOR;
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
