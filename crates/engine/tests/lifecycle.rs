//! The engine's lifetime and signing in and out, through the public API
//! against the fake server: stopping, dropping, sign-out's edge cases, the
//! shared backoff and `Auth`'s retries (docs/engine.md, "Sync").

mod support;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use posthouse_engine::auth::{Auth, KeptStore};
use posthouse_engine::engine::{
    ATTACHMENTS_KEPT, Engine, EngineConfig, EngineError, Observer, Seams, SignedOutReason,
    SyncStatus, TokenSaveError, TokenStore, UPLOAD_PIECE,
};
use posthouse_engine::log::{LogLevel, Logger};
use posthouse_engine::store::{DraftContent, LastMe, Store, View};
use posthouse_engine::sync::AppVersion;
use posthouse_engine::sync::transport::{Request, Response, TransportError};
use posthouse_protocol::{Assertion, LabelRole, NewDevice, Platform, TokenPair};
use support::{FakeServer, PASSWORD, SIGN_IN_ADDRESS, json, problem, to};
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
    logs: Mutex<Vec<String>>,
    /// The Keychain is locked: no pair is kept.
    locked: AtomicBool,
    /// Every refresh token offered to the token store.
    offered: Mutex<Vec<String>>,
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

    fn signed_out(&self) -> Vec<SignedOutReason> {
        self.heard()
            .iter()
            .filter_map(|h| match h {
                Heard::SignedOut(reason) => Some(*reason),
                _ => None,
            })
            .collect()
    }
}

impl Observer for Recorder {
    fn views_changed(&self, views: Vec<View>) {
        self.hear(Heard::Views(views));
    }
    fn status(&self, status: SyncStatus) {
        self.hear(Heard::Status(status));
    }
    fn actions_dropped(&self) {}
    fn signed_out(&self, reason: SignedOutReason) {
        self.hear(Heard::SignedOut(reason));
    }
}

impl TokenStore for Recorder {
    fn save(&self, pair: TokenPair) -> Result<(), TokenSaveError> {
        self.offered.lock().unwrap().push(pair.refresh_token);
        if self.locked.load(Ordering::SeqCst) {
            return Err(TokenSaveError("the Keychain is locked".into()));
        }
        Ok(())
    }
}

impl Logger for Recorder {
    fn log(&self, _: LogLevel, message: String) {
        self.logs.lock().unwrap().push(message);
    }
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
    dir: TempDir,
}

impl Harness {
    fn data_dir(&self) -> PathBuf {
        self.dir.path().join("engine")
    }
}

fn harness(server: FakeServer) -> Harness {
    let dir = tempfile::tempdir().unwrap();
    let (engine, recorder) = open(&server, dir.path().join("engine"));
    Harness {
        server,
        engine,
        recorder,
        dir,
    }
}

fn open(server: &FakeServer, data_dir: PathBuf) -> (Engine, Arc<Recorder>) {
    let (engine, recorder) = try_open(server, data_dir);
    (engine.unwrap(), recorder)
}

fn try_open(
    server: &FakeServer,
    data_dir: PathBuf,
) -> (Result<Engine, EngineError>, Arc<Recorder>) {
    try_open_as(server, data_dir, None)
}

/// Opens as a sign-in does, for this User and History, or as a launch does.
fn try_open_as(
    server: &FakeServer,
    data_dir: PathBuf,
    signed_in: Option<LastMe>,
) -> (Result<Engine, EngineError>, Arc<Recorder>) {
    let recorder = Arc::new(Recorder::default());
    let config = EngineConfig {
        data_dir,
        server_url: "https://posthouse.test".into(),
        app: app(),
        signed_in,
    };
    let seams = Seams {
        transport: Arc::new(server.clone()),
        runtime: tokio::runtime::Handle::current(),
        jitter: Arc::new(|| 0.0),
        clock: Arc::new(std::time::SystemTime::now),
        log_level: LogLevel::Warn,
        upload_piece: UPLOAD_PIECE,
        attachments_kept: ATTACHMENTS_KEPT,
    };
    let engine = Engine::open_with(
        config,
        server.sign_in(),
        recorder.clone(),
        recorder.clone(),
        recorder.clone(),
        seams,
    );
    (engine, recorder)
}

/// Who a sign-in is, and the History it is in, as `Auth::kept_store` learns them.
fn signed_in(server: &FakeServer) -> LastMe {
    LastMe {
        user_id: server.user(),
        history: server.history(),
    }
}

/// Lets every task run until all of them wait, on the paused clock.
async fn settle() {
    tokio::time::sleep(Duration::from_millis(1)).await;
}

fn no_route() -> Result<Response, TransportError> {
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

// Stopping and dropping

#[tokio::test(start_paused = true)]
async fn start_during_a_stop_waits_for_the_old_loop_to_exit() {
    let server = FakeServer::new();
    server.add_mailbox();
    let h = harness(server);
    h.engine.start();
    h.recorder.idle(1).await;
    // Only a refresh is waited for: the rest is cut off.
    h.server.expire_access_tokens();
    let (arrived, release) = h.server.gate(to("/auth/refresh"));
    h.engine.sync_now();
    arrived.await.unwrap();

    let mut stop = std::pin::pin!(h.engine.stop());
    assert!(futures::poll!(stop.as_mut()).is_pending());
    h.engine.start();
    settle().await;
    let me_while_stopping = h.server.requests_to("/v1/me").len();
    release.send(()).unwrap();
    stop.await;
    h.recorder.idle(2).await;

    assert_eq!(me_while_stopping, 1);
    assert_eq!(h.server.requests_to("/v1/me").len(), 2);
}

#[tokio::test(start_paused = true)]
async fn every_stop_waits_for_the_loop_to_exit() {
    let server = FakeServer::new();
    server.add_mailbox();
    let h = harness(server);
    h.engine.start();
    h.recorder.idle(1).await;
    // Only a refresh is waited for: the rest is cut off.
    h.server.expire_access_tokens();
    let (arrived, release) = h.server.gate(to("/auth/refresh"));
    h.engine.sync_now();
    arrived.await.unwrap();

    let mut first = std::pin::pin!(h.engine.stop());
    let mut second = std::pin::pin!(h.engine.stop());
    assert!(futures::poll!(first.as_mut()).is_pending());
    assert!(futures::poll!(second.as_mut()).is_pending());
    release.send(()).unwrap();
    tokio::join!(first, second);
}

#[tokio::test(start_paused = true)]
async fn a_dropped_engines_loop_deletes_nothing_and_calls_nothing() {
    let server = FakeServer::new();
    server.add_mailbox();
    let Harness {
        server,
        engine,
        recorder,
        dir,
    } = harness(server);
    engine.start();
    recorder.idle(1).await;
    // Only a refresh is waited for: the rest is cut off.
    server.revoke();
    let (arrived, release) = server.gate(to("/auth/refresh"));
    engine.sync_now();
    arrived.await.unwrap();

    let heard = recorder.heard().len();
    drop(engine);
    release.send(()).unwrap();
    tokio::time::sleep(Duration::from_secs(3600)).await;

    assert!(dir.path().join("engine").join("store.sqlite").exists());
    assert_eq!(recorder.heard().len(), heard, "{:?}", recorder.heard());
    // The refresh that found the Device revoked was the loop's last request.
    assert!(
        server
            .requests()
            .last()
            .unwrap()
            .path
            .ends_with("/auth/refresh")
    );
}

/// The whole data directory is left, not only the store: the next engine to
/// open it is the newer one.
#[tokio::test(start_paused = true)]
async fn a_newer_engines_data_directory_is_refused_and_left_as_it_was() {
    let server = FakeServer::new();
    let dir = tempfile::tempdir().unwrap();
    let data_dir = dir.path().join("engine");
    drop(open(&server, data_dir.clone()));
    let store = data_dir.join("store.sqlite");
    let conn = rusqlite::Connection::open(&store).unwrap();
    conn.pragma_update(None, "user_version", 999).unwrap();
    drop(conn);
    std::fs::remove_dir(data_dir.join("bodies")).unwrap();
    let before = std::fs::read(&store).unwrap();

    let refused = try_open(&server, data_dir.clone()).0.map(|_| ());

    assert_eq!(refused, Err(EngineError::StoreTooNew));
    let left: Vec<_> = std::fs::read_dir(&data_dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(left, ["store.sqlite"]);
    assert_eq!(std::fs::read(&store).unwrap(), before);
}

// A store that won't open at launch

/// Ways a store won't open that a real Mac can meet. Each may be passing, or hold what the server
/// doesn't, so nothing in the folder may change.
#[cfg(unix)]
#[derive(Clone, Copy, Debug)]
enum Broken {
    /// Not a database, so its version can't be read either.
    NotADatabase,
    /// Its first page is there, and what the schema should say isn't.
    Corrupt,
    /// An older engine's, whose migration fails with changes still in its WAL.
    MigrationFails,
    Unreadable,
    ReadOnly,
    FolderUnreadable,
    /// The store opens, then `bodies/` can't be made. Its last changes are still in the WAL.
    BodiesBlocked,
    /// The store opens, then who it belongs to can't be read, with changes still in its WAL.
    OwnerUnreadable,
}

/// A connection that leaves every change it makes in the WAL, as an app that quit does.
#[cfg(unix)]
fn leaving_a_wal(path: &Path) -> rusqlite::Connection {
    let conn = rusqlite::Connection::open(path).unwrap();
    let no_checkpoint = rusqlite::config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE;
    conn.set_db_config(no_checkpoint, true).unwrap();
    conn.pragma_update(None, "wal_autocheckpoint", 0).unwrap();
    conn
}

/// Every file in the folder and its bytes, but the `-shm`, which SQLite works out again from the WAL.
#[cfg(unix)]
fn files(dir: &Path) -> Vec<(String, Vec<u8>)> {
    let mut files: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap())
        .filter(|entry| entry.file_type().unwrap().is_file())
        .filter(|entry| entry.file_name() != "store.sqlite-shm")
        .map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            (name, std::fs::read(entry.path()).unwrap())
        })
        .collect();
    files.sort();
    files
}

