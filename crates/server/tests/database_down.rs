//! What requests answer when the database can't be reached
//! (docs/specs/sync-protocol.md, section 10).

mod common;

use axum::http::StatusCode;
use axum::response::IntoResponse;
use common::web::*;
use common::*;
use posthouse_server::db::{self, MIGRATOR};
use posthouse_server::deliver::Refused;
use posthouse_server::jobs;
use posthouse_server::problem::Problem;
use sqlx::PgPool;
use std::time::{Duration, Instant};

/// The server's own pool, to a port that nothing listens on.
fn down() -> PgPool {
    let url = "postgres://posthouse@127.0.0.1:1/none";
    db::serving().connect_lazy(url).unwrap()
}

#[tokio::test]
async fn the_api_says_so_soon_and_when_to_come_back() {
    let token = format!("pha_{}", "A".repeat(43));
    let asked_at = Instant::now();

    let response = get_signed_in(&app(down()), "/v1/me", &token).await;

    assert!(asked_at.elapsed() < Duration::from_secs(3));
    assert_eq!(response.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(response.problem(), "unavailable");
    assert_eq!(response.headers["retry-after"], "5");
    assert_eq!(response.body["detail"], serde_json::Value::Null);
}

#[tokio::test]
async fn so_does_the_website() {
    let fields = [("address", ADDRESS), ("password", PASSWORD)];

    let page = submit(&app(down()), "/sign-in", &fields, None).await;

    assert_eq!(page.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(page.headers["retry-after"], "5");
    assert!(page.text.contains("Try again in a moment"), "{}", page.text);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn any_other_database_error_is_our_own_failure(db: PgPool) {
    let (app, _, token) = signed_in_user(&db).await;
    sqlx::query("ALTER TABLE devices RENAME TO gone")
        .execute(&db)
        .await
        .unwrap();

    let response = get_signed_in(&app, "/v1/me", &token).await;

    assert_eq!(response.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(response.body["type"], "about:blank");
    assert!(!response.headers.contains_key("retry-after"));
}

/// As when Postgres stops or restarts with a request under way.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_connection_lost_under_a_request_is_the_database_out_of_reach(db: PgPool) {
    let mut conn = db.acquire().await.unwrap();
    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *conn)
        .await
        .unwrap();
    let end = sqlx::query("SELECT pg_terminate_backend($1, 5000)").bind(pid);
    end.execute(&db).await.unwrap();

    for _ in 0..2 {
        let error = sqlx::query("SELECT 1").execute(&mut *conn).await;
        let error = error.unwrap_err();
        assert!(db::is_unreachable(&error), "{error:?}");
    }
}

/// Storing and sending wrap the database's errors in their own.
#[test]
fn a_wrapped_error_answers_as_the_one_inside() {
    let wrapped = |error: sqlx::Error| jobs::Error::from(error);
    let status = |problem: Problem| problem.into_response().status();

    let timed_out = || wrapped(sqlx::Error::PoolTimedOut);
    let refused = Refused::Failed(timed_out());
    assert_eq!(status(timed_out().into()), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(status(refused.into()), StatusCode::SERVICE_UNAVAILABLE);

    for other in [wrapped(sqlx::Error::RowNotFound), "a missing object".into()] {
        assert_eq!(status(other.into()), StatusCode::INTERNAL_SERVER_ERROR);
    }
}
