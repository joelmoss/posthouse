//! A Mailbox's snapshot after a first sync or Resync, sharing a refresh,
//! clock skew and long waits, through the engine's public API against a fake
//! server (docs/engine.md, "Sync").

mod support;

use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use posthouse_engine::engine::{
    ATTACHMENTS_KEPT, Engine, EngineConfig, Observer, Seams, SyncStatus, TokenSaveError,
    TokenStore, UPLOAD_PIECE,
};
use posthouse_engine::log::{LogLevel, Logger};
use posthouse_engine::store::{Store, View};
use posthouse_engine::sync::AppVersion;
use posthouse_protocol::{Flag, LabelRole, Platform, TokenPair};
use support::{FakeServer, nth_to, problem, to};
use tempfile::TempDir;
use tokio::sync::Notify;
use uuid::Uuid;

/// The statuses the engine reports.
#[derive(Default)]
struct Recorder {
    statuses: Mutex<Vec<SyncStatus>>,
    changed: Notify,
}

impl Recorder {
    fn statuses(&self) -> Vec<SyncStatus> {
        self.statuses.lock().unwrap().clone()
    }

    /// Waits until `done` holds for the statuses so far, for at most an
    /// hour on the paused clock, so a loop that died fails the test.
    async fn wait_for(&self, done: impl Fn(&[SyncStatus]) -> bool) {
        let wait = async {
            loop {
                let changed = self.changed.notified();
                if done(&self.statuses()) {
                    return;
                }
                changed.await;
            }
        };
        tokio::time::timeout(Duration::from_secs(3600), wait)
            .await
            .unwrap_or_else(|_| panic!("timed out; heard {:?}", self.statuses()));
    }

    /// Waits for the `n`th time the engine goes idle.
    async fn idle(&self, n: usize) {
        self.wait_for(|s| s.iter().filter(|s| **s == SyncStatus::Idle).count() >= n)
            .await;
    }

    async fn offline(&self) {
        self.wait_for(|s| s.iter().any(|s| matches!(s, SyncStatus::Offline { .. })))
            .await;
    }

    fn failing(&self) -> Vec<String> {
        self.statuses()
            .into_iter()
            .filter_map(|s| match s {
                SyncStatus::Failing { reason } => Some(reason),
                _ => None,
            })
            .collect()
    }
}

impl Observer for Recorder {
    fn views_changed(&self, _views: Vec<View>) {}
    fn status(&self, status: SyncStatus) {
        self.statuses.lock().unwrap().push(status);
        self.changed.notify_waiters();
    }
    fn actions_dropped(&self) {}
    fn signed_out(&self, _reason: posthouse_engine::engine::SignedOutReason) {}
}

impl TokenStore for Recorder {
    fn save(&self, _tokens: TokenPair) -> Result<(), TokenSaveError> {
        Ok(())
    }
}

impl Logger for Recorder {
    fn log(&self, _level: LogLevel, _message: String) {}
}

struct Harness {
    server: FakeServer,
    engine: Engine,
    recorder: Arc<Recorder>,
    _dir: TempDir,
}

impl Harness {
    fn new(server: FakeServer) -> Harness {
        let pair = server.sign_in();
        Harness::with_pair(server, pair)
    }

    fn with_pair(server: FakeServer, pair: TokenPair) -> Harness {
        let dir = tempfile::tempdir().unwrap();
        let recorder = Arc::new(Recorder::default());
        let config = EngineConfig {
            data_dir: dir.path().join("engine"),
            server_url: "https://posthouse.test".into(),
            app: AppVersion {
                platform: Platform::Mac,
                version: "1.4.0".into(),
                build: "212".into(),
            },
            signed_in: None,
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
            pair,
            recorder.clone(),
            recorder.clone(),
            recorder.clone(),
            seams,
        )
        .unwrap();
        Harness {
            server,
            engine,
            recorder,
            _dir: dir,
        }
    }

    fn store(&self) -> Arc<Store> {
        self.engine.store().unwrap()
    }