/// The store stays as it was, and opens with everything still in it once the cause has passed. The
/// reason goes to Sentry, so it names neither the folder nor anything in it.
#[cfg(unix)]
#[tokio::test(start_paused = true)]
async fn a_store_that_wont_open_at_launch_is_left_as_it_was_until_it_does() {
    use Broken::*;
    for broken in [
        NotADatabase,
        Corrupt,
        MigrationFails,
        Unreadable,
        ReadOnly,
        FolderUnreadable,
        BodiesBlocked,
        OwnerUnreadable,
    ] {
        let server = FakeServer::new();
        let mailbox = server.add_mailbox();
        let view = inbox(&server, mailbox);
        server.deliver(mailbox, "Lunch?", "ann@example.org", &[view.label_id]);
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().join("joel@example.com");
        let (engine, recorder) = open(&server, data_dir.clone());
        engine.start();
        recorder.idle(1).await;
        engine.stop().await;
        drop(engine);
        settle().await;
        let path = data_dir.join("store.sqlite");
        let whole = std::fs::read(&path).unwrap();
        let (version, _) = version_and_subjects(&path);
        match broken {
            NotADatabase => std::fs::write(&path, b"Lunch? ann@example.org".repeat(300)).unwrap(),
            Corrupt => {
                let mut bytes = whole.clone();
                bytes[100..4096].fill(0xff);
                std::fs::write(&path, bytes).unwrap();
            }
            MigrationFails => {
                let conn = leaving_a_wal(&path);
                conn.pragma_update(None, "user_version", 3).unwrap();
            }
            BodiesBlocked => {
                leaving_a_wal(&path)
                    .execute_batch("CREATE TABLE unsent (what TEXT)")
                    .unwrap();
                std::fs::remove_dir_all(data_dir.join("bodies")).unwrap();
                std::fs::write(data_dir.join("bodies"), "").unwrap();
            }
            OwnerUnreadable => {
                let changed = leaving_a_wal(&path)
                    .execute("UPDATE last_me SET history = CAST('Lunch?' AS BLOB)", [])
                    .unwrap();
                assert_eq!(changed, 1);
            }
            Unreadable => set_mode(&path, 0o000),
            ReadOnly => set_mode(&path, 0o444),
            FolderUnreadable => set_mode(&data_dir, 0o000),
        }
        let readable = |readable: bool| match broken {
            Unreadable => set_mode(&path, if readable { 0o644 } else { 0o000 }),
            FolderUnreadable => set_mode(&data_dir, if readable { 0o755 } else { 0o000 }),
            _ => {}
        };
        readable(true);
        let before = files(&data_dir);
        readable(false);

        let failed = try_open(&server, data_dir.clone()).0.map(|_| ());
        let again = try_open(&server, data_dir.clone()).0.map(|_| ());

        readable(true);
        assert_eq!(files(&data_dir), before, "{broken:?}");
        for failed in [failed, again] {
            let Err(EngineError::Bug { reason }) = failed else {
                panic!("{broken:?}: {failed:?}")
            };
            for private in ["example", "Lunch", "joel", "store.sqlite"] {
                assert!(!reason.contains(private), "{broken:?}: {reason}");
            }
        }

        match broken {
            NotADatabase | Corrupt => std::fs::write(&path, &whole).unwrap(),
            MigrationFails => {
                let conn = rusqlite::Connection::open(&path).unwrap();
                conn.pragma_update(None, "user_version", version).unwrap();
            }
            BodiesBlocked => std::fs::remove_file(data_dir.join("bodies")).unwrap(),
            OwnerUnreadable => {
                let conn = rusqlite::Connection::open(&path).unwrap();
                conn.execute("DELETE FROM last_me", []).unwrap();
            }
            _ => set_mode(&path, 0o644),
        }
        let (engine, _) = open(&server, data_dir);
        assert_eq!(
            engine.store().unwrap().row_count(view).unwrap(),
            1,
            "{broken:?}"
        );
    }
}

/// Where opening an older engine's store fails, once its migrations have run.
#[cfg(unix)]
#[derive(Clone, Copy, Debug)]
enum Refused {
    /// At a launch, `bodies/` can't be made.
    LaunchWithNoBodies,
    /// At a sign-in, the check finds the store is this User's, and `bodies/` can't be made.
    CheckWithNoBodies,
    /// The server can't be reached to say who signed in.
    CheckOffline,
    /// The User can't open the Mailbox in it.
    CheckNotTheirs,
    /// The store doesn't say whose it is as a sign-in opens it.
    SignInNotConfirmed,
}

/// The migrations the engine before `last_me` knew.
#[cfg(unix)]
const EARLIER: [&str; 3] = [
    include_str!("../src/store/migrations/0001_store.sql"),
    include_str!("../src/store/migrations/0002_bodies.sql"),
    include_str!("../src/store/migrations/0003_history.sql"),
];

