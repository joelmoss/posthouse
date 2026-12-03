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
async fn register(
    state: &AppState,
    authenticator: &mut SoftPasskey,
    user: Uuid,
    discoverable: Option<bool>,
) -> Result<Uuid, RegistrationError> {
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
    let mut credential = serde_json::to_value(&credential).unwrap();
    credential["extensions"] = match discoverable {
        Some(rk) => json!({ "credProps": { "rk": rk } }),
        None => json!({}),
    };
    let credential: RegisterPublicKeyCredential = serde_json::from_value(credential).unwrap();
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