    /// The Mailbox's Messages, by the store, as (subject, read), sorted.
    fn messages(&self, mailbox: Uuid) -> Vec<(String, bool)> {
        let store = self.store();
        let mut found = Vec::new();
        for label in store.labels(mailbox).unwrap() {
            let view = View {
                mailbox_id: mailbox,
                label_id: label.id,
            };
            for row in store.rows(view, 0, 1000).unwrap() {
                for message in store.thread(mailbox, row.thread_id).unwrap() {
                    let entry = (message.subject, message.flags.contains(&Flag::Read));
                    if !found.contains(&entry) {
                        found.push(entry);
                    }
                }
            }
        }
        found.sort();
        found
    }

    fn label_names(&self, mailbox: Uuid) -> Vec<String> {
        let mut names: Vec<String> = self
            .store()
            .labels(mailbox)
            .unwrap()
            .into_iter()
            .map(|l| l.name)
            .collect();
        names.sort();
        names
    }
}

#[tokio::test(start_paused = true)]
async fn a_resync_after_a_server_restore_keeps_the_servers_older_copies() {
    let server = FakeServer::new();
    let mailbox = server.add_mailbox();
    let inbox = server.label(mailbox, LabelRole::Inbox);
    let work = server.add_label(mailbox, "Work");
    let message = server.deliver(mailbox, "Before the restore", "ann@example.org", &[inbox]);
    let h = Harness::new(server);
    h.engine.start();
    h.recorder.idle(1).await;
    for _ in 0..5 {
        h.server.mark_read(mailbox, message.id);
    }
    h.engine.sync_now();
    h.recorder.idle(2).await;
    assert_eq!(h.messages(mailbox), [("Before the restore".into(), true)]);
    assert_eq!(h.store().synced_version(mailbox).unwrap(), Some(8));

    // The server goes back to version 3, where the Message was unread and
    // had another subject, and the Label another name.
    h.server.edit(mailbox, |m| {
        m.summary.version = 3;
        let restored = m.messages.iter_mut().find(|m| m.id == message.id).unwrap();
        restored.version = 3;
        restored.subject = "After the restore".into();
        restored.flags = vec![];
        m.labels.iter_mut().find(|l| l.id == work).unwrap().name = "Old work".into();
    });
    h.engine.sync_now();
    h.recorder.idle(3).await;

    assert_eq!(h.messages(mailbox), [("After the restore".into(), false)]);
    assert_eq!(
        h.label_names(mailbox),
        ["Archive", "Inbox", "Junk", "Old work", "Sent", "Trash"]
    );
    assert_eq!(h.store().synced_version(mailbox).unwrap(), Some(3));
}

/// A Mailbox synced to version 3, which the server then loses a Message
/// from in a restore, before new mail takes it to `versions_later` past it.
async fn restored_and_moved_on(versions_later: usize) -> (Harness, Uuid) {
    let server = FakeServer::new();
    let mailbox = server.add_mailbox();
    let inbox = server.label(mailbox, LabelRole::Inbox);
    server.deliver(mailbox, "Kept", "ann@example.org", &[inbox]);
    let lost = server.deliver(mailbox, "Lost", "bo@example.org", &[inbox]);
    let h = Harness::new(server);
    h.engine.start();
    h.recorder.idle(1).await;
    assert_eq!(h.store().synced_version(mailbox).unwrap(), Some(3));

    h.server.restore();
    h.server.edit(mailbox, |m| {
        m.summary.version = 2;
        m.messages.retain(|m| m.id != lost.id);
    });
    // Takes version 3, as the lost Message had.
    h.server.deliver(mailbox, "New", "cy@example.org", &[inbox]);
    for _ in 0..versions_later {
        h.server
            .deliver(mailbox, "Newer", "di@example.org", &[inbox]);
    }
    (h, mailbox)
}