/// Makes the store that engine left, with one Message, whose changes are all in the WAL if it quit
/// with the store open.
#[cfg(unix)]
fn older_store(path: &Path, mailbox: Uuid, wal_left: bool) {
    let conn = if wal_left {
        leaving_a_wal(path)
    } else {
        rusqlite::Connection::open(path).unwrap()
    };
    conn.pragma_update_and_check(None, "journal_mode", "WAL", |_| Ok(()))
        .unwrap();
    for sql in EARLIER {
        conn.execute_batch(sql).unwrap();
    }
    conn.pragma_update(None, "user_version", 3).unwrap();
    conn.execute(
        "INSERT INTO mailboxes (id, workspace_id, version) VALUES (?1, ?1, 1)",
        [mailbox],
    )
    .unwrap();
    conn.execute(
        r#"INSERT INTO messages (mailbox_id, id, thread_id, version, raw, size, received_at,
             "from", "to", cc, reply_to, subject, snippet, attachments, read, starred, answered)
           VALUES (?1, ?1, ?1, 1, ?2, 100, '2026-12-01T09:00:00Z',
             '[]', '[]', '[]', '[]', 'Lunch?', 'Hi', '[]', 0, 0, 0)"#,
        rusqlite::params![mailbox, "0".repeat(64)],
    )
    .unwrap();
}

/// The store's version, and the subjects in it.
#[cfg(unix)]
fn version_and_subjects(path: &Path) -> (i64, Vec<String>) {
    let conn = rusqlite::Connection::open(path).unwrap();
    let version = conn
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .unwrap();
    let subjects = conn
        .prepare("SELECT subject FROM messages")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    (version, subjects)
}

/// The engine before can still open an older store that this one couldn't: nothing is migrated
/// until everything that can fail has worked. A later open that works migrates it.
#[cfg(unix)]
#[tokio::test(start_paused = true)]
async fn an_older_store_is_left_unmigrated_until_an_open_works() {
    use Refused::*;
    let mut changed = vec![];
    for refused in [
        LaunchWithNoBodies,
        CheckWithNoBodies,
        CheckOffline,
        CheckNotTheirs,
        SignInNotConfirmed,
    ] {
        for wal_left in [true, false] {
            let server = FakeServer::new();
            let listed = server.add_mailbox();
            let mailbox = match refused {
                CheckNotTheirs => Uuid::now_v7(),
                _ => listed,
            };
            let dir = tempfile::tempdir().unwrap();
            let data_dir = dir.path().join("engine");
            std::fs::create_dir(&data_dir).unwrap();
            let path = data_dir.join("store.sqlite");
            older_store(&path, mailbox, wal_left);
            assert_eq!(data_dir.join("store.sqlite-wal").exists(), wal_left);
            let blocked = matches!(refused, LaunchWithNoBodies | CheckWithNoBodies);
            if blocked {
                std::fs::write(data_dir.join("bodies"), "").unwrap();
            }
            let before = files(&data_dir);
            let signed_in = signed_in(&server);

            match refused {
                LaunchWithNoBodies => {
                    let failed = try_open(&server, data_dir.clone()).0.map(|_| ());
                    assert!(matches!(failed, Err(EngineError::Bug { .. })), "{failed:?}");
                }
                SignInNotConfirmed => {
                    let failed = try_open_as(&server, data_dir.clone(), Some(signed_in));
                    assert_eq!(failed.0.map(|_| ()), Err(EngineError::StoreNotConfirmed));
                }
                CheckWithNoBodies | CheckOffline | CheckNotTheirs => {
                    let tokens = server.sign_in();
                    if matches!(refused, CheckOffline) {
                        server.set_offline(true);
                    }
                    let kept = auth(&server).kept_store(&data_dir, &tokens).await;
                    match refused {
                        CheckOffline => assert_eq!(kept, Err(EngineError::Offline)),
                        CheckNotTheirs => assert_eq!(kept, Ok(KeptStore::Unreadable { signed_in })),
                        _ => assert!(matches!(kept, Err(EngineError::Bug { .. })), "{kept:?}"),
                    }
                }
            }
            settle().await;

            if files(&data_dir) != before {
                changed.push((refused, wal_left));
                continue;
            }
            // On a copy, since reading it checks the WAL in.
            let copy = tempfile::tempdir().unwrap();
            for (name, bytes) in &before {
                std::fs::write(copy.path().join(name), bytes).unwrap();
            }
            let read = version_and_subjects(&copy.path().join("store.sqlite"));
            assert_eq!(read, (3, vec!["Lunch?".into()]));

            if blocked {
                std::fs::remove_file(data_dir.join("bodies")).unwrap();
            }
            drop(open(&server, data_dir.clone()));
            settle().await;
            assert!(!data_dir.join("store.sqlite-wal").exists());
            assert_eq!(version_and_subjects(&path), (17, vec!["Lunch?".into()]));
        }
    }
    assert!(changed.is_empty(), "changed: {changed:?}");
}

/// What another copy of the app does to an older store while a sign-in asks the server whose it is.
#[cfg(unix)]
#[derive(Clone, Copy, Debug)]
enum Meanwhile {
    /// A newer version upgrades it.
    Upgraded,
    /// The same User signs in there.
    Claimed,
    /// Someone else does.
    ClaimedByAnother,
}

#[cfg(unix)]
#[tokio::test(start_paused = true)]
async fn an_older_store_that_changes_during_the_check_is_looked_at_again() {
    use Meanwhile::*;
    for meanwhile in [Upgraded, Claimed, ClaimedByAnother] {
        let server = FakeServer::new();
        let mailbox = server.add_mailbox();
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().join("engine");
        std::fs::create_dir(&data_dir).unwrap();
        let path = data_dir.join("store.sqlite");
        older_store(&path, mailbox, false);
        let signed_in = signed_in(&server);
        let (arrived, release) = server.gate(to("/me"));
        let (auth, tokens) = (auth(&server), server.sign_in());
        let check = auth.kept_store(&data_dir, &tokens);

        let (kept, ()) = tokio::join!(check, async {
            arrived.await.unwrap();
            if matches!(meanwhile, Upgraded) {
                let conn = rusqlite::Connection::open(&path).unwrap();
                conn.pragma_update(None, "user_version", 999).unwrap();
            } else {
                let mut last = signed_in;
                if matches!(meanwhile, ClaimedByAnother) {
                    last.user_id = Uuid::now_v7();
                }
                let store = Store::open(&path).unwrap();
                store.write(move |w| w.set_last_me(last)).unwrap();
            }
            release.send(()).unwrap();
        });

        let expected = match meanwhile {
            Upgraded => Err(EngineError::StoreTooNew),
            Claimed => Ok(KeptStore::Usable { signed_in }),
            ClaimedByAnother => Ok(KeptStore::Unreadable { signed_in }),
        };
        assert_eq!(kept, expected, "{meanwhile:?}");
        assert_eq!(version_and_subjects(&path).1, ["Lunch?"]);
    }
}

/// The database has gone, or is empty, and its changes are still in the WAL. SQLite would drop them
/// without a word, so nothing opens it.
#[cfg(unix)]
#[tokio::test(start_paused = true)]
async fn a_wal_with_no_database_is_kept_and_never_opened() {
    for empty in [true, false] {
        let server = FakeServer::new();
        let mailbox = server.add_mailbox();
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().join("engine");
        std::fs::create_dir(&data_dir).unwrap();
        let path = data_dir.join("store.sqlite");
        older_store(&path, mailbox, true);
        if empty {
            std::fs::write(&path, "").unwrap();
        } else {
            std::fs::remove_file(&path).unwrap();
        }
        let before = files(&data_dir);
        let signed_in = signed_in(&server);

        let launch = try_open(&server, data_dir.clone()).0.map(|_| ());
        let kept = auth(&server).kept_store(&data_dir, &server.sign_in()).await;
        let sign_in = try_open_as(&server, data_dir.clone(), Some(signed_in)).0;

        assert!(matches!(launch, Err(EngineError::Bug { .. })), "{launch:?}");
        assert_eq!(kept, Ok(KeptStore::Unreadable { signed_in }));
        assert_eq!(sign_in.map(|_| ()), Err(EngineError::StoreNotConfirmed));
        assert!(files(&data_dir) == before, "{empty}");
        assert!(!data_dir.join("bodies").exists());
    }
}

