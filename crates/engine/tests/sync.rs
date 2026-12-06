//! The sync client, through the engine's public API against a fake server
//! (docs/engine.md, "Sync").

mod support;

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use posthouse_engine::engine::{
    Engine, EngineConfig, EngineError, Observer, Seams, SignedOutReason, SyncStatus,
    TokenSaveError, TokenStore,
};
use posthouse_engine::log::{LogLevel, Logger};
use posthouse_engine::store::{Store, View};
use posthouse_engine::sync::AppVersion;
use posthouse_protocol::{LabelRole, Platform, TokenPair};
use support::{APP, Events, FakeServer, problem, to};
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
    events: Mutex<Option<Events>>,
    /// How many more saves fail, as they do while the Keychain is locked.
    saves_fail: AtomicUsize,
    /// Runs as each status is heard, inside the engine's call.
    on_status: Mutex<Option<OnStatus>>,
}

type OnStatus = Box<dyn Fn(&SyncStatus) + Send>;

impl Recorder {
    fn hear(&self, heard: Heard) {
        self.heard.lock().unwrap().push(heard);
        self.changed.notify_waiters();
    }

    fn heard(&self) -> Vec<Heard> {
        self.heard.lock().unwrap().clone()
    }

    /// Waits until `done` holds for what has been heard.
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
        self.wait_for(|heard| count(heard, &Heard::Status(SyncStatus::Idle)) >= n)
            .await;
    }
}

fn count(heard: &[Heard], wanted: &Heard) -> usize {
    heard.iter().filter(|h| *h == wanted).count()
}

impl Observer for Recorder {
    fn views_changed(&self, views: Vec<View>) {
        self.hear(Heard::Views(views));
    }
    fn status(&self, status: SyncStatus) {
        if let Some(on_status) = &*self.on_status.lock().unwrap() {
            on_status(&status);
        }
        self.hear(Heard::Status(status));
    }
    fn signed_out(&self, reason: SignedOutReason) {
        self.hear(Heard::SignedOut(reason));
    }
}

impl TokenStore for Recorder {
    fn save(&self, tokens: TokenPair) -> Result<(), TokenSaveError> {
        let fails = self
            .saves_fail
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
            .is_ok();
        if let Some(events) = &*self.events.lock().unwrap() {
            let outcome = if fails { "couldn't save" } else { "saved" };
            events
                .lock()
                .unwrap()
                .push(format!("{outcome} {}", tokens.access_token));
        }
        if fails {
            return Err(TokenSaveError("the Keychain is locked".into()));
        }
        Ok(())
    }
}

impl Logger for Recorder {
    fn log(&self, level: LogLevel, message: String) {
        self.logs
            .lock()
            .unwrap()
            .push(format!("{level:?} {message}"));
    }
}

struct Harness {
    server: FakeServer,
    engine: Arc<Engine>,
    recorder: Arc<Recorder>,
    dir: TempDir,
    /// How far the wall clock has run ahead of tokio's, as in a sleep.
    slept: Arc<Mutex<Duration>>,
    /// How far the wall clock has been set back, as by NTP.
    set_back: Arc<Mutex<Duration>>,
}

impl Harness {
    /// The Mac sleeps for `long`: the wall clock moves on, tokio's doesn't.
    fn sleep_through(&self, long: Duration) {
        *self.slept.lock().unwrap() += long;
    }

    /// The wall clock is corrected backwards by `by`.
    fn set_clock_back(&self, by: Duration) {
        *self.set_back.lock().unwrap() += by;
    }

    fn data_dir(&self) -> PathBuf {
        self.dir.path().join("engine")
    }

    fn store(&self) -> Arc<Store> {
        self.engine.store().unwrap()
    }

    /// The subjects of the Mailbox's Messages, by the store, in any order.
    fn subjects(&self, mailbox: Uuid) -> Vec<String> {
        let store = self.store();
        let mut subjects = Vec::new();
        for label in store.labels(mailbox).unwrap() {
            let view = View {
                mailbox_id: mailbox,
                label_id: label.id,
            };
            for row in store.rows(view, 0, 1000).unwrap() {
                for message in store.thread(mailbox, row.thread_id).unwrap() {
                    if !subjects.contains(&message.subject) {
                        subjects.push(message.subject);
                    }
                }
            }
        }
        subjects.sort();
        subjects
    }
}

fn app() -> AppVersion {
    AppVersion {
        platform: Platform::Mac,
        version: "1.4.0".into(),
        build: "212".into(),
    }
}

