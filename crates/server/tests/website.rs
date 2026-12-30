//! Website sessions, and posts that come from other sites.

mod common;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use common::web::*;
use common::*;
use sqlx::PgPool;

const NEW_ADDRESS: &str = "joel@example.com";

#[sqlx::test(migrator = "posthouse_server::db::MIGRATOR")]
async fn signing_up_signs_the_browser_in(db: PgPool) {
    let app = app(db);
    let session = sign_up(&app, NEW_ADDRESS, PASSWORD).await;

    let home = get_page(&app, "/", Some(&session)).await;

    assert_eq!(home.status, StatusCode::OK, "{}", home.text);
    assert!(home.text.contains(NEW_ADDRESS), "{}", home.text);
    assert!(home.text.contains("Unverified"), "{}", home.text);
}

#[sqlx::test(migrator = "posthouse_server::db::MIGRATOR")]
async fn a_browser_without_a_session_is_sent_to_sign_in(db: PgPool) {
    let app = app(db);
    let page = get_page(&app, "/", None).await;
    assert_eq!(page.status, StatusCode::SEE_OTHER);
    assert_eq!(page.location(), "/sign-in");

    let garbled = get_page(&app, "/", Some("__Host-session=phs_nonsense")).await;
    assert_eq!(garbled.location(), "/sign-in");
}

#[sqlx::test(migrator = "posthouse_server::db::MIGRATOR")]
async fn a_session_ends_after_30_days_without_a_visit(db: PgPool) {
    let app = app(db.clone());
    let session = sign_up(&app, NEW_ADDRESS, PASSWORD).await;
    sqlx::query(
        "UPDATE web_sessions SET last_seen_at = now() - interval '30 days 1 minute',
                                 expires_at = now() - interval '1 minute'",
    )
    .execute(&db)
    .await
    .unwrap();

    let page = get_page(&app, "/", Some(&session)).await;

    assert_eq!(page.location(), "/sign-in");
}

#[sqlx::test(migrator = "posthouse_server::db::MIGRATOR")]
async fn a_visit_moves_the_end_of_a_session_to_30_days_away(db: PgPool) {
    let app = app(db.clone());
    let session = sign_up(&app, NEW_ADDRESS, PASSWORD).await;
    sqlx::query(
        "UPDATE web_sessions SET last_seen_at = now() - interval '29 days',
                                 expires_at = now() + interval '1 day'",
    )
    .execute(&db)
    .await
    .unwrap();

    get_page(&app, "/", Some(&session)).await;
    // A day and a minute later, it would have ended without that visit.
    sqlx::query(
        "UPDATE web_sessions SET last_seen_at = last_seen_at - interval '1 day 1 minute',
                                 expires_at = expires_at - interval '1 day 1 minute'",
    )
    .execute(&db)
    .await
    .unwrap();

    let page = get_page(&app, "/", Some(&session)).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.text);
}

#[sqlx::test(migrator = "posthouse_server::db::MIGRATOR")]
async fn signing_out_ends_the_session(db: PgPool) {
    let app = app(db);
    let session = sign_up(&app, NEW_ADDRESS, PASSWORD).await;

    let page = submit(&app, "/sign-out", &[], Some(&session)).await;

    assert_eq!(page.status, StatusCode::SEE_OTHER);
    assert_eq!(page.location(), "/sign-in");
    let cleared = page
        .headers
        .get(header::SET_COOKIE)
        .unwrap()
        .to_str()
        .unwrap();
    assert!(cleared.starts_with("__Host-session=;"), "{cleared}");
    assert_eq!(
        get_page(&app, "/", Some(&session)).await.location(),
        "/sign-in"
    );
}

#[sqlx::test(migrator = "posthouse_server::db::MIGRATOR")]
async fn the_session_cookie_is_only_for_this_site_over_https(db: PgPool) {
    let app = app(db);
    let page = submit(
        &app,
        "/sign-up",
        &[
            ("name", NAME),
            ("address", NEW_ADDRESS),
            ("password", PASSWORD),
        ],
        None,
    )
    .await;
    let cookie = page
        .headers
        .get(header::SET_COOKIE)
        .unwrap()
        .to_str()
        .unwrap();
    for part in ["Path=/", "Secure", "HttpOnly", "SameSite=Lax"] {
        assert!(cookie.split("; ").any(|p| p == part), "{part}: {cookie}");
    }
    assert!(!cookie.contains("Domain="), "{cookie}");
}

#[sqlx::test(migrator = "posthouse_server::db::MIGRATOR")]
async fn a_post_from_another_site_is_refused(db: PgPool) {
    let app = app(db);
    let session = sign_up(&app, NEW_ADDRESS, PASSWORD).await;

    let from_elsewhere = submit_from(
        &app,
        "/sign-out",
        &[],
        Some(&session),
        "https://elsewhere.example",
    )
    .await;
    assert_eq!(from_elsewhere.status, StatusCode::FORBIDDEN);

    let request = Request::builder()
        .method("POST")
        .uri("/sign-out")
        .header(header::COOKIE, &session)
        .header("sec-fetch-site", "cross-site")
        .body(Body::empty())
        .unwrap();
    assert_eq!(load(&app, request).await.status, StatusCode::FORBIDDEN);

    let unsigned = Request::builder()
        .method("POST")
        .uri("/sign-out")
        .header(header::COOKIE, &session)
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        load(&app, unsigned).await.status,
        StatusCode::FORBIDDEN,
        "a post that doesn't say where it came from"
    );

    let sign_up = submit_from(
        &app,
        "/sign-up",
        &[
            ("name", NAME),
            ("address", "someone@example.org"),
            ("password", PASSWORD),
        ],
        None,
        "https://elsewhere.example",
    )
    .await;
    assert_eq!(sign_up.status, StatusCode::FORBIDDEN);

    let home = get_page(&app, "/", Some(&session)).await;
    assert_eq!(home.status, StatusCode::OK, "the session survives");
}