/// Another connection holds the store for a moment, as a backup or an old engine still closing may:
/// a launch waits, and opens it.
#[tokio::test]
async fn a_store_locked_for_a_moment_at_launch_opens() {
    let (h, view) = told_to_sign_in_again().await;
    let conn = rusqlite::Connection::open(h.data_dir().join("store.sqlite")).unwrap();
    conn.pragma_update_and_check(None, "locking_mode", "EXCLUSIVE", |_| Ok(()))
        .unwrap();
    conn.execute_batch("BEGIN EXCLUSIVE").unwrap();
    let unlock = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        drop(conn);
    });

    let (engine, _) = open(&h.server, h.data_dir());

    unlock.join().unwrap();
    assert_eq!(engine.store().unwrap().row_count(view).unwrap(), 1);
}

/// A launch with tokens and a new store, as after the person deletes one that wouldn't open. Whose
/// History the tokens are from isn't known, so a refresh the server refuses says nothing of a
/// revoke.
#[tokio::test(start_paused = true)]
async fn a_store_with_no_history_is_never_deleted_for_a_revoke() {
    for restored in [true, false] {
        let server = FakeServer::new();
        server.add_mailbox();
        let h = harness(server);
        if restored {
            h.server.restore_without_tokens();
        } else {
            h.server.revoke();
        }

        h.engine.start();
        h.recorder
            .wait_for(|heard| heard.iter().any(|h| matches!(h, Heard::SignedOut(_))))
            .await;

        assert_eq!(h.recorder.signed_out(), [SignedOutReason::SignInAgain]);
        assert!(h.data_dir().join("store.sqlite").exists());
    }
}

// Signing out

#[tokio::test(start_paused = true)]
async fn sign_out_during_a_sync_is_heard_as_signed_out_not_revoked() {
    let server = FakeServer::new();
    server.add_mailbox();
    let h = harness(server);
    h.engine.start();
    h.recorder.idle(1).await;
    // Only a refresh is waited for: the rest is cut off.
    h.server.expire_access_tokens();
    let (arrived, release) = h.server.gate(to("/auth/refresh"));
    h.engine.sync_now();
    arrived.await.unwrap();

    let (answer, ()) = tokio::join!(h.engine.sign_out(), async {
        settle().await;
        release.send(()).unwrap();
    });

    assert_eq!(answer, Ok(()));
    assert_eq!(h.recorder.signed_out(), [SignedOutReason::SignedOut]);
    assert!(!h.data_dir().exists());
}

#[tokio::test(start_paused = true)]
async fn sign_out_with_no_answer_starts_the_loop_again() {
    let server = FakeServer::new();
    server.add_mailbox();
    let h = harness(server);
    h.engine.start();
    h.recorder.idle(1).await;
    h.server.fail_next(to("/auth/sign-out"), no_route());

    assert_eq!(h.engine.sign_out().await, Err(EngineError::Offline));
    h.engine.sync_now();
    h.recorder.idle(2).await;
}

#[tokio::test(start_paused = true)]
async fn sign_out_with_a_busy_server_keeps_everything() {
    let server = FakeServer::new();
    server.add_mailbox();
    let h = harness(server);
    h.server.fail_next(
        to("/auth/sign-out"),
        Ok(problem(503, "unavailable", Some(30))),
    );

    assert_eq!(h.engine.sign_out().await, Err(EngineError::Offline));
    assert!(h.data_dir().join("store.sqlite").exists());
    assert!(h.recorder.signed_out().is_empty());
}

#[tokio::test(start_paused = true)]
async fn any_answer_to_sign_out_signs_out_here() {
    for (status, name) in [
        (426, "upgrade-required"),
        (404, "not-found"),
        (400, "bad-request"),
    ] {
        let server = FakeServer::new();
        server.add_mailbox();
        let h = harness(server);
        h.server
            .fail_next(to("/auth/sign-out"), Ok(problem(status, name, None)));

        assert_eq!(h.engine.sign_out().await, Ok(()), "{status}");
        assert!(!h.data_dir().exists(), "{status}");
        assert_eq!(h.recorder.signed_out(), [SignedOutReason::SignedOut]);
    }
}

#[cfg(unix)]
#[tokio::test(start_paused = true)]
async fn a_data_directory_that_wont_delete_fails_sign_out_until_it_does() {
    use std::os::unix::fs::PermissionsExt;

    let server = FakeServer::new();
    server.add_mailbox();
    let h = harness(server);
    h.engine.start();
    h.recorder.idle(1).await;
    let parent = h.dir.path().to_owned();
    let mode = |m| std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(m));

    mode(0o555).unwrap();
    let first = h.engine.sign_out().await;
    let heard_after_first = h.recorder.signed_out();
    h.engine.start();
    settle().await;
    let requests_after_start = h.server.requests().len();
    mode(0o755).unwrap();
    let second = h.engine.sign_out().await;

    assert!(matches!(first, Err(EngineError::Bug { .. })), "{first:?}");
    assert!(heard_after_first.is_empty());
    assert_eq!(requests_after_start, h.server.requests().len());
    assert_eq!(second, Ok(()));
    assert!(!h.data_dir().exists());
    assert_eq!(h.recorder.signed_out(), [SignedOutReason::SignedOut]);
    assert_eq!(h.server.requests_to("/auth/sign-out").len(), 1);
    assert_eq!(h.engine.sign_out().await, Err(EngineError::SignedOut));
}

/// The cleanup a failed sign-out leaves runs on the engine's runtime too,
/// so its error reaches the app's `Logger` whatever calls `sign_out()`.
#[cfg(unix)]
#[tokio::test(start_paused = true)]
async fn a_cleanup_that_fails_again_is_logged_again() {
    use std::os::unix::fs::PermissionsExt;

    let server = FakeServer::new();
    server.add_mailbox();
    let h = harness(server);
    h.engine.start();
    h.recorder.idle(1).await;
    let parent = h.dir.path().to_owned();
    let mode = |m| std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(m));

    mode(0o555).unwrap();
    let first = h.engine.sign_out().await;
    let second = h.engine.sign_out().await;
    mode(0o755).unwrap();

    assert!(matches!(first, Err(EngineError::Bug { .. })), "{first:?}");
    assert!(matches!(second, Err(EngineError::Bug { .. })), "{second:?}");
    let logs = h.recorder.logs.lock().unwrap().clone();
    let failures = logs
        .iter()
        .filter(|l| l.contains("couldn't delete the data directory"))
        .count();
    assert_eq!(failures, 2, "{logs:#?}");
}

#[tokio::test(start_paused = true)]
async fn a_sign_out_dropped_part_way_leaves_the_engine_working() {
    let server = FakeServer::new();
    server.add_mailbox();
    let h = harness(server);
    h.engine.start();
    h.recorder.idle(1).await;
    let (arrived, release) = h.server.gate(to("/changes"));
    h.engine.sync_now();
    arrived.await.unwrap();

    {
        let mut sign_out = std::pin::pin!(h.engine.sign_out());
        assert!(futures::poll!(sign_out.as_mut()).is_pending());
    }
    release.send(()).unwrap();
    h.recorder.idle(2).await;
    h.engine.sync_now();
    h.recorder.idle(3).await;

    assert_eq!(h.engine.sign_out().await, Ok(()));
    assert_eq!(h.recorder.signed_out(), [SignedOutReason::SignedOut]);
}