fn harness(server: FakeServer) -> Harness {
    harness_logging(server, LogLevel::Warn)
}

fn harness_logging(server: FakeServer, log_level: LogLevel) -> Harness {
    let dir = tempfile::tempdir().unwrap();
    let recorder = Arc::new(Recorder::default());
    *recorder.events.lock().unwrap() = Some(Arc::clone(&server.events));
    let config = EngineConfig {
        data_dir: dir.path().join("engine"),
        server_url: "https://posthouse.test".into(),
        app: app(),
    };
    // The wall clock follows tokio's paused clock, plus any sleep.
    let slept = Arc::new(Mutex::new(Duration::ZERO));
    let set_back = Arc::new(Mutex::new(Duration::ZERO));
    let (wall, tokio_start) = (SystemTime::now(), tokio::time::Instant::now());
    let clock = {
        let (slept, set_back) = (Arc::clone(&slept), Arc::clone(&set_back));
        move || wall + tokio_start.elapsed() + *slept.lock().unwrap() - *set_back.lock().unwrap()
    };
    let seams = Seams {
        transport: Arc::new(server.clone()),
        runtime: tokio::runtime::Handle::current(),
        jitter: Arc::new(|| 0.0),
        clock: Arc::new(clock),
        log_level,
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
    Harness {
        server,
        engine: Arc::new(engine),
        recorder,
        dir,
        slept,
        set_back,
    }
}

fn inbox_view(h: &Harness, mailbox: Uuid) -> View {
    View {
        mailbox_id: mailbox,
        label_id: h.server.label(mailbox, LabelRole::Inbox),
    }
}

#[tokio::test(start_paused = true)]
async fn start_syncs_every_mailbox_and_every_request_carries_the_app_version() {
    let server = FakeServer::new();
    let mailbox = server.add_mailbox();
    let inbox = server.label(mailbox, LabelRole::Inbox);
    server.deliver(mailbox, "Plans for Thursday", "ada@example.org", &[inbox]);
    let h = harness(server);

    h.engine.start();
    h.recorder.idle(1).await;

    assert_eq!(h.subjects(mailbox), ["Plans for Thursday"]);
    assert_eq!(
        h.store().synced_version(mailbox).unwrap(),
        Some(h.server.version(mailbox))
    );
    let requests = h.server.requests();
    assert!(!requests.is_empty());
    assert!(requests.iter().all(|r| r.app.as_deref() == Some(APP)));
}

#[tokio::test(start_paused = true)]
async fn two_401s_at_once_cause_one_refresh_whose_pair_is_saved_before_either_retries() {
    let server = FakeServer::new();
    server.add_mailbox();
    server.add_mailbox();
    let h = harness(server);
    h.engine.start();
    h.recorder.idle(1).await;

    h.server.expire_access_tokens();
    h.server.hold_together(2);
    h.server.events.lock().unwrap().clear();
    h.engine.sync_now();
    h.recorder.idle(2).await;

    let events = h.server.events.lock().unwrap().clone();
    let refreshes: Vec<&String> = events
        .iter()
        .filter(|e| e.contains("auth/refresh"))
        .collect();
    assert_eq!(refreshes.len(), 1, "{events:#?}");
    let saved = events.iter().position(|e| e == "saved pha_2").unwrap();
    let retries: Vec<usize> = (0..events.len())
        .filter(|&i| events[i].starts_with("request") && events[i].ends_with(" pha_2"))
        .collect();
    assert_eq!(retries.len(), 2, "{events:#?}");
    assert!(retries.iter().all(|&i| i > saved), "{events:#?}");
    let refused = events
        .iter()
        .filter(|e| e.contains("/changes pha_1"))
        .count();
    assert_eq!(refused, 2, "{events:#?}");
}

#[tokio::test(start_paused = true)]
async fn a_refresh_times_out_inside_the_servers_grace_and_is_tried_again_at_once() {
    let server = FakeServer::new();
    server.add_mailbox();
    let h = harness(server);
    h.engine.start();
    h.recorder.idle(1).await;

    h.server.expire_access_tokens();
    h.server.fail_next(
        to("/auth/refresh"),
        Err(posthouse_engine::sync::transport::TransportError(
            "timed out".into(),
        )),
    );
    let heard = h.recorder.heard().len();
    h.engine.sync_now();
    h.recorder.idle(2).await;

    // The server keeps a used refresh token's successor for 60 seconds, so
    // the retry must reach it well inside that.
    let refreshes = h.server.requests_to("/auth/refresh");
    let [lost, retried] = refreshes.as_slice() else {
        panic!("{refreshes:?}")
    };
    assert_eq!(retried.at, lost.at);
    assert!(
        refreshes
            .iter()
            .all(|r| r.timeout == Some(Duration::from_secs(15)))
    );
    assert!(
        h.server
            .requests()
            .iter()
            .filter(|r| !r.path.ends_with("/auth/refresh"))
            .all(|r| r.timeout.is_none())
    );
    let offline = h.recorder.heard()[heard..]
        .iter()
        .any(|h| matches!(h, Heard::Status(SyncStatus::Offline { .. })));
    assert!(!offline, "{:?}", h.recorder.heard());
}

#[tokio::test(start_paused = true)]
async fn the_pair_is_refreshed_a_few_minutes_before_it_expires() {
    let server = FakeServer::new();
    server.add_mailbox();
    let h = harness(server);
    h.engine.start();
    h.recorder.idle(1).await;
    assert!(h.server.requests_to("/auth/refresh").is_empty());

    tokio::time::advance(Duration::from_secs(56 * 60)).await;
    let advanced = tokio::time::Instant::now();
    h.engine.sync_now();
    h.recorder.idle(2).await;

    // The refresh comes first, so nothing is sent with the old token.
    let after: Vec<_> = h
        .server
        .requests()
        .into_iter()
        .filter(|r| r.at >= advanced)
        .collect();
    assert!(after[0].path.ends_with("/auth/refresh"), "{after:?}");
    assert!(
        after[1..]
            .iter()
            .all(|r| r.bearer.as_deref() == Some("pha_2")),
        "{after:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_first_sync_interrupted_after_two_pages_restarts_and_ends_with_every_message() {
    let server = FakeServer::new();
    let mailbox = server.add_mailbox();
    let inbox = server.label(mailbox, LabelRole::Inbox);
    let mut subjects: Vec<String> = (1..=5).map(|n| format!("Message {n}")).collect();
    for subject in &subjects {
        server.deliver(mailbox, subject, "ann@example.org", &[inbox]);
    }
    server.page_size(2);
    server.fail_next(
        |r| r.path.ends_with("/messages") && r.query.iter().any(|(_, v)| v == "4"),
        Ok(problem(503, "unavailable", None)),
    );
    let h = harness(server);

    h.engine.start();
    h.recorder
        .wait_for(|heard| {
            heard
                .iter()
                .any(|h| matches!(h, Heard::Status(SyncStatus::Offline { .. })))
        })
        .await;
    assert_eq!(h.store().synced_version(mailbox).unwrap(), None);
    h.recorder.idle(1).await;

    let cursors: Vec<Option<String>> = h
        .server
        .requests_to("/messages")
        .iter()
        .map(|r| r.query("cursor").map(str::to_owned))
        .collect();
    let page = |c: &str| Some(c.to_owned());
    assert_eq!(
        cursors,
        [None, page("2"), page("4"), None, page("2"), page("4")]
    );
    subjects.sort();
    assert_eq!(h.subjects(mailbox), subjects);
    assert_eq!(
        h.store().synced_version(mailbox).unwrap(),
        Some(h.server.version(mailbox))
    );
}

#[tokio::test(start_paused = true)]
async fn stop_stops_between_pages_and_start_begins_again() {
    let server = FakeServer::new();
    let mailbox = server.add_mailbox();
    let inbox = server.label(mailbox, LabelRole::Inbox);
    for n in 1..=5 {
        server.deliver(
            mailbox,
            &format!("Message {n}"),
            "ann@example.org",
            &[inbox],
        );
    }
    server.page_size(2);
    let (arrived, release) =
        server.gate(|r| r.path.ends_with("/messages") && r.query.iter().any(|(_, v)| v == "2"));
    let h = harness(server);

    h.engine.start();
    arrived.await.unwrap();
    tokio::join!(h.engine.stop(), async { release.send(()).unwrap() });

    assert_eq!(h.server.requests_to("/messages").len(), 2);
    assert_eq!(h.store().synced_version(mailbox).unwrap(), None);

    h.engine.start();
    h.recorder.idle(1).await;
    assert_eq!(h.subjects(mailbox).len(), 5);
}

#[tokio::test(start_paused = true)]
async fn changes_expired_runs_a_resync_that_removes_what_the_server_lost() {
    let server = FakeServer::new();
    let mailbox = server.add_mailbox();
    let inbox = server.label(mailbox, LabelRole::Inbox);
    server.deliver(mailbox, "Kept", "ann@example.org", &[inbox]);
    let lost = server.deliver(mailbox, "Lost", "bo@example.org", &[inbox]);
    let h = harness(server);
    h.engine.start();
    h.recorder.idle(1).await;
    assert_eq!(h.subjects(mailbox), ["Kept", "Lost"]);

    h.server.delete(mailbox, lost.id);
    h.server.deliver(mailbox, "New", "cy@example.org", &[inbox]);
    h.server.expire_changes(mailbox);
    h.engine.sync_now();
    h.recorder.idle(2).await;

    assert_eq!(h.subjects(mailbox), ["Kept", "New"]);
    assert_eq!(h.server.requests_to("/labels").len(), 2);
    assert_eq!(
        h.store().synced_version(mailbox).unwrap(),
        Some(h.server.version(mailbox))
    );
}

#[tokio::test(start_paused = true)]
async fn a_mailbox_gone_from_me_is_removed_and_a_new_one_gets_a_first_sync() {
    let server = FakeServer::new();
    let old = server.add_mailbox();
    let old_inbox = server.label(old, LabelRole::Inbox);
    server.deliver(old, "Old mail", "ann@example.org", &[old_inbox]);
    let h = harness(server);
    h.engine.start();
    h.recorder.idle(1).await;

    h.server.remove_mailbox(old);
    let new = h.server.add_mailbox();
    let new_inbox = h.server.label(new, LabelRole::Inbox);
    h.server
        .deliver(new, "New mail", "bo@example.org", &[new_inbox]);
    h.engine.refresh_mailboxes();
    h.recorder.idle(2).await;

    let stored: Vec<Uuid> = h
        .store()
        .mailboxes()
        .unwrap()
        .iter()
        .map(|m| m.id)
        .collect();
    assert_eq!(stored, [new]);
    assert_eq!(h.subjects(new), ["New mail"]);
    assert_eq!(h.store().synced_version(old).unwrap(), None);
    let old_view = View {
        mailbox_id: old,
        label_id: old_inbox,
    };
    assert!(
        h.recorder
            .heard()
            .iter()
            .any(|heard| matches!(heard, Heard::Views(v) if v.contains(&old_view)))
    );
}

#[tokio::test(start_paused = true)]
async fn a_503_with_retry_after_30_waits_30_seconds() {
    let server = FakeServer::new();
    server.add_mailbox();
    let h = harness(server);
    h.engine.start();
    h.recorder.idle(1).await;

    h.server
        .fail_next(to("/changes"), Ok(problem(503, "unavailable", Some(30))));
    h.engine.sync_now();
    h.recorder.idle(2).await;

    let changes = h.server.requests_to("/changes");
    let [.., failed, retried] = changes.as_slice() else {
        panic!("{changes:?}")
    };
    assert_eq!(retried.at - failed.at, Duration::from_secs(30));
    assert!(
        h.recorder
            .heard()
            .iter()
            .any(|heard| matches!(heard, Heard::Status(SyncStatus::Offline { .. })))
    );
}

#[tokio::test(start_paused = true)]
async fn sync_now_cuts_a_backoff_short() {
    let server = FakeServer::new();
    server.add_mailbox();
    let h = harness(server);
    h.engine.start();
    h.recorder.idle(1).await;

    h.server
        .fail_next(to("/changes"), Ok(problem(503, "unavailable", Some(300))));
    h.engine.sync_now();
    h.recorder
        .wait_for(|heard| {
            heard
                .iter()
                .any(|h| matches!(h, Heard::Status(SyncStatus::Offline { .. })))
        })
        .await;
    h.engine.sync_now();
    h.recorder.idle(2).await;

    let changes = h.server.requests_to("/changes");
    let [.., failed, retried] = changes.as_slice() else {
        panic!("{changes:?}")
    };
    assert!(retried.at - failed.at < Duration::from_secs(1));
}

#[tokio::test(start_paused = true)]
async fn after_sleeping_past_its_retry_time_the_engine_retries_on_waking() {
    let server = FakeServer::new();
    server.add_mailbox();
    let h = harness(server);
    h.engine.start();
    h.recorder.idle(1).await;

    h.server
        .fail_next(to("/changes"), Ok(problem(503, "unavailable", Some(300))));
    h.engine.sync_now();
    h.recorder
        .wait_for(|heard| {
            heard
                .iter()
                .any(|h| matches!(h, Heard::Status(SyncStatus::Offline { .. })))
        })
        .await;
    h.sleep_through(Duration::from_secs(60 * 60));
    h.engine.woke();
    h.recorder.idle(2).await;

    let changes = h.server.requests_to("/changes");
    let [.., failed, retried] = changes.as_slice() else {
        panic!("{changes:?}")
    };
    assert!(retried.at - failed.at < Duration::from_secs(1));
}

#[tokio::test(start_paused = true)]
async fn waking_before_its_retry_time_retries_at_that_time_not_later() {
    let server = FakeServer::new();
    server.add_mailbox();
    let h = harness(server);
    h.engine.start();
    h.recorder.idle(1).await;

    h.server
        .fail_next(to("/changes"), Ok(problem(503, "unavailable", Some(300))));
    h.engine.sync_now();
    h.recorder
        .wait_for(|heard| {
            heard
                .iter()
                .any(|h| matches!(h, Heard::Status(SyncStatus::Offline { .. })))
        })
        .await;
    h.sleep_through(Duration::from_secs(60));
    h.engine.woke();
    h.recorder.idle(2).await;

    // Five minutes after the failure by the wall clock: one of them asleep.
    let changes = h.server.requests_to("/changes");
    let [.., failed, retried] = changes.as_slice() else {
        panic!("{changes:?}")
    };
    assert_eq!(retried.at - failed.at, Duration::from_secs(240));
}

#[tokio::test(start_paused = true)]
async fn a_wake_just_before_the_wait_begins_is_not_lost() {
    let server = FakeServer::new();
    server.add_mailbox();
    let h = harness(server);
    h.engine.start();
    h.recorder.idle(1).await;

    // The Mac sleeps and wakes after the engine sets its retry time, but
    // before it starts waiting: inside its call to say it is offline.
    let engine = Arc::downgrade(&h.engine);
    let slept = Arc::clone(&h.slept);
    *h.recorder.on_status.lock().unwrap() = Some(Box::new(move |status| {
        if matches!(status, SyncStatus::Offline { .. }) {
            *slept.lock().unwrap() += Duration::from_secs(60 * 60);
            if let Some(engine) = engine.upgrade() {
                engine.woke();
            }
        }
    }));
    h.server
        .fail_next(to("/changes"), Ok(problem(503, "unavailable", Some(300))));
    h.engine.sync_now();
    h.recorder.idle(2).await;

    let changes = h.server.requests_to("/changes");
    let [.., failed, retried] = changes.as_slice() else {
        panic!("{changes:?}")
    };
    assert!(retried.at - failed.at < Duration::from_secs(1));
}

#[tokio::test(start_paused = true)]
async fn a_clock_set_back_on_waking_never_makes_the_wait_longer() {
    let server = FakeServer::new();
    server.add_mailbox();
    let h = harness(server);
    h.engine.start();
    h.recorder.idle(1).await;

    h.server
        .fail_next(to("/changes"), Ok(problem(503, "unavailable", Some(300))));
    h.engine.sync_now();
    h.recorder
        .wait_for(|heard| {
            heard
                .iter()
                .any(|h| matches!(h, Heard::Status(SyncStatus::Offline { .. })))
        })
        .await;
    h.set_clock_back(Duration::from_secs(2 * 60 * 60));
    h.engine.woke();
    h.recorder.idle(2).await;

    let changes = h.server.requests_to("/changes");
    let [.., failed, retried] = changes.as_slice() else {
        panic!("{changes:?}")
    };
    assert_eq!(retried.at - failed.at, Duration::from_secs(300));
}

#[tokio::test(start_paused = true)]
async fn network_failures_back_off_from_one_second_doubling() {
    let server = FakeServer::new();
    server.add_mailbox();
    let h = harness(server);
    h.engine.start();
    h.recorder.idle(1).await;

    for _ in 0..3 {
        h.server.fail_next(
            to("/changes"),
            Err(posthouse_engine::sync::transport::TransportError(
                "no route".into(),
            )),
        );
    }
    h.engine.sync_now();
    h.recorder.idle(2).await;

    let changes = h.server.requests_to("/changes");
    let gaps: Vec<u64> = changes[changes.len() - 4..]
        .windows(2)
        .map(|w| (w[1].at - w[0].at).as_secs())
        .collect();
    assert_eq!(gaps, [1, 2, 4]);
}

#[tokio::test(start_paused = true)]
async fn device_revoked_deletes_the_data_directory_and_calls_signed_out() {
    let server = FakeServer::new();
    server.add_mailbox();
    let h = harness(server);
    h.engine.start();
    h.recorder.idle(1).await;
    assert!(h.data_dir().exists());

    h.server.revoke();
    h.engine.sync_now();
    h.recorder
        .wait_for(|heard| heard.contains(&Heard::SignedOut(SignedOutReason::DeviceRevoked)))
        .await;

    assert!(!h.data_dir().exists());
    assert_eq!(h.engine.store().err(), Some(EngineError::SignedOut));
    assert_eq!(h.engine.sign_out().await, Err(EngineError::SignedOut));
}

#[tokio::test(start_paused = true)]
async fn sign_out_tells_the_server_then_deletes_the_data_directory() {
    let server = FakeServer::new();
    server.add_mailbox();
    let h = harness(server);
    h.engine.start();
    h.recorder.idle(1).await;

    h.engine.sign_out().await.unwrap();

    assert_eq!(h.server.requests_to("/auth/sign-out").len(), 1);
    assert!(!h.data_dir().exists());
    assert!(
        h.recorder
            .heard()
            .contains(&Heard::SignedOut(SignedOutReason::SignedOut))
    );
}

#[tokio::test(start_paused = true)]
async fn views_changed_names_only_the_views_a_page_of_changes_touched() {
    let server = FakeServer::new();
    let mailbox = server.add_mailbox();
    let inbox = server.label(mailbox, LabelRole::Inbox);
    let work = server.add_label(mailbox, "Work");
    let first = server.deliver(mailbox, "In the inbox", "ann@example.org", &[inbox]);
    server.deliver(mailbox, "At work", "bo@example.org", &[work]);
    let h = harness(server);
    h.engine.start();
    h.recorder.idle(1).await;

    h.server.mark_read(mailbox, first.id);
    let before = h.recorder.heard().len();
    h.engine.sync_now();
    h.recorder.idle(2).await;

    let views: Vec<Vec<View>> = h.recorder.heard()[before..]
        .iter()
        .filter_map(|heard| match heard {
            Heard::Views(views) => Some(views.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(views, [vec![inbox_view(&h, mailbox)]]);
}

#[tokio::test(start_paused = true)]
async fn upgrade_required_stops_retrying_until_woken() {
    let server = FakeServer::new();
    server.add_mailbox();
    server.fail_next(to("/v1/me"), Ok(problem(426, "upgrade-required", None)));
    let h = harness(server);

    h.engine.start();
    h.recorder
        .wait_for(|heard| heard.contains(&Heard::Status(SyncStatus::UpgradeRequired)))
        .await;
    tokio::time::sleep(Duration::from_secs(3600)).await;

    assert_eq!(h.server.requests_to("/v1/me").len(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_sync_over_fixture_mail_logs_no_subjects_addresses_or_tokens() {
    let server = FakeServer::new();
    let mailbox = server.add_mailbox();
    let inbox = server.label(mailbox, LabelRole::Inbox);
    let mut secrets = vec![];
    for (subject, from) in [
        ("Quarterly secret plans", "ada@lovelace.example"),
        ("Dinner on Friday", "grace@hopper.example"),
    ] {
        let message = server.deliver(mailbox, subject, from, &[inbox]);
        secrets.extend([
            subject.to_owned(),
            from.to_owned(),
            message.snippet.clone(),
            message.to[0].address.clone(),
        ]);
    }
    server.fail_next(to("/labels"), Ok(problem(503, "unavailable", None)));
    let h = harness_logging(server, LogLevel::Trace);
    h.engine.start();
    h.recorder.idle(1).await;
    h.server.expire_access_tokens();
    h.server.expire_changes(mailbox);
    h.engine.sync_now();
    h.recorder.idle(2).await;

    let logs = h.recorder.logs.lock().unwrap().clone();
    assert!(logs.iter().any(|l| l.starts_with("Warn")), "{logs:#?}");
    for line in &logs {
        for secret in &secrets {
            assert!(!line.contains(secret.as_str()), "{line}");
        }
        assert!(!line.contains("pha_") && !line.contains("phr_"), "{line}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_mailbox_not_found_fetches_me_again() {
    let server = FakeServer::new();
    server.add_mailbox();
    let h = harness(server);
    h.engine.start();
    h.recorder.idle(1).await;
    assert_eq!(h.server.requests_to("/v1/me").len(), 1);

    h.server
        .fail_next(to("/changes"), Ok(problem(404, "not-found", None)));
    h.engine.sync_now();
    h.recorder.idle(2).await;

    assert_eq!(h.server.requests_to("/v1/me").len(), 2);
}

#[tokio::test(start_paused = true)]
async fn sign_out_with_no_answer_fails_offline_and_keeps_everything() {
    let server = FakeServer::new();
    server.add_mailbox();
    let h = harness(server);
    h.engine.start();
    h.recorder.idle(1).await;

    h.server.fail_next(
        to("/auth/sign-out"),
        Err(posthouse_engine::sync::transport::TransportError(
            "no route".into(),
        )),
    );

    assert_eq!(h.engine.sign_out().await, Err(EngineError::Offline));
    assert!(h.data_dir().join("store.sqlite").exists());
    assert!(h.engine.store().is_ok());
    assert!(
        !h.recorder
            .heard()
            .iter()
            .any(|heard| matches!(heard, Heard::SignedOut(_)))
    );
}

/// The events since `from` that are saves, failed or not.
fn saves(h: &Harness, from: usize) -> Vec<String> {
    h.server.events.lock().unwrap()[from..]
        .iter()
        .filter(|e| e.starts_with("saved ") || e.starts_with("couldn't save "))
        .cloned()
        .collect()
}

#[tokio::test(start_paused = true)]
async fn a_pair_the_app_couldnt_save_is_still_used_and_saved_before_the_next_request() {
    let server = FakeServer::new();
    server.add_mailbox();
    let h = harness(server);
    h.engine.start();
    h.recorder.idle(1).await;

    h.recorder.saves_fail.store(usize::MAX, Ordering::SeqCst);
    h.server.expire_access_tokens();
    h.engine.sync_now();
    h.recorder.idle(2).await;

    // The server has taken the old refresh token, so the new pair is the
    // only one that works: the engine goes on with it, and refreshes once.
    assert_eq!(h.server.requests_to("/auth/refresh").len(), 1);
    let last = h.server.requests().pop().unwrap();
    assert_eq!(last.bearer.as_deref(), Some("pha_2"));
    assert!(
        !h.recorder
            .heard()
            .iter()
            .any(|heard| matches!(heard, Heard::SignedOut(_)))
    );
    let logs = h.recorder.logs.lock().unwrap().clone();
    assert!(
        logs.iter()
            .any(|l| l.starts_with("Warn ") && l.contains("couldn't save the token pair")),
        "{logs:#?}"
    );
    assert!(
        logs.iter()
            .all(|l| !l.contains("pha_") && !l.contains("phr_"))
    );

    h.recorder.saves_fail.store(0, Ordering::SeqCst);
    let from = h.server.events.lock().unwrap().len();
    h.engine.sync_now();
    h.recorder.idle(3).await;

    let events = h.server.events.lock().unwrap()[from..].to_vec();
    assert_eq!(saves(&h, from), ["saved pha_2"], "{events:#?}");
    let saved = events.iter().position(|e| e == "saved pha_2").unwrap();
    let first_request = events
        .iter()
        .position(|e| e.starts_with("request"))
        .unwrap();
    assert!(saved < first_request, "{events:#?}");
}

#[tokio::test(start_paused = true)]
async fn a_refresh_while_a_pair_is_unsaved_saves_the_newer_pair() {
    let server = FakeServer::new();
    server.add_mailbox();
    let h = harness(server);
    h.engine.start();
    h.recorder.idle(1).await;

    h.recorder.saves_fail.store(usize::MAX, Ordering::SeqCst);
    h.server.expire_access_tokens();
    h.engine.sync_now();
    h.recorder.idle(2).await;
    h.server.expire_access_tokens();
    h.engine.sync_now();
    h.recorder.idle(3).await;
    assert_eq!(h.server.requests_to("/auth/refresh").len(), 2);

    h.recorder.saves_fail.store(0, Ordering::SeqCst);
    let from = h.server.events.lock().unwrap().len();
    h.engine.sync_now();
    h.recorder.idle(4).await;

    assert_eq!(saves(&h, from), ["saved pha_3"]);
}

#[tokio::test(start_paused = true)]
async fn an_idle_engine_tries_an_unsaved_pair_again_within_a_minute() {
    let server = FakeServer::new();
    server.add_mailbox();
    server.accept_live();
    let h = harness(server);
    h.engine.start();
    h.recorder.idle(1).await;

    h.recorder.saves_fail.store(usize::MAX, Ordering::SeqCst);
    h.server.expire_access_tokens();
    h.engine.sync_now();
    h.recorder.idle(2).await;

    h.recorder.saves_fail.store(0, Ordering::SeqCst);
    let from = h.server.events.lock().unwrap().len();
    let requests = h.server.requests().len();
    tokio::time::sleep(Duration::from_secs(61)).await;

    assert_eq!(saves(&h, from), ["saved pha_2"]);
    // Nothing else made the engine try: it sent no request.
    assert_eq!(h.server.requests().len(), requests);
}

#[tokio::test(start_paused = true)]
async fn a_body_download_saves_an_unsaved_pair_first() {
    let server = FakeServer::new();
    let mailbox = server.add_mailbox();
    let inbox = server.label(mailbox, LabelRole::Inbox);
    // Too old for prefetch to fetch it first.
    let message = server.deliver_raw(
        mailbox,
        b"From: ann@example.org\r\nSubject: Hi\r\n\r\nSee you Thursday\r\n",
        std::time::SystemTime::now() - Duration::from_secs(40 * 86400),
        &[inbox],
    );
    let h = harness(server);
    h.engine.start();
    h.recorder.idle(1).await;

    h.recorder.saves_fail.store(usize::MAX, Ordering::SeqCst);
    h.server.expire_access_tokens();
    h.engine.sync_now();
    h.recorder.idle(2).await;

    h.recorder.saves_fail.store(0, Ordering::SeqCst);
    let from = h.server.events.lock().unwrap().len();
    h.engine.body(message.id, false).await.unwrap();

    let events = h.server.events.lock().unwrap()[from..].to_vec();
    assert_eq!(saves(&h, from), ["saved pha_2"], "{events:#?}");
    let saved = events.iter().position(|e| e == "saved pha_2").unwrap();
    let download = events.iter().position(|e| e.contains("/raw/")).unwrap();
    assert!(saved < download, "{events:#?}");
}

#[tokio::test(start_paused = true)]
async fn stopping_tries_an_unsaved_pair_one_last_time() {
    let server = FakeServer::new();
    server.add_mailbox();
    let h = harness(server);
    h.engine.start();
    h.recorder.idle(1).await;

    h.recorder.saves_fail.store(usize::MAX, Ordering::SeqCst);
    h.server.expire_access_tokens();
    h.engine.sync_now();
    h.recorder.idle(2).await;

    h.recorder.saves_fail.store(0, Ordering::SeqCst);
    let from = h.server.events.lock().unwrap().len();
    h.engine.stop().await;

    assert_eq!(saves(&h, from), ["saved pha_2"]);
}

#[tokio::test(start_paused = true)]
async fn a_refresh_that_ends_while_the_engine_stops_has_its_pair_tried_last() {
    let server = FakeServer::new();
    server.add_mailbox();
    let h = harness(server);
    h.engine.start();
    h.recorder.idle(1).await;

    h.server.expire_access_tokens();
    let (arrived, release) = h.server.gate(to("/auth/refresh"));
    h.engine.sync_now();
    arrived.await.unwrap();
    let from = h.server.events.lock().unwrap().len();
    // The refresh's own save fails; the Keychain is back for the last try.
    h.recorder.saves_fail.store(1, Ordering::SeqCst);
    let finish_refresh = async {
        tokio::time::sleep(Duration::from_millis(10)).await;
        release.send(()).unwrap();
    };
    tokio::join!(h.engine.stop(), finish_refresh);

    assert_eq!(saves(&h, from), ["couldn't save pha_2", "saved pha_2"]);
}

#[tokio::test(start_paused = true)]
async fn a_restarted_engine_keeps_trying_a_pair_left_unsaved() {
    let server = FakeServer::new();
    server.add_mailbox();
    let h = harness(server);
    h.engine.start();
    h.recorder.idle(1).await;

    h.recorder.saves_fail.store(usize::MAX, Ordering::SeqCst);
    h.server.expire_access_tokens();
    h.engine.sync_now();
    h.recorder.idle(2).await;
    h.engine.stop().await;
    h.engine.start();
    h.recorder.idle(3).await;

    h.recorder.saves_fail.store(0, Ordering::SeqCst);
    let from = h.server.events.lock().unwrap().len();
    let requests = h.server.requests().len();
    tokio::time::sleep(Duration::from_secs(61)).await;

    assert_eq!(saves(&h, from), ["saved pha_2"]);
    assert_eq!(h.server.requests().len(), requests);
}
