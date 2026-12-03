//! Passkeys on the website: adding one after signing up, and signing in
//! with it on the website and in the app.

mod common;

use axum::Router;
use axum::http::StatusCode;
use common::passkey::{answer_registration, answer_sign_in};
use common::web::*;
use common::*;
use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;
use webauthn_authenticator_rs::softpasskey::SoftPasskey;

const NEW_ADDRESS: &str = "joel@example.com";

async fn user_id(db: &PgPool) -> Uuid {
    sqlx::query_scalar("SELECT id FROM users WHERE sign_in_address = $1")
        .bind(NEW_ADDRESS)
        .fetch_one(db)
        .await
        .unwrap()
}

/// Adds a passkey on the website, as its script does.
async fn add_passkey(app: &Router, session: &str, authenticator: &mut SoftPasskey) -> Page {
    let begun = post_script(app, "/passkeys/begin", json!({}), Some(session)).await;
    assert_eq!(begun.status, StatusCode::OK, "{}", begun.text);
    let begun = begun.json();
    let credential = answer_registration(authenticator, &begun["public_key"]);
    post_script(
        app,
        "/passkeys/finish",
        json!({ "challenge_id": begun["challenge_id"], "credential": credential }),
        Some(session),
    )
    .await
}

#[sqlx::test(migrator = "posthouse_server::db::MIGRATOR")]
async fn a_passkey_added_after_signing_up_signs_in_on_the_website(db: PgPool) {
    let app = app(db.clone());
    let session = sign_up(&app, NEW_ADDRESS, PASSWORD).await;
    let offer = get_page(&app, "/sign-up/passkey", Some(&session)).await;
    assert_eq!(offer.status, StatusCode::OK);
    let mut authenticator = SoftPasskey::new(true);

    let added = add_passkey(&app, &session, &mut authenticator).await;
    assert_eq!(added.status, StatusCode::NO_CONTENT, "{}", added.text);

    let begun = post_script(&app, "/sign-in/passkey/begin", json!({}), None).await;
    assert_eq!(begun.status, StatusCode::OK, "{}", begun.text);
    let begun = begun.json();
    let credential = answer_sign_in(
        &mut authenticator,
        &db,
        &begun["public_key"],
        user_id(&db).await,
    )
    .await;
    let finished = post_script(
        &app,
        "/sign-in/passkey/finish",
        json!({ "challenge_id": begun["challenge_id"], "credential": credential }),
        Some(&session),
    )
    .await;

    assert_eq!(finished.status, StatusCode::NO_CONTENT, "{}", finished.text);
    let new_session = finished.session().expect("a session cookie");
    let home = get_page(&app, "/", Some(&new_session)).await;
    assert!(home.text.contains(NEW_ADDRESS), "{}", home.text);
    let earlier = get_page(&app, "/", Some(&session)).await;
    assert_eq!(earlier.location(), "/sign-in", "the earlier session ends");
}

#[sqlx::test(migrator = "posthouse_server::db::MIGRATOR")]
async fn a_passkey_added_on_the_website_signs_in_to_the_app(db: PgPool) {
    let app = app(db.clone());
    let session = sign_up(&app, NEW_ADDRESS, PASSWORD).await;
    let mut authenticator = SoftPasskey::new(true);
    add_passkey(&app, &session, &mut authenticator).await;

    let begun = post(&app, "/v1/auth/passkey/begin", json!({})).await;
    let credential = answer_sign_in(
        &mut authenticator,
        &db,
        &begun.body["public_key"],
        user_id(&db).await,
    )
    .await;
    let finished = post(
        &app,
        "/v1/auth/passkey/finish",
        json!({ "challenge_id": begun.body["challenge_id"], "credential": credential, "device": device() }),
    )
    .await;

    assert_eq!(finished.status, StatusCode::OK, "{}", finished.body);
}

#[sqlx::test(migrator = "posthouse_server::db::MIGRATOR")]
async fn adding_a_passkey_needs_a_session(db: PgPool) {
    let app = app(db);

    let begun = post_script(&app, "/passkeys/begin", json!({}), None).await;
    assert_eq!(begun.status, StatusCode::UNAUTHORIZED);
    let page = get_page(&app, "/passkeys/add", None).await;
    assert_eq!(page.location(), "/sign-in");
}

#[sqlx::test(migrator = "posthouse_server::db::MIGRATOR")]
async fn a_wrong_passkey_answer_does_not_sign_in(db: PgPool) {
    let app = app(db.clone());
    let session = sign_up(&app, NEW_ADDRESS, PASSWORD).await;
    let mut authenticator = SoftPasskey::new(true);
    add_passkey(&app, &session, &mut authenticator).await;
    let begun = post_script(&app, "/sign-in/passkey/begin", json!({}), None)
        .await
        .json();
    let mut credential = answer_sign_in(
        &mut authenticator,
        &db,
        &begun["public_key"],
        user_id(&db).await,
    )
    .await;
    credential["signature"] = json!("AAAA");

    let finished = post_script(
        &app,
        "/sign-in/passkey/finish",
        json!({ "challenge_id": begun["challenge_id"], "credential": credential }),
        None,
    )
    .await;

    assert_eq!(
        finished.status,
        StatusCode::UNAUTHORIZED,
        "{}",
        finished.text
    );
    assert!(finished.session().is_none());
}

#[sqlx::test(migrator = "posthouse_server::db::MIGRATOR")]
async fn the_home_page_says_whether_the_user_has_a_passkey(db: PgPool) {
    let app = app(db);
    let session = sign_up(&app, NEW_ADDRESS, PASSWORD).await;
    let before = get_page(&app, "/", Some(&session)).await;
    assert!(before.text.contains("None yet"), "{}", before.text);
    assert!(before.text.contains(">Add a passkey<"), "{}", before.text);

    add_passkey(&app, &session, &mut SoftPasskey::new(true)).await;

    let after = get_page(&app, "/", Some(&session)).await;
    assert!(after.text.contains("1 passkey"), "{}", after.text);
    // Until there's a page to see and remove them, one is offered, not more.
    assert!(!after.text.contains("Add a passkey"), "{}", after.text);
    assert!(
        !after.text.contains("Add another passkey"),
        "{}",
        after.text
    );
}

#[sqlx::test(migrator = "posthouse_server::db::MIGRATOR")]
async fn the_passkey_pages_offer_signing_out(db: PgPool) {
    let app = app(db);
    let session = sign_up(&app, NEW_ADDRESS, PASSWORD).await;
    for path in ["/sign-up/passkey", "/passkeys/add"] {
        let page = get_page(&app, path, Some(&session)).await;
        assert!(page.text.contains(r#"action="/sign-out""#), "{path}");
    }
}