#[tokio::test(start_paused = true)]
async fn a_sign_out_dropped_while_the_server_answers_still_signs_out_here() {
    let server = FakeServer::new();
    server.add_mailbox();
    let h = harness(server);
    h.engine.start();
    h.recorder.idle(1).await;
    let (arrived, release) = h.server.gate(to("/auth/sign-out"));

    {
        let mut sign_out = std::pin::pin!(h.engine.sign_out());
        tokio::select! {
            answer = &mut sign_out => panic!("{answer:?}"),
            arrived = arrived => arrived.unwrap(),
        }
    }
    release.send(()).unwrap();
    let heard = h
        .recorder
        .wait_for(|heard| heard.contains(&Heard::SignedOut(SignedOutReason::SignedOut)));
    tokio::time::timeout(Duration::from_secs(3600), heard)
        .await
        .expect("signed_out was never heard");

    assert!(!h.data_dir().exists());
    assert_eq!(h.recorder.signed_out(), [SignedOutReason::SignedOut]);
    assert_eq!(h.server.requests_to("/auth/sign-out").len(), 1);
    assert_eq!(h.engine.sign_out().await, Err(EngineError::SignedOut));
}

#[cfg(unix)]
#[tokio::test(start_paused = true)]
async fn device_revoked_with_a_data_directory_that_wont_delete_fails_until_sign_out() {
    use std::os::unix::fs::PermissionsExt;

    let server = FakeServer::new();
    server.add_mailbox();
    let h = harness(server);
    h.engine.start();
    h.recorder.idle(1).await;
    let parent = h.dir.path().to_owned();
    let mode = |m| std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(m));

    mode(0o555).unwrap();
    h.server.revoke();
    h.engine.sync_now();
    h.recorder
        .wait_for(|heard| {
            heard
                .iter()
                .any(|h| matches!(h, Heard::Status(SyncStatus::Failing { .. })))
        })
        .await;
    let heard_before = h.recorder.signed_out();
    mode(0o755).unwrap();
    let answer = h.engine.sign_out().await;

    assert!(heard_before.is_empty());
    assert_eq!(answer, Ok(()));
    assert!(!h.data_dir().exists());
    assert_eq!(
        h.recorder.signed_out(),
        [SignedOutReason::DeviceRevoked { lost: Some(0) }]
    );
    assert!(h.server.requests_to("/auth/sign-out").is_empty());
}

// After a restore

/// The subjects in the Mailbox's Inbox, from the store on disk.
fn kept_subjects(data_dir: &Path, view: View) -> Vec<String> {
    let store = Store::open(data_dir.join("store.sqlite")).unwrap();
    let rows = store.rows(view, 0, 100).unwrap();
    rows.into_iter().map(|row| row.subject).collect()
}

fn inbox(server: &FakeServer, mailbox: Uuid) -> View {
    View {
        mailbox_id: mailbox,
        label_id: server.label(mailbox, LabelRole::Inbox),
    }
}

/// A Device that synced one Message, then was told to sign in again by a
/// server restored from a backup older than its tokens.
async fn told_to_sign_in_again() -> (Harness, View) {
    let server = FakeServer::new();
    let mailbox = server.add_mailbox();
    let view = inbox(&server, mailbox);
    server.deliver(mailbox, "Lunch?", "ann@example.org", &[view.label_id]);
    let h = harness(server);
    h.engine.start();
    h.recorder.idle(1).await;

    h.server.restore_without_tokens();
    h.engine.sync_now();
    h.recorder
        .wait_for(|heard| heard.contains(&Heard::SignedOut(SignedOutReason::SignInAgain)))
        .await;
    (h, view)
}

#[tokio::test(start_paused = true)]
async fn a_restore_that_lost_the_tokens_signs_out_and_keeps_the_store() {
    let (h, view) = told_to_sign_in_again().await;
    let requests = h.server.requests().len();

    // Closed, and stopped for good.
    assert_eq!(h.engine.store().err(), Some(EngineError::SignedOut));
    h.engine.start();
    h.engine.sync_now();
    settle().await;
    assert_eq!(h.server.requests().len(), requests);
    // The app still holds the engine: signing out must not reach the store.
    assert_eq!(h.engine.sign_out().await, Err(EngineError::SignedOut));

    assert_eq!(h.recorder.signed_out(), [SignedOutReason::SignInAgain]);
    assert_eq!(kept_subjects(&h.data_dir(), view), ["Lunch?"]);
}

#[tokio::test(start_paused = true)]
async fn the_same_user_signing_in_again_opens_the_kept_store_and_resyncs() {
    let (h, view) = told_to_sign_in_again().await;
    let auth = auth(&h.server);
    let labels_before = h.server.requests_to("/labels").len();
    let tokens = h.server.sign_in();

    let kept = auth.kept_store(&h.data_dir(), &tokens).await;
    let (engine, recorder) = try_open_as(&h.server, h.data_dir(), Some(signed_in(&h.server)));
    let engine = engine.unwrap();
    let opened_with = engine.store().unwrap().row_count(view).unwrap();
    let last = engine.store().unwrap().last_me().unwrap();
    engine.start();
    recorder.idle(1).await;

    let signed_in = signed_in(&h.server);
    assert_eq!(kept, Ok(KeptStore::Usable { signed_in }));
    assert_eq!(opened_with, 1, "the store opens with what it held");
    // Opening already told the store of the new history, which mustn't pass for having synced it.
    assert_eq!(last, Some(signed_in));
    // A Resync is a first sync again, from the Labels.
    assert_eq!(h.server.requests_to("/labels").len(), labels_before + 1);
    let store = engine.store().unwrap();
    assert_eq!(
        store.synced_history(view.mailbox_id).unwrap(),
        Some(h.server.history())
    );
    assert_eq!(store.row_count(view).unwrap(), 1);
}

#[tokio::test(start_paused = true)]
async fn someone_elses_kept_store_is_named_and_left_alone() {
    let (h, view) = told_to_sign_in_again().await;
    let address = {
        let store = Store::open(h.data_dir().join("store.sqlite")).unwrap();
        store.mailboxes().unwrap()[0].primary_address.clone()
    };
    h.server.set_user(Uuid::now_v7());
    h.server.remove_mailbox(view.mailbox_id);
    h.server.add_mailbox();
    let tokens = h.server.sign_in();
    let auth = auth(&h.server);

    let kept = auth.kept_store(&h.data_dir(), &tokens).await;
    auth.sign_out(&tokens).await.unwrap();

    let addresses = vec![address.unwrap()];
    let signed_in = signed_in(&h.server);
    assert_eq!(
        kept,
        Ok(KeptStore::SomeoneElses {
            signed_in,
            addresses
        })
    );
    assert_eq!(kept_subjects(&h.data_dir(), view), ["Lunch?"]);
}

