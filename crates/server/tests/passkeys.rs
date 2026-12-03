//! Registering passkeys, and signing in with one without an address first
//! (ADR 0013). A software passkey stands in for the phone or Mac. It can't
//! keep discoverable passkeys or find one by itself, so each test plays the
//! browser's part: it relaxes the registration request, names the passkey to
//! use, and passes on the User ID, none of which the signature covers.

mod common;

use axum::Router;
use axum::http::StatusCode;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use common::*;
use posthouse_server::auth::limits::Limits;
use posthouse_server::auth::passkeys::{self, RegistrationError};
use posthouse_server::db::MIGRATOR;
use posthouse_server::state::{AppState, Settings};
use serde_json::{Value, json};
use sqlx::PgPool;
use url::Url;
use uuid::Uuid;
use webauthn_authenticator_rs::WebauthnAuthenticator;
use webauthn_authenticator_rs::softpasskey::SoftPasskey;
use webauthn_rs::prelude::{RegisterPublicKeyCredential, RequestChallengeResponse};

fn origin() -> Url {
    Settings::default().origin
}

fn b64(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

/// Registers a passkey for the User, with the browser reporting whether the
/// passkey is discoverable (`credProps.rk`), as Safari and Chrome do.
/// Begins registering a passkey for the User, and answers as the phone or
/// Mac would, before the browser adds whether it is discoverable.
async fn answer_registration(
    state: &AppState,
    authenticator: &mut SoftPasskey,
    user: Uuid,
) -> (Uuid, Value) {
    let (challenge_id, mut options) = passkeys::begin_registration(state, user, ADDRESS)
        .await
        .unwrap();
    let selection = options.public_key.authenticator_selection.as_mut().unwrap();
    assert!(
        selection.require_resident_key,
        "the server asks for a discoverable passkey"
    );
    selection.require_resident_key = false;
    selection.resident_key = None;
    let credential = authenticator.do_registration(origin(), options).unwrap();
    (challenge_id, serde_json::to_value(&credential).unwrap())
}

/// The answer, with the browser reporting whether the passkey is
/// discoverable (`credProps.rk`), as Safari and Chrome do.
fn reporting(mut credential: Value, discoverable: Option<bool>) -> RegisterPublicKeyCredential {
    credential["extensions"] = match discoverable {
        Some(rk) => json!({ "credProps": { "rk": rk } }),
        None => json!({}),
    };
    serde_json::from_value(credential).unwrap()
}

/// Registers a passkey for the User.
async fn register(
    state: &AppState,
    authenticator: &mut SoftPasskey,
    user: Uuid,
    discoverable: Option<bool>,
) -> Result<Uuid, RegistrationError> {
    let (challenge_id, credential) = answer_registration(state, authenticator, user).await;
    let credential = reporting(credential, discoverable);
    passkeys::finish_registration(state, challenge_id, user, "MacBook Pro", &credential).await
}

/// Begins a passkey sign-in, and answers it as the phone or Mac would.
async fn sign_in_body(
    app: &Router,
    authenticator: &mut SoftPasskey,
    db: &PgPool,
    user: Uuid,
) -> Value {
    let begin = post(app, "/v1/auth/passkey/begin", json!({})).await;
    assert_eq!(begin.status, StatusCode::OK, "{}", begin.body);
    let options = &begin.body["public_key"];
    assert_eq!(options["user_verification"], "required");
    let credential_id: Vec<u8> =
        sqlx::query_scalar("SELECT credential_id FROM passkeys WHERE user_id = $1")
            .bind(user)
            .fetch_one(db)
            .await
            .unwrap();
    let request: RequestChallengeResponse = serde_json::from_value(json!({
        "publicKey": {
            "challenge": options["challenge"],
            "timeout": options["timeout_ms"],
            "rpId": options["rp_id"],
            "allowCredentials": [{ "type": "public-key", "id": b64(&credential_id) }],
            "userVerification": options["user_verification"],
        },
        "mediation": null,
    }))
    .unwrap();
    let assertion = authenticator.do_authentication(origin(), request).unwrap();
    json!({
        "challenge_id": begin.body["challenge_id"],
        "credential": {
            "id": assertion.id,
            "client_data_json": b64(&assertion.response.client_data_json),
            "authenticator_data": b64(&assertion.response.authenticator_data),
            "signature": b64(&assertion.response.signature),
            "user_handle": b64(user.as_bytes()),
        },
        "device": device(),
    })
}

async fn setup(db: &PgPool) -> (AppState, Router, SoftPasskey, Uuid) {
    let state = AppState::new(db.clone(), Settings::default()).unwrap();
    let app = app_for(state.clone());
    let user = user(db, ADDRESS, None).await;
    (state, app, SoftPasskey::new(true), user)
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_registered_passkey_signs_in_without_an_address(db: PgPool) {
    let (state, app, mut authenticator, user) = setup(&db).await;
    register(&state, &mut authenticator, user, Some(true))
        .await
        .unwrap();

    let body = sign_in_body(&app, &mut authenticator, &db, user).await;
    let response = post(&app, "/v1/auth/passkey/finish", body).await;

    assert_eq!(response.status, StatusCode::OK, "{}", response.body);
    assert!(
        response.body["access_token"]
            .as_str()
            .unwrap()
            .starts_with("pha_")
    );
    let used: bool = sqlx::query_scalar("SELECT last_used_at IS NOT NULL FROM passkeys")
        .fetch_one(&db)
        .await
        .unwrap();
    assert!(used);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_passkey_that_is_not_discoverable_is_refused_at_registration(db: PgPool) {
    let (state, _, mut authenticator, user) = setup(&db).await;

    for discoverable in [Some(false), None] {
        let result = register(&state, &mut authenticator, user, discoverable).await;

        assert!(
            matches!(result, Err(RegistrationError::NotDiscoverable)),
            "{discoverable:?}"
        );
    }
    let stored: i64 = sqlx::query_scalar("SELECT count(*) FROM passkeys")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(stored, 0);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_sign_in_challenge_is_used_once(db: PgPool) {
    let (state, app, mut authenticator, user) = setup(&db).await;
    register(&state, &mut authenticator, user, Some(true))
        .await
        .unwrap();
    let body = sign_in_body(&app, &mut authenticator, &db, user).await;
    post(&app, "/v1/auth/passkey/finish", body.clone()).await;

    let replayed = post(&app, "/v1/auth/passkey/finish", body).await;

    assert_eq!(replayed.status, StatusCode::UNAUTHORIZED);
    assert_eq!(replayed.problem(), "sign-in-failed");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn an_expired_sign_in_challenge_fails(db: PgPool) {
    let (state, app, mut authenticator, user) = setup(&db).await;
    register(&state, &mut authenticator, user, Some(true))
        .await
        .unwrap();
    let body = sign_in_body(&app, &mut authenticator, &db, user).await;
    sqlx::query("UPDATE auth_challenges SET expires_at = now() - interval '1 second'")
        .execute(&db)
        .await
        .unwrap();

    let response = post(&app, "/v1/auth/passkey/finish", body).await;

    assert_eq!(response.problem(), "sign-in-failed");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_passkey_cannot_sign_in_as_another_user(db: PgPool) {
    let (state, app, mut authenticator, user) = setup(&db).await;
    register(&state, &mut authenticator, user, Some(true))
        .await
        .unwrap();
    let other = common::user(&db, "other@example.net", None).await;
    let mut body = sign_in_body(&app, &mut authenticator, &db, user).await;
    body["credential"]["user_handle"] = json!(b64(other.as_bytes()));

    let response = post(&app, "/v1/auth/passkey/finish", body).await;

    assert_eq!(response.problem(), "sign-in-failed");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_passkey_whose_use_count_went_backwards_still_signs_in(db: PgPool) {
    let (state, app, mut authenticator, user) = setup(&db).await;
    register(&state, &mut authenticator, user, Some(true))
        .await
        .unwrap();
    // As if the passkey had last counted far higher, as a synced copy can.
    sqlx::query(
        "UPDATE passkeys SET credential = jsonb_set(credential, '{cred,counter}', '4000000000')",
    )
    .execute(&db)
    .await
    .unwrap();

    let body = sign_in_body(&app, &mut authenticator, &db, user).await;
    let response = post(&app, "/v1/auth/passkey/finish", body).await;

    assert_eq!(response.status, StatusCode::OK, "{}", response.body);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_refused_registration_can_be_finished_with_a_discoverable_passkey(db: PgPool) {
    let (state, _, mut authenticator, user) = setup(&db).await;
    let (challenge_id, credential) = answer_registration(&state, &mut authenticator, user).await;
    let refused = reporting(credential.clone(), None);
    let result =
        passkeys::finish_registration(&state, challenge_id, user, "MacBook Pro", &refused).await;
    assert!(matches!(result, Err(RegistrationError::NotDiscoverable)));

    let discoverable = reporting(credential, Some(true));
    let result =
        passkeys::finish_registration(&state, challenge_id, user, "MacBook Pro", &discoverable)
            .await;

    assert!(result.is_ok(), "{result:?}");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_sign_in_that_fails_after_the_passkey_verified_cannot_be_replayed(db: PgPool) {
    let (state, app, mut authenticator, user) = setup(&db).await;
    register(&state, &mut authenticator, user, Some(true))
        .await
        .unwrap();
    let body = sign_in_body(&app, &mut authenticator, &db, user).await;
    sqlx::query("ALTER TABLE devices RENAME TO devices_away")
        .execute(&db)
        .await
        .unwrap();
    let failed = post(&app, "/v1/auth/passkey/finish", body.clone()).await;
    assert_eq!(failed.status, StatusCode::INTERNAL_SERVER_ERROR);
    sqlx::query("ALTER TABLE devices_away RENAME TO devices")
        .execute(&db)
        .await
        .unwrap();

    let replayed = post(&app, "/v1/auth/passkey/finish", body).await;

    assert_eq!(replayed.problem(), "sign-in-failed");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn too_many_passkey_sign_ins_begun_make_the_caller_wait(db: PgPool) {
    let settings = Settings {
        limits: Limits {
            passkey_begins_per_ip: 2,
            ..Limits::default()
        },
        ..Settings::default()
    };
    let app = app_with(db, settings, CALLER.into());
    for _ in 0..2 {
        let begun = post(&app, "/v1/auth/passkey/begin", json!({})).await;
        assert_eq!(begun.status, StatusCode::OK, "{}", begun.body);
    }

    let response = post(&app, "/v1/auth/passkey/begin", json!({})).await;

    assert_eq!(response.problem(), "rate-limited");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn finishing_a_registration_needs_only_one_database_connection(db: PgPool) {
    let user = user(&db, ADDRESS, None).await;
    // With every connection in use, a second one would never come.
    let one_connection = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .acquire_timeout(std::time::Duration::from_secs(2))
        .connect_with(db.connect_options().as_ref().clone())
        .await
        .unwrap();
    let state = AppState::new(one_connection, Settings::default()).unwrap();

    let result = register(&state, &mut SoftPasskey::new(true), user, Some(true)).await;

    assert!(result.is_ok(), "{result:?}");
}