#[tokio::test(start_paused = true)]
async fn a_restored_mailbox_resyncs_though_its_version_is_the_synced_one() {
    let (h, mailbox) = restored_and_moved_on(0).await;
    h.engine.sync_now();
    h.recorder.idle(2).await;

    let subjects: Vec<String> = h.messages(mailbox).into_iter().map(|(s, _)| s).collect();
    assert_eq!(subjects, ["Kept", "New"]);
    assert_eq!(
        h.store().synced_history(mailbox).unwrap(),
        Some(h.server.history())
    );
}

#[tokio::test(start_paused = true)]
async fn a_restored_mailbox_resyncs_though_its_version_has_passed_the_synced_one() {
    let (h, mailbox) = restored_and_moved_on(1).await;
    h.engine.sync_now();
    h.recorder.idle(2).await;

    let subjects: Vec<String> = h.messages(mailbox).into_iter().map(|(s, _)| s).collect();
    assert_eq!(subjects, ["Kept", "New", "Newer"]);

    // In step with the new history, it pulls changes as before.
    h.engine.sync_now();
    h.recorder.idle(3).await;
    assert_eq!(h.server.requests_to("/labels").len(), 2);
}

#[tokio::test(start_paused = true)]
async fn a_mailbox_synced_before_histories_resyncs_once() {
    let server = FakeServer::new();
    let mailbox = server.add_mailbox();
    let h = Harness::new(server);
    h.engine.start();
    h.recorder.idle(1).await;
    // As the store's migration leaves a Mailbox an earlier engine synced.
    let store = h._dir.path().join("engine/store.sqlite");
    let conn = rusqlite::Connection::open(store).unwrap();
    conn.execute("UPDATE mailboxes SET synced_history = NULL", [])
        .unwrap();

    h.engine.sync_now();
    h.recorder.idle(2).await;
    h.engine.sync_now();
    h.recorder.idle(3).await;

    assert_eq!(h.server.requests_to("/labels").len(), 2);
    assert_eq!(
        h.store().synced_history(mailbox).unwrap(),
        Some(h.server.history())
    );
}

#[tokio::test(start_paused = true)]
async fn an_interrupted_first_sync_drops_a_message_deleted_before_it_restarts() {
    let server = FakeServer::new();
    let mailbox = server.add_mailbox();
    let inbox = server.label(mailbox, LabelRole::Inbox);
    let mut newest = None;
    for n in 1..=5 {
        let subject = format!("Message {n}");
        newest = Some(server.deliver(mailbox, &subject, "ann@example.org", &[inbox]));
    }
    server.page_size(2);
    // The third page.
    server.fail_next(
        nth_to(3, "/messages"),
        Ok(problem(503, "unavailable", Some(30))),
    );
    let h = Harness::new(server);

    h.engine.start();
    h.recorder.offline().await;
    // The first page held Message 5; the server deletes it before the
    // restart.
    h.server.delete(mailbox, newest.unwrap().id);
    h.recorder.idle(1).await;

    let subjects: Vec<String> = h.messages(mailbox).into_iter().map(|(s, _)| s).collect();
    assert_eq!(
        subjects,
        ["Message 1", "Message 2", "Message 3", "Message 4"]
    );
}

#[tokio::test(start_paused = true)]
async fn changes_expired_as_a_resync_ends_runs_the_resync_again() {
    let server = FakeServer::new();
    let mailbox = server.add_mailbox();
    let h = Harness::new(server);
    h.engine.start();
    h.recorder.idle(1).await;

    // The changes call, then the one ending the Resync, both expire.
    for _ in 0..2 {
        h.server
            .fail_next(to("/changes"), Ok(problem(410, "changes-expired", None)));
    }
    h.engine.sync_now();
    h.recorder.idle(2).await;

    assert_eq!(h.recorder.failing(), Vec::<String>::new());
    assert_eq!(h.server.requests_to("/labels").len(), 3);
    assert_eq!(
        h.store().synced_version(mailbox).unwrap(),
        Some(h.server.version(mailbox))
    );
}