/// Its Mailbox has gone, and with it all but what was typed. That may be nowhere else: it was never
/// saved, or the server has been restored since it had it.
#[tokio::test(start_paused = true)]
async fn a_store_with_only_drafts_left_is_still_someones() {
    for (is_saved, is_restored) in [(false, false), (true, false), (true, true)] {
        let (h, view) = told_to_sign_in_again().await;
        let path = h.data_dir().join("store.sqlite");
        let mailbox = view.mailbox_id;
        {
            let store = Store::open(&path).unwrap();
            let id = Uuid::now_v7();
            let content = DraftContent {
                text: "only here".into(),
                ..DraftContent::default()
            };
            let put = move |w: &posthouse_engine::store::Writes<'_>| {
                w.write_draft(mailbox, id, &content, 0)?;
                w.remove_mailbox(mailbox)
            };
            store.write(put).unwrap();
        }
        if is_saved {
            let conn = rusqlite::Connection::open(&path).unwrap();
            let had = "UPDATE drafts SET raw = 'aa', history = ?1";
            conn.execute(had, [h.server.history()]).unwrap();
        }
        if is_restored {
            h.server.restore();
        }
        let own = h.server.user();
        h.server.set_user(Uuid::now_v7());
        let auth = auth(&h.server);

        let kept = auth.kept_store(&h.data_dir(), &h.server.sign_in()).await;
        let theirs = signed_in(&h.server);
        if is_saved && !is_restored {
            assert_eq!(kept, Ok(KeptStore::Usable { signed_in: theirs }));
            continue;
        }
        let someone_elses = KeptStore::SomeoneElses {
            signed_in: theirs,
            addresses: vec![],
        };
        assert_eq!(kept, Ok(someone_elses));
        let opened = try_open_as(&h.server, h.data_dir(), Some(theirs)).0;
        assert_eq!(opened.err(), Some(EngineError::StoreNotConfirmed));

        h.server.set_user(own);
        let kept = auth.kept_store(&h.data_dir(), &h.server.sign_in()).await;
        let signed_in = signed_in(&h.server);
        assert_eq!(kept, Ok(KeptStore::Usable { signed_in }));
        let (opened, _) = try_open_as(&h.server, h.data_dir(), Some(signed_in));
        let stranded = opened.unwrap().store().unwrap().stranded_drafts().unwrap();
        assert_eq!(stranded[0].1.content.text, "only here");
    }
}

/// A store from before stores said whose they are is the User's only if they
/// can open every Mailbox in it. Sharing one doesn't show them the others.
#[tokio::test(start_paused = true)]
async fn an_older_store_is_matched_by_all_its_mailboxes() {
    let (h, view) = told_to_sign_in_again().await;
    let path = h.data_dir().join("store.sqlite");
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute("DELETE FROM last_me", []).unwrap();
    conn.execute(
        "INSERT INTO mailboxes (id, workspace_id, version) VALUES (?1, ?1, 1)",
        [Uuid::now_v7()],
    )
    .unwrap();
    let auth = auth(&h.server);
    let tokens = h.server.sign_in();
    let signed_in = signed_in(&h.server);

    let some = auth.kept_store(&h.data_dir(), &tokens).await;
    let refused = try_open_as(&h.server, h.data_dir(), Some(signed_in)).0;
    conn.execute("DELETE FROM mailboxes WHERE id <> ?1", [view.mailbox_id])
        .unwrap();
    let all = auth.kept_store(&h.data_dir(), &tokens).await;
    let opened = try_open_as(&h.server, h.data_dir(), Some(signed_in)).0;

    assert_eq!(some, Ok(KeptStore::Unreadable { signed_in }));
    assert_eq!(refused.err(), Some(EngineError::StoreNotConfirmed));
    assert_eq!(all, Ok(KeptStore::Usable { signed_in }));
    assert!(opened.is_ok(), "the check records whose the store is");
}

#[tokio::test(start_paused = true)]
async fn a_sign_in_with_no_store_kept_goes_ahead() {
    let server = FakeServer::new();
    let dir = tempfile::tempdir().unwrap();
    let data_dir = dir.path().join("engine");

    let kept = auth(&server).kept_store(&data_dir, &server.sign_in()).await;

    let signed_in = signed_in(&server);
    assert_eq!(kept, Ok(KeptStore::Usable { signed_in }));
    let (opened, _) = try_open_as(&server, data_dir, Some(signed_in));
    assert!(opened.is_ok());
}

/// The app quits before its first sync, and then the server is restored: the History the sign-in
/// was in, which the next launch's refresh names, is all that says the token was lost, not revoked.
#[tokio::test(start_paused = true)]
async fn a_restore_before_a_new_or_empty_stores_first_sync_keeps_it() {
    for store_before in [false, true] {
        let server = FakeServer::new();
        server.add_mailbox();
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().join("engine");
        if store_before {
            drop(open(&server, data_dir.clone()));
        }

        let kept = auth(&server).kept_store(&data_dir, &server.sign_in()).await;
        let signed_in = signed_in(&server);
        drop(
            try_open_as(&server, data_dir.clone(), Some(signed_in))
                .0
                .unwrap(),
        );
        let (engine, recorder) = open(&server, data_dir.clone());
        server.restore_without_tokens();
        engine.start();
        recorder
            .wait_for(|heard| heard.iter().any(|h| matches!(h, Heard::SignedOut(_))))
            .await;

        assert_eq!(kept, Ok(KeptStore::Usable { signed_in }));
        assert_eq!(recorder.signed_out(), [SignedOutReason::SignInAgain]);
        assert!(data_dir.join("store.sqlite").exists());
    }
}

/// The person agrees to delete the mail someone else left, so the sign-in opens a store made after
/// the check: it needs the User and the History as much as one the check saw.
#[tokio::test(start_paused = true)]
async fn a_restore_before_a_replaced_stores_first_sync_keeps_it() {
    let (h, _) = told_to_sign_in_again().await;
    h.server.set_user(Uuid::now_v7());
    let tokens = h.server.sign_in();
    auth(&h.server)
        .kept_store(&h.data_dir(), &tokens)
        .await
        .unwrap();
    std::fs::remove_dir_all(h.data_dir()).unwrap();

    let signed_in = signed_in(&h.server);
    drop(
        try_open_as(&h.server, h.data_dir(), Some(signed_in))
            .0
            .unwrap(),
    );
    let (engine, recorder) = open(&h.server, h.data_dir());
    h.server.restore_without_tokens();
    engine.start();
    recorder
        .wait_for(|heard| heard.iter().any(|h| matches!(h, Heard::SignedOut(_))))
        .await;

    assert_eq!(recorder.signed_out(), [SignedOutReason::SignInAgain]);
    assert!(h.data_dir().join("store.sqlite").exists());
}

/// The other way round: a Device revoked in the History it signed in to deletes its store, though
/// it never synced there.
#[tokio::test(start_paused = true)]
async fn a_device_revoked_before_it_syncs_a_kept_store_deletes_it() {
    let (h, _) = told_to_sign_in_again().await;
    let signed_in = signed_in(&h.server);

    let tokens = h.server.sign_in();
    let kept = auth(&h.server).kept_store(&h.data_dir(), &tokens).await;
    let (engine, recorder) = try_open_as(&h.server, h.data_dir(), Some(signed_in));
    let engine = engine.unwrap();
    h.server.revoke();
    engine.start();
    recorder
        .wait_for(|heard| heard.iter().any(|h| matches!(h, Heard::SignedOut(_))))
        .await;

    assert_eq!(kept, Ok(KeptStore::Usable { signed_in }));
    assert_eq!(
        recorder.signed_out(),
        [SignedOutReason::DeviceRevoked { lost: Some(0) }]
    );
    assert!(!h.data_dir().exists());
}

/// A sign-in that went no further left a store with its User's name and nothing in it.
#[tokio::test(start_paused = true)]
async fn an_empty_store_is_anyones() {
    let server = FakeServer::new();
    let dir = tempfile::tempdir().unwrap();
    let first = Some(signed_in(&server));
    drop(try_open_as(&server, dir.path().into(), first).0.unwrap());

    server.set_user(Uuid::now_v7());
    let kept = auth(&server)
        .kept_store(dir.path(), &server.sign_in())
        .await;

    let signed_in = signed_in(&server);
    assert_eq!(kept, Ok(KeptStore::Usable { signed_in }));
    let (opened, _) = try_open_as(&server, dir.path().into(), Some(signed_in));
    assert!(opened.is_ok());
}

