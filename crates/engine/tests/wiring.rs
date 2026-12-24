//! `Engine::open` and `Auth::new` as an app calls them: the real transport
//! on the engine's own runtime, from threads that aren't tokio's. Nothing
//! listens on the server's port, so every request goes unanswered.

use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use posthouse_engine::auth::Auth;
use posthouse_engine::engine::{
    Engine, EngineConfig, EngineError, Observer, SignedOutReason, SyncStatus, TokenSaveError,
    TokenStore,
};
use posthouse_engine::log::{LogLevel, Logger};
use posthouse_engine::store::View;
use posthouse_engine::sync::AppVersion;
use posthouse_protocol::{NewDevice, Platform, TokenPair};
use uuid::Uuid;

const NOWHERE: &str = "http://127.0.0.1:1";

fn app() -> AppVersion {
    AppVersion {
        platform: Platform::Mac,
        version: "1.4.0".into(),
        build: "212".into(),
    }
}

struct Callbacks(Mutex<Sender<SyncStatus>>);

impl Observer for Callbacks {
    fn views_changed(&self, _: Vec<View>) {}
    fn status(&self, status: SyncStatus) {
        let _ = self.0.lock().unwrap().send(status);
    }
    fn actions_dropped(&self) {}
    fn signed_out(&self, _: SignedOutReason) {}
}

impl TokenStore for Callbacks {
    fn save(&self, _: TokenPair) -> Result<(), TokenSaveError> {
        Ok(())
    }
}

impl Logger for Callbacks {
    fn log(&self, _: LogLevel, _: String) {}
}

#[test]
fn an_engine_with_no_server_goes_offline_and_stops() {
    let dir = tempfile::tempdir().unwrap();
    let (statuses, heard) = channel();
    let callbacks = Arc::new(Callbacks(Mutex::new(statuses)));
    let config = EngineConfig {
        data_dir: dir.path().join("engine"),
        server_url: NOWHERE.into(),
        app: app(),
        signed_in: None,
    };
    let tokens = TokenPair {
        device_id: Uuid::from_u128(1),
        access_token: "pha_1".into(),
        access_expires_at: "2999-01-01T00:00:00Z".into(),
        refresh_token: "phr_1".into(),
        refresh_expires_at: "2999-01-01T00:00:00Z".into(),
    };
    let engine = Engine::open(
        config,
        tokens,
        callbacks.clone(),
        callbacks.clone(),
        callbacks,
    )
    .unwrap();

    engine.start();
    loop {
        let status = heard.recv_timeout(Duration::from_secs(30)).unwrap();
        if matches!(status, SyncStatus::Offline { .. }) {
            break;
        }
    }
    futures::executor::block_on(engine.stop());
}

#[test]
fn auth_with_no_server_fails_offline() {
    let auth = Auth::new(NOWHERE, app()).unwrap();
    let device = NewDevice {
        name: "Test".into(),
        platform: Platform::Mac,
    };

    let answer = futures::executor::block_on(auth.sign_in_password(
        "joel@example.com".into(),
        "password".into(),
        device,
    ));

    assert_eq!(answer, Err(EngineError::Offline));
}
