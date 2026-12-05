//! Signing in through `Auth`, against the fake server.

mod support;

use std::sync::Arc;

use posthouse_engine::auth::Auth;
use posthouse_engine::engine::EngineError;
use posthouse_engine::sync::AppVersion;
use posthouse_protocol::{Assertion, NewDevice, Platform};
use support::{FakeServer, PASSWORD, SIGN_IN_ADDRESS};

fn auth(server: &FakeServer) -> Auth {
    let app = AppVersion {
        platform: Platform::Mac,
        version: "1.4.0".into(),
        build: "212".into(),
    };
    Auth::with_transport(
        app,
        Arc::new(server.clone()),
        tokio::runtime::Handle::current(),
    )
}

fn device() -> NewDevice {
    NewDevice {
        name: "Joel's MacBook Pro".into(),
        platform: Platform::Mac,
    }
}

#[tokio::test]
async fn a_password_sign_in_returns_a_token_pair() {
    let server = FakeServer::new();

    let pair = auth(&server)
        .sign_in_password(SIGN_IN_ADDRESS.into(), PASSWORD.into(), device())
        .await
        .unwrap();

    assert_eq!(pair.access_token, "pha_1");
    assert_eq!(server.requests_to("/auth/password").len(), 1);
}

#[tokio::test]
async fn a_wrong_password_fails_as_signed_out() {
    let server = FakeServer::new();

    let answer = auth(&server)
        .sign_in_password(SIGN_IN_ADDRESS.into(), "wrong".into(), device())
        .await;

    assert_eq!(answer, Err(EngineError::SignedOut));
}

#[tokio::test]
async fn a_passkey_sign_in_answers_the_challenge_it_began_with() {
    let server = FakeServer::new();
    let auth = auth(&server);

    let options = auth.passkey_begin().await.unwrap();
    assert_eq!(options.public_key.rp_id, "posthouse.email");
    let assertion = Assertion {
        id: "AbCdEf".into(),
        client_data_json: "eyJ0eXBlIjoid2ViYXV0aG4uZ2V0In0".into(),
        authenticator_data: "SZYN5YgOjGh0NBcPZHZgW4".into(),
        signature: "MEUCIQ".into(),
        user_handle: "AZOk8nwe".into(),
    };
    let pair = auth.passkey_finish(assertion, device()).await.unwrap();

    assert_eq!(pair.access_token, "pha_1");
}

#[tokio::test]
async fn passkey_finish_without_begin_is_a_bug() {
    let server = FakeServer::new();
    let assertion = Assertion {
        id: String::new(),
        client_data_json: String::new(),
        authenticator_data: String::new(),
        signature: String::new(),
        user_handle: String::new(),
    };

    let answer = auth(&server).passkey_finish(assertion, device()).await;

    assert!(matches!(answer, Err(EngineError::Bug { .. })));
    assert!(server.requests().is_empty());
}