/// If the app opens the store with another User's tokens all the same, their
/// mail never mixes.
#[tokio::test(start_paused = true)]
async fn an_engine_with_another_users_tokens_writes_nothing_and_keeps_the_store() {
    let (h, view) = told_to_sign_in_again().await;
    let store = Store::open(h.data_dir().join("store.sqlite")).unwrap();
    let before = store.last_me().unwrap();
    drop(store);
    h.server.set_user(Uuid::now_v7());
    h.server.remove_mailbox(view.mailbox_id);
    h.server.add_mailbox();

    let (engine, recorder) = open(&h.server, h.data_dir());
    engine.start();
    recorder
        .wait_for(|heard| heard.contains(&Heard::SignedOut(SignedOutReason::SignInAgain)))
        .await;

    assert_eq!(kept_subjects(&h.data_dir(), view), ["Lunch?"]);
    let store = Store::open(h.data_dir().join("store.sqlite")).unwrap();
    assert_eq!(store.last_me().unwrap(), before);
}

/// The restore is behind it: the Device has heard of the new history, so an
/// unknown token means what it did before.
#[tokio::test(start_paused = true)]
async fn a_device_revoked_in_the_current_history_still_deletes_its_store() {
    let server = FakeServer::new();
    server.add_mailbox();
    let h = harness(server);
    h.engine.start();
    h.recorder.idle(1).await;
    h.server.restore();
    h.engine.refresh_mailboxes();
    h.recorder.idle(2).await;
    let last = h.engine.store().unwrap().last_me().unwrap();

    h.server.revoke();
    h.engine.sync_now();
    h.recorder
        .wait_for(|heard| heard.iter().any(|h| matches!(h, Heard::SignedOut(_))))
        .await;

    let (user_id, history) = (h.server.user(), h.server.history());
    assert_eq!(last, Some(LastMe { user_id, history }));
    assert_eq!(
        h.recorder.signed_out(),
        [SignedOutReason::DeviceRevoked { lost: Some(0) }]
    );
    assert!(!h.data_dir().exists());
}

/// The history a refresh names comes from the store, before this engine has
/// had a `/v1/me` of its own.
#[tokio::test(start_paused = true)]
async fn a_device_first_heard_from_after_the_restore_keeps_its_store() {
    let server = FakeServer::new();
    let mailbox = server.add_mailbox();
    let view = inbox(&server, mailbox);
    server.deliver(mailbox, "Lunch?", "ann@example.org", &[view.label_id]);
    let h = harness(server);
    h.engine.start();
    h.recorder.idle(1).await;
    h.engine.stop().await;
    let (engine, recorder) = open(&h.server, h.data_dir());

    h.server.restore_without_tokens();
    engine.start();
    recorder
        .wait_for(|heard| heard.contains(&Heard::SignedOut(SignedOutReason::SignInAgain)))
        .await;

    assert_eq!(kept_subjects(&h.data_dir(), view), ["Lunch?"]);
}

/// The person asked for the store to go, and the server's answer doesn't
/// change that.
#[tokio::test(start_paused = true)]
async fn signing_out_of_a_restored_server_deletes_the_store_as_asked() {
    let server = FakeServer::new();
    server.add_mailbox();
    let h = harness(server);
    h.engine.start();
    h.recorder.idle(1).await;
    h.server.restore_without_tokens();

    assert_eq!(h.engine.sign_out().await, Ok(()));

    assert_eq!(h.recorder.signed_out(), [SignedOutReason::SignedOut]);
    assert!(!h.data_dir().exists());
}

/// A Device whose tokens are for someone other than its store's User, which ends the sign-in, while
/// a download's refresh is still on its way. The refresh gets `answer` only once the next sign-in's
/// engine runs on the same directory, as it may: the app can still hold the old engine, such as in
/// a view.
async fn refresh_answered_once_the_next_engine_runs(answer: Response) {
    let server = FakeServer::new();
    let mailbox = server.add_mailbox();
    let view = inbox(&server, mailbox);
    let raw = b"Subject: Lunch?\r\n\r\nHello\r\n";
    let message = server.deliver_raw(mailbox, raw, SystemTime::now(), &[view.label_id]);
    // So prefetch leaves it to `body()`.
    let not_found = problem(404, "not-found", None);
    server.fail_next(|request| request.path.contains("/raw/"), Ok(not_found));
    let h = harness(server);
    h.engine.start();
    h.recorder.idle(1).await;
    settle().await;
    let unauthorized = problem(401, "unauthorized", None);
    h.server
        .fail_next(|request| request.path.contains("/raw/"), Ok(unauthorized));
    h.server.fail_next(to("/auth/refresh"), Ok(answer));
    let (arrived, release) = h.server.gate(to("/auth/refresh"));
    let mut body = std::pin::pin!(h.engine.body(mailbox, message.id, false));
    tokio::select! {
        body = &mut body => panic!("{body:?}"),
        arrived = arrived => arrived.unwrap(),
    }

    let user_id = h.server.user();
    h.server.set_user(Uuid::now_v7());
    h.engine.refresh_mailboxes();
    h.recorder
        .wait_for(|heard| heard.contains(&Heard::SignedOut(SignedOutReason::SignInAgain)))
        .await;
    h.server.set_user(user_id);
    let (engine, recorder) = open(&h.server, h.data_dir());
    engine.start();
    recorder.idle(1).await;
    release.send(()).unwrap();
    let late = body.await;
    tokio::time::sleep(Duration::from_secs(60)).await;

    assert_eq!(late, Err(EngineError::SignedOut));
    assert_eq!(h.recorder.signed_out(), [SignedOutReason::SignInAgain]);
    // Nothing had to be saved before the sign-in ended, and nothing may be after.
    assert_eq!(*h.recorder.offered.lock().unwrap(), [""; 0]);
    assert!(recorder.signed_out().is_empty());
    assert_eq!(engine.store().unwrap().row_count(view).unwrap(), 1);
    assert!(h.data_dir().join("store.sqlite").exists());
}

#[tokio::test(start_paused = true)]
async fn a_pair_refreshed_after_the_sign_in_ended_never_replaces_the_next_ones() {
    let pair = FakeServer::new().sign_in();
    refresh_answered_once_the_next_engine_runs(json(&pair)).await;
}

#[tokio::test(start_paused = true)]
async fn a_revoke_heard_after_the_sign_in_ended_never_deletes_the_next_ones_store() {
    let revoked = problem(401, "device-revoked", None);
    refresh_answered_once_the_next_engine_runs(revoked).await;
}

/// The download asks to sign out before the loop has, and gets its turn after: the store the loop
/// kept stays.
#[tokio::test(start_paused = true)]
async fn a_revoke_heard_as_the_loop_ends_the_sign_in_keeps_the_store_the_loop_kept() {
    let server = FakeServer::new();
    server.accept_live();
    let mailbox = server.add_mailbox();
    let view = inbox(&server, mailbox);
    let raw = b"Subject: Lunch?\r\n\r\nHello\r\n";
    let message = server.deliver_raw(mailbox, raw, SystemTime::now(), &[view.label_id]);
    let not_found = problem(404, "not-found", None);
    server.fail_next(|request| request.path.contains("/raw/"), Ok(not_found));
    let h = harness(server);
    h.engine.start();
    h.recorder.idle(1).await;
    settle().await;

    // The loop has heard, and waits for the live connection to close.
    h.server.delay_live_close(Duration::from_secs(1));
    h.server.set_user(Uuid::now_v7());
    h.engine.refresh_mailboxes();
    settle().await;
    assert_eq!(h.server.live_closes(), 1);
    assert!(h.recorder.signed_out().is_empty());
    let revoked = problem(401, "device-revoked", None);
    h.server
        .fail_next(|request| request.path.contains("/raw/"), Ok(revoked));
    let body = h.engine.body(mailbox, message.id, false).await;

    assert_eq!(body, Err(EngineError::SignedOut));
    assert_eq!(h.recorder.signed_out(), [SignedOutReason::SignInAgain]);
    assert_eq!(kept_subjects(&h.data_dir(), view), ["Raw"]);
}

