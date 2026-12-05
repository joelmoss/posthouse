//! The engine's lifetime and signing in and out, through the public API
//! against the fake server: stopping, dropping, sign-out's edge cases, the
//! shared backoff and `Auth`'s retries (docs/engine.md, "Sync").

mod support;

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use posthouse_engine::auth::Auth;
use posthouse_engine::engine::EngineError;
use posthouse_engine::sync::AppVersion;
use posthouse_engine::sync::transport::TransportError;
use posthouse_protocol::{Assertion, NewDevice, Platform};
use support::{FakeServer, PASSWORD, SIGN_IN_ADDRESS, problem, to};

fn app() -> AppVersion {
    AppVersion {
        platform: Platform::Mac,
        version: "1.4.0".into(),
        build: "212".into(),
    }
}

fn no_route() -> Result<posthouse_engine::sync::transport::Response, TransportError> {
    Err(TransportError("no route".into()))
}

fn auth(server: &FakeServer) -> Auth {
    Auth::with_transport(
        app(),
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

fn assertion() -> Assertion {
    Assertion {
        id: "AbCdEf".into(),
        client_data_json: "eyJ0eXBlIjoid2ViYXV0aG4uZ2V0In0".into(),
        authenticator_data: "SZYN5YgOjGh0NBcPZHZgW4".into(),
        signature: "MEUCIQ".into(),
        user_handle: "AZOk8nwe".into(),
    }
}

/// `retry_at` is `seconds` from now, give or take a second.
fn about(retry_at: SystemTime, seconds: u64) -> bool {
    let wanted = SystemTime::now() + Duration::from_secs(seconds);
    let gap = match retry_at.duration_since(wanted) {
        Ok(gap) => gap,
        Err(e) => e.duration(),
    };
    gap <= Duration::from_secs(1)
}

// Auth

#[tokio::test]
async fn passkey_finish_with_no_answer_can_be_tried_again() {
    let server = FakeServer::new();
    let auth = auth(&server);
    auth.passkey_begin().await.unwrap();
    server.fail_next(to("/auth/passkey/finish"), no_route());

    let first = auth.passkey_finish(assertion(), device()).await;
    let second = auth.passkey_finish(assertion(), device()).await;

    assert_eq!(first, Err(EngineError::Offline));
    assert_eq!(second.unwrap().access_token, "pha_1");
}

#[tokio::test]
async fn a_refused_passkey_finish_forgets_the_challenge() {
    let server = FakeServer::new();
    let auth = auth(&server);
    auth.passkey_begin().await.unwrap();
    server.fail_next(
        to("/auth/passkey/finish"),
        Ok(problem(401, "sign-in-failed", None)),
    );

    let first = auth.passkey_finish(assertion(), device()).await;
    let second = auth.passkey_finish(assertion(), device()).await;

    assert_eq!(first, Err(EngineError::SignedOut));
    assert!(matches!(second, Err(EngineError::Bug { .. })));
}

#[tokio::test]
async fn a_locked_out_password_sign_in_says_when_to_try_again() {
    let server = FakeServer::new();
    server.fail_next(
        to("/auth/password"),
        Ok(problem(429, "rate-limited", Some(900))),
    );

    let answer = auth(&server)
        .sign_in_password(SIGN_IN_ADDRESS.into(), PASSWORD.into(), device())
        .await;

    let Err(EngineError::TryLater { retry_at }) = answer else {
        panic!("{answer:?}")
    };
    assert!(about(retry_at, 900), "{retry_at:?}");
}

#[tokio::test]
async fn a_rate_limited_passkey_sign_in_says_when_to_try_again() {
    let server = FakeServer::new();
    server.fail_next(
        to("/auth/passkey/begin"),
        Ok(problem(429, "rate-limited", Some(30))),
    );

    let answer = auth(&server).passkey_begin().await;

    let Err(EngineError::TryLater { retry_at }) = answer else {
        panic!("{answer:?}")
    };
    assert!(about(retry_at, 30), "{retry_at:?}");
}