#[tokio::test(start_paused = true)]
async fn changes_expired_after_two_resyncs_reports_failing() {
    let server = FakeServer::new();
    server.add_mailbox();
    let h = Harness::new(server);
    h.engine.start();
    h.recorder.idle(1).await;

    for _ in 0..3 {
        h.server
            .fail_next(to("/changes"), Ok(problem(410, "changes-expired", None)));
    }
    h.engine.sync_now();
    h.recorder.idle(2).await;

    assert_eq!(h.recorder.failing(), ["changes-expired"]);
    // The first sync, then the Resync and the one more; the next pass
    // pulls changes since the version the last one saved.
    assert_eq!(h.server.requests_to("/labels").len(), 1 + 2);
}

#[tokio::test(start_paused = true)]
async fn a_failed_refresh_is_shared_with_everyone_who_waited_on_it() {
    let server = FakeServer::new();
    for _ in 0..3 {
        server.add_mailbox();
    }
    let h = Harness::new(server);
    h.engine.start();
    h.recorder.idle(1).await;

    h.server.expire_access_tokens();
    h.server.hold_together(3);
    h.server.fail_next(
        to("/auth/refresh"),
        Ok(problem(429, "rate-limited", Some(30))),
    );
    h.engine.sync_now();
    h.recorder.idle(2).await;

    let refreshes = h.server.requests_to("/auth/refresh");
    assert_eq!(refreshes.len(), 2, "{refreshes:?}");
    assert_eq!(refreshes[1].at - refreshes[0].at, Duration::from_secs(30));
}

/// A pair whose access token expiry is `ago` before now by this clock.
fn expired(server: &FakeServer, ago: Duration) -> TokenPair {
    let mut pair = server.sign_in();
    pair.access_expires_at = humantime::format_rfc3339_seconds(SystemTime::now() - ago).to_string();
    pair
}

#[tokio::test(start_paused = true)]
async fn an_expiry_that_looks_past_counts_a_whole_lifetime_from_arrival() {
    let server = FakeServer::new();
    server.add_mailbox();
    let pair = expired(&server, Duration::from_secs(3600));
    let h = Harness::with_pair(server, pair);
    h.engine.start();
    h.recorder.idle(1).await;
    h.engine.sync_now();
    h.recorder.idle(2).await;
    assert!(h.server.requests_to("/auth/refresh").is_empty());

    tokio::time::advance(Duration::from_secs(56 * 60)).await;
    h.engine.sync_now();
    h.recorder.idle(3).await;
    assert_eq!(h.server.requests_to("/auth/refresh").len(), 1);
}

#[tokio::test(start_paused = true)]
async fn an_expiry_further_off_than_a_lifetime_counts_a_lifetime() {
    let server = FakeServer::new();
    server.add_mailbox();
    let mut pair = server.sign_in();
    pair.access_expires_at =
        humantime::format_rfc3339_seconds(SystemTime::now() + Duration::from_secs(3 * 3600))
            .to_string();
    let h = Harness::with_pair(server, pair);
    h.engine.start();
    h.recorder.idle(1).await;

    tokio::time::advance(Duration::from_secs(56 * 60)).await;
    h.engine.sync_now();
    h.recorder.idle(2).await;
    assert_eq!(h.server.requests_to("/auth/refresh").len(), 1);
}

#[tokio::test(start_paused = true)]
async fn an_expiry_within_the_refresh_margin_counts_a_lifetime_from_arrival() {
    let server = FakeServer::new();
    server.add_mailbox();
    // The Device's clock is 58 minutes ahead, so a fresh pair looks to
    // have 2 minutes left.
    let mut pair = server.sign_in();
    pair.access_expires_at =
        humantime::format_rfc3339_seconds(SystemTime::now() + Duration::from_secs(120)).to_string();
    let h = Harness::with_pair(server, pair);
    h.engine.start();
    h.recorder.idle(1).await;
    h.engine.sync_now();
    h.recorder.idle(2).await;

    assert!(h.server.requests_to("/auth/refresh").is_empty());
}