/// A Device told to sign in again as the person signs out: the loop has ended, and waits for the
/// live connection to close.
async fn told_to_sign_in_again_while_signing_out() -> Harness {
    let server = FakeServer::new();
    server.accept_live();
    server.add_mailbox();
    let h = harness(server);
    h.engine.start();
    h.recorder.idle(1).await;
    h.server.delay_live_close(Duration::from_secs(1));
    h.server.restore_without_tokens();
    h.engine.sync_now();
    settle().await;
    assert_eq!(h.server.live_closes(), 1);
    assert!(h.recorder.signed_out().is_empty());
    h
}

/// The sign-out failed, so nothing the person asked for happened, but the sign-in is over all the
/// same.
#[tokio::test(start_paused = true)]
async fn a_sign_out_that_gets_no_answer_still_ends_a_sign_in_the_server_ended() {
    let h = told_to_sign_in_again_while_signing_out().await;
    h.server.fail_next(to("/auth/sign-out"), no_route());

    let answer = h.engine.sign_out().await;

    assert_eq!(answer, Err(EngineError::SignedOut));
    assert_eq!(h.recorder.signed_out(), [SignedOutReason::SignInAgain]);
    assert_eq!(h.engine.store().err(), Some(EngineError::SignedOut));
    assert!(h.data_dir().join("store.sqlite").exists());
}

#[tokio::test(start_paused = true)]
async fn a_sign_out_given_up_still_ends_a_sign_in_the_server_ended() {
    let h = told_to_sign_in_again_while_signing_out().await;
    // Given up once the loop has said why it ended, before the request.
    {
        let mut signing_out = std::pin::pin!(h.engine.sign_out());
        assert!(futures::poll!(&mut signing_out).is_pending());
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
    settle().await;

    assert!(h.server.requests_to("/auth/sign-out").is_empty());
    assert_eq!(h.recorder.signed_out(), [SignedOutReason::SignInAgain]);
    assert!(h.data_dir().join("store.sqlite").exists());
}

/// Answered, it does what the person asked, whatever the server said first.
#[tokio::test(start_paused = true)]
async fn a_sign_out_answered_deletes_the_store_the_server_would_have_kept() {
    let h = told_to_sign_in_again_while_signing_out().await;

    assert_eq!(h.engine.sign_out().await, Ok(()));

    assert_eq!(h.recorder.signed_out(), [SignedOutReason::SignedOut]);
    assert!(!h.data_dir().exists());
}

/// A read that fails for a moment says nothing of whose the store is.
#[cfg(unix)]
#[tokio::test(start_paused = true)]
async fn a_store_that_fails_to_read_for_a_moment_is_never_opened_for_someone_else() {
    let (h, view) = told_to_sign_in_again().await;
    let path = h.data_dir().join("store.sqlite");
    let before = std::fs::read(&path).unwrap();
    h.server.set_user(Uuid::now_v7());
    h.server.remove_mailbox(view.mailbox_id);
    h.server.add_mailbox();
    let tokens = h.server.sign_in();
    let auth = auth(&h.server);

    set_mode(&path, 0o000);
    let failed = auth.kept_store(&h.data_dir(), &tokens).await;
    set_mode(&path, 0o644);
    let retried = auth.kept_store(&h.data_dir(), &tokens).await;

    assert!(
        !matches!(failed, Ok(KeptStore::Usable { .. })),
        "{failed:?}"
    );
    assert!(
        matches!(retried, Ok(KeptStore::SomeoneElses { .. })),
        "{retried:?}"
    );
    assert_eq!(std::fs::read(&path).unwrap(), before);
}

#[cfg(unix)]
#[tokio::test(start_paused = true)]
async fn the_same_user_gets_in_once_the_store_reads_again() {
    let (h, view) = told_to_sign_in_again().await;
    let path = h.data_dir().join("store.sqlite");
    let tokens = h.server.sign_in();
    let auth = auth(&h.server);
    let signed_in = signed_in(&h.server);

    set_mode(&path, 0o000);
    let failed = auth.kept_store(&h.data_dir(), &tokens).await;
    set_mode(&path, 0o644);
    let retried = auth.kept_store(&h.data_dir(), &tokens).await;
    let (engine, _) = try_open_as(&h.server, h.data_dir(), Some(signed_in));

    assert_eq!(failed, Ok(KeptStore::Unreadable { signed_in }));
    assert_eq!(retried, Ok(KeptStore::Usable { signed_in }));
    let store = engine.unwrap().store().unwrap();
    assert_eq!(store.row_count(view).unwrap(), 1);
}

/// Another connection holds the store for a moment, as an old engine still
/// closing may: the check waits rather than giving up.
#[tokio::test]
async fn a_store_locked_for_a_moment_is_waited_for() {
    let (h, _) = told_to_sign_in_again().await;
    let conn = rusqlite::Connection::open(h.data_dir().join("store.sqlite")).unwrap();
    conn.pragma_update_and_check(None, "locking_mode", "EXCLUSIVE", |_| Ok(()))
        .unwrap();
    conn.execute_batch("BEGIN EXCLUSIVE").unwrap();
    let unlock = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        drop(conn);
    });

    let kept = auth(&h.server)
        .kept_store(&h.data_dir(), &h.server.sign_in())
        .await;

    unlock.join().unwrap();
    let signed_in = signed_in(&h.server);
    assert_eq!(kept, Ok(KeptStore::Usable { signed_in }));
}

#[tokio::test(start_paused = true)]
async fn a_damaged_store_is_unreadable_and_left_alone() {
    let (h, _) = told_to_sign_in_again().await;
    let path = h.data_dir().join("store.sqlite");
    let damaged = b"not a database, however long this text goes on".repeat(100);
    std::fs::write(&path, &damaged).unwrap();
    let signed_in = signed_in(&h.server);

    let kept = auth(&h.server)
        .kept_store(&h.data_dir(), &h.server.sign_in())
        .await;
    let (opened, _) = try_open_as(&h.server, h.data_dir(), Some(signed_in));

    assert_eq!(kept, Ok(KeptStore::Unreadable { signed_in }));
    assert_eq!(opened.err(), Some(EngineError::StoreNotConfirmed));
    assert_eq!(std::fs::read(&path).unwrap(), damaged);
}

/// The check said the store could be used, and then another User's was there.
#[tokio::test(start_paused = true)]
async fn a_store_that_changed_hands_since_the_check_doesnt_open() {
    let (h, view) = told_to_sign_in_again().await;
    let someone_else = LastMe {
        user_id: Uuid::now_v7(),
        ..signed_in(&h.server)
    };

    let (opened, _) = try_open_as(&h.server, h.data_dir(), Some(someone_else));

    assert_eq!(opened.err(), Some(EngineError::StoreNotConfirmed));
    assert_eq!(kept_subjects(&h.data_dir(), view), ["Lunch?"]);
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}
