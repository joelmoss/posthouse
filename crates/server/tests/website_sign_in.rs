//! Signing in on the website, with a password or a passkey.

mod common;

use axum::http::StatusCode;
use common::web::*;
use common::*;
use posthouse_server::auth::limits::Limits;
use posthouse_server::state::Settings;
use serde_json::json;
use sqlx::PgPool;

const NEW_ADDRESS: &str = "joel@example.com";

#[sqlx::test(migrator = "posthouse_server::db::MIGRATOR")]
async fn a_user_signs_in_with_their_address_and_password(db: PgPool) {
    let app = app(db);
    sign_up(&app, NEW_ADDRESS, PASSWORD).await;
    let form = get_page(&app, "/sign-in", None).await;
    assert_eq!(form.status, StatusCode::OK);

    let page = submit(
        &app,
        "/sign-in",
        &[("address", " Joel@Example.com "), ("password", PASSWORD)],
        None,
    )
    .await;

    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.text);
    assert_eq!(page.location(), "/");
    let session = page.session().expect("a session cookie");
    let home = get_page(&app, "/", Some(&session)).await;
    assert!(home.text.contains(NEW_ADDRESS), "{}", home.text);
}

#[sqlx::test(migrator = "posthouse_server::db::MIGRATOR")]
async fn a_wrong_address_or_password_says_so_without_saying_which(db: PgPool) {
    let app = app(db);
    sign_up(&app, NEW_ADDRESS, PASSWORD).await;

    for (address, password) in [
        (NEW_ADDRESS, "not the right password"),
        ("nobody@example.com", PASSWORD),
    ] {
        let page = submit(
            &app,
            "/sign-in",
            &[("address", address), ("password", password)],
            None,
        )
        .await;
        assert_eq!(page.status, StatusCode::UNAUTHORIZED, "{address}");
        assert!(page.text.contains("address or password"), "{}", page.text);
        assert!(page.text.contains(address), "the address is kept");
        assert!(page.session().is_none());
    }
}

#[sqlx::test(migrator = "posthouse_server::db::MIGRATOR")]
async fn failed_guesses_on_the_website_and_in_the_app_count_together(db: PgPool) {
    let settings = Settings {
        limits: Limits {
            per_sign_in_address: 2,
            ..Limits::default()
        },
        ..Settings::default()
    };
    let app = app_with(db, settings, CALLER.into());
    sign_up(&app, NEW_ADDRESS, PASSWORD).await;
    submit(
        &app,
        "/sign-in",
        &[("address", NEW_ADDRESS), ("password", "a wrong password")],
        None,
    )
    .await;
    post(
        &app,
        "/v1/auth/password",
        json!({ "sign_in_address": NEW_ADDRESS, "password": "another wrong one", "device": device() }),
    )
    .await;

    let page = submit(
        &app,
        "/sign-in",
        &[("address", NEW_ADDRESS), ("password", PASSWORD)],
        None,
    )
    .await;

    assert_eq!(page.status, StatusCode::TOO_MANY_REQUESTS, "{}", page.text);
    assert!(page.text.contains("Too many"), "{}", page.text);
    assert!(page.session().is_none());
}

#[sqlx::test(migrator = "posthouse_server::db::MIGRATOR")]
async fn signing_in_ends_the_browser_s_earlier_session(db: PgPool) {
    let app = app(db);
    let earlier = sign_up(&app, NEW_ADDRESS, PASSWORD).await;

    let page = submit(
        &app,
        "/sign-in",
        &[("address", NEW_ADDRESS), ("password", PASSWORD)],
        Some(&earlier),
    )
    .await;

    let session = page.session().expect("a session cookie");
    assert_eq!(
        get_page(&app, "/", Some(&earlier)).await.location(),
        "/sign-in"
    );
    assert_eq!(
        get_page(&app, "/", Some(&session)).await.status,
        StatusCode::OK
    );
}

#[sqlx::test(migrator = "posthouse_server::db::MIGRATOR")]
async fn signing_up_ends_the_browser_s_earlier_session(db: PgPool) {
    let app = app(db);
    let earlier = sign_up(&app, NEW_ADDRESS, PASSWORD).await;

    let page = submit(
        &app,
        "/sign-up",
        &[
            ("name", NAME),
            ("address", "someone@example.org"),
            ("password", PASSWORD),
        ],
        Some(&earlier),
    )
    .await;

    assert!(page.session().is_some());
    assert_eq!(
        get_page(&app, "/", Some(&earlier)).await.location(),
        "/sign-in"
    );
}
