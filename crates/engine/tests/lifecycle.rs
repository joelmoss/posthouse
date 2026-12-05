//! The engine's lifetime and signing in and out, through the public API
//! against the fake server: stopping, dropping, sign-out's edge cases, the
//! shared backoff and `Auth`'s retries (docs/engine.md, "Sync").

mod support;

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use posthouse_engine::auth::Auth;
use posthouse_engine::engine::{
    Engine, EngineConfig, EngineError, Observer, Seams, SignedOutReason, SyncStatus, TokenStore,
};
use posthouse_engine::log::{LogLevel, Logger};
use posthouse_engine::store::View;
use posthouse_engine::sync::AppVersion;
use posthouse_engine::sync::transport::{Request, TransportError};
use posthouse_protocol::{Assertion, NewDevice, Platform, TokenPair};
use support::{FakeServer, PASSWORD, SIGN_IN_ADDRESS, problem, to};
use tempfile::TempDir;
use tokio::sync::Notify;
use uuid::Uuid;

#[derive(Clone, Debug, PartialEq)]
enum Heard {
    Views(Vec<View>),
    Status(SyncStatus),
    SignedOut(SignedOutReason),
}

/// The observer, token store and logger, recording what they hear.
#[derive(Default)]
struct Recorder {
    heard: Mutex<Vec<Heard>>,
    changed: Notify,
}

impl Recorder {
    fn hear(&self, heard: Heard) {
        self.heard.lock().unwrap().push(heard);
        self.changed.notify_waiters();
    }

    fn heard(&self) -> Vec<Heard> {
        self.heard.lock().unwrap().clone()
    }

    async fn wait_for(&self, done: impl Fn(&[Heard]) -> bool) {
        loop {
            let changed = self.changed.notified();
            if done(&self.heard()) {
                return;
            }
            changed.await;
        }
    }

    /// Waits for the `n`th time the engine goes idle.
    async fn idle(&self, n: usize) {
        self.wait_for(|heard| {
            heard
                .iter()
                .filter(|h| **h == Heard::Status(SyncStatus::Idle))
                .count()
                >= n
        })
        .await;
    }
}

impl Observer for Recorder {
    fn views_changed(&self, views: Vec<View>) {
        self.hear(Heard::Views(views));
    }
    fn status(&self, status: SyncStatus) {
        self.hear(Heard::Status(status));
    }
    fn signed_out(&self, reason: SignedOutReason) {
        self.hear(Heard::SignedOut(reason));
    }
}

impl TokenStore for Recorder {
    fn save(&self, _: TokenPair) {}
}

impl Logger for Recorder {
    fn log(&self, _: LogLevel, _: String) {}
}

fn app() -> AppVersion {
    AppVersion {
        platform: Platform::Mac,
        version: "1.4.0".into(),
        build: "212".into(),
    }
}

struct Harness {
    server: FakeServer,
    engine: Engine,
    recorder: Arc<Recorder>,
    _dir: TempDir,
}

fn harness(server: FakeServer) -> Harness {
    let dir = tempfile::tempdir().unwrap();
    let (engine, recorder) = open(&server, dir.path().join("engine"));
    Harness {
        server,
        engine,
        recorder,
        _dir: dir,
    }
}

fn open(server: &FakeServer, data_dir: PathBuf) -> (Engine, Arc<Recorder>) {
    let recorder = Arc::new(Recorder::default());
    let config = EngineConfig {
        data_dir,
        server_url: "https://posthouse.test".into(),
        app: app(),
    };
    let seams = Seams {
        transport: Arc::new(server.clone()),
        runtime: tokio::runtime::Handle::current(),
        jitter: Arc::new(|| 0.0),
        log_level: LogLevel::Warn,
    };
    let engine = Engine::open_with(
        config,
        server.sign_in(),
        recorder.clone(),
        recorder.clone(),
        recorder.clone(),
        seams,
    )
    .unwrap();
    (engine, recorder)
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

#[tokio::test]
async fn a_huge_retry_after_on_a_sign_in_doesnt_overflow() {
    let server = FakeServer::new();
    server.fail_next(
        to("/auth/password"),
        Ok(problem(429, "rate-limited", Some(u64::MAX))),
    );

    let answer = auth(&server)
        .sign_in_password(SIGN_IN_ADDRESS.into(), PASSWORD.into(), device())
        .await;

    let Err(EngineError::TryLater { retry_at }) = answer else {
        panic!("{answer:?}")
    };
    assert!(about(retry_at, 24 * 60 * 60), "{retry_at:?}");
}

#[tokio::test(start_paused = true)]
async fn a_huge_retry_after_in_the_loop_doesnt_overflow() {
    let server = FakeServer::new();
    server.add_mailbox();
    let h = harness(server);
    h.engine.start();
    h.recorder.idle(1).await;

    h.server.fail_next(
        to("/changes"),
        Ok(problem(503, "unavailable", Some(u64::MAX))),
    );
    h.engine.sync_now();
    h.recorder
        .wait_for(|heard| {
            heard
                .iter()
                .any(|h| matches!(h, Heard::Status(SyncStatus::Offline { .. })))
        })
        .await;
    h.recorder.idle(2).await;

    let changes = h.server.requests_to("/changes");
    let [.., failed, retried] = changes.as_slice() else {
        panic!("{changes:?}")
    };
    assert_eq!(retried.at - failed.at, Duration::from_secs(24 * 60 * 60));
}

// Backoff

/// Changes requests for this Mailbox.
fn changes_of(mailbox: Uuid) -> impl Fn(&Request) -> bool + Send + 'static {
    let path = format!("/v1/mailboxes/{mailbox}/changes");
    move |request: &Request| request.path == path
}

#[tokio::test(start_paused = true)]
async fn the_shared_retry_waits_for_the_longest_retry_after_whichever_mailbox_fails_first() {
    for busy_first in [true, false] {
        let server = FakeServer::new();
        let first = server.add_mailbox();
        let second = server.add_mailbox();
        let h = harness(server);
        h.engine.start();
        h.recorder.idle(1).await;

        let (busy, offline) = if busy_first {
            (first, second)
        } else {
            (second, first)
        };
        h.server
            .fail_next(changes_of(busy), Ok(problem(503, "unavailable", Some(30))));
        h.server.fail_next(changes_of(offline), no_route());
        h.engine.sync_now();
        h.recorder.idle(2).await;

        for mailbox in [busy, offline] {
            let changes = h.server.requests_to(&format!("{mailbox}/changes"));
            let [.., failed, retried] = changes.as_slice() else {
                panic!("{changes:?}")
            };
            assert_eq!(
                retried.at - failed.at,
                Duration::from_secs(30),
                "busy first: {busy_first}"
            );
        }
    }
}
