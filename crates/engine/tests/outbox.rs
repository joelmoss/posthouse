//! The outbox: Actions shown at once, sent once, and laid over whatever the
//! server's state becomes (docs/engine.md, "The outbox").

mod support;

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use posthouse_engine::engine::{
    ATTACHMENTS_KEPT, Engine, EngineConfig, EngineError, Observer, Seams, SignedOutReason,
    SyncStatus, TokenSaveError, TokenStore, UPLOAD_PIECE,
};
use posthouse_engine::log::{LogLevel, Logger};
use posthouse_engine::lost_changes::{self, LostChanges};
use posthouse_engine::store::{
    DropReason, LabelChange, LabelRefusal, LastMe, Row, Store, Unwanted, View,
};
use posthouse_engine::sync::AppVersion;
use posthouse_engine::sync::transport::{Request, TransportError};
use posthouse_protocol::{Action, Change, Flag, Label, LabelRole, Message, Platform, TokenPair};
use support::{FakeServer, WallClock, problem, to};
use tempfile::TempDir;
use tokio::sync::Notify;
use uuid::Uuid;

#[derive(Clone, Debug, PartialEq)]
enum Heard {
    Views(Vec<View>),
    Status(SyncStatus),
    Dropped,
    SignedOut(SignedOutReason),
}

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

    fn count(&self, matches: impl Fn(&Heard) -> bool) -> usize {
        self.heard
            .lock()
            .unwrap()
            .iter()
            .filter(|h| matches(h))
            .count()
    }

    /// Waits until `done` holds, checked each time the engine reports something, for at most a day
    /// on the paused clock.
    async fn until(&self, done: impl Fn() -> bool) {
        let wait = async {
            loop {
                let changed = self.changed.notified();
                if done() {
                    return;
                }
                changed.await;
            }
        };
        let waited = tokio::time::timeout(Duration::from_secs(86_400), wait).await;
        assert!(waited.is_ok(), "heard {:?}", self.heard.lock().unwrap());
    }

    fn idles(&self) -> usize {
        self.count(|h| *h == Heard::Status(SyncStatus::Idle))
    }

    fn failures(&self) -> usize {
        self.count(|h| {
            use SyncStatus::{Failing, Offline};
            matches!(h, Heard::Status(Offline { .. } | Failing { .. }))
        })
    }

    /// Waits for the next time the engine goes idle, once `act` is done.
    async fn idle_after(&self, act: impl FnOnce()) {
        let before = self.idles();
        act();
        self.until(|| self.idles() > before).await;
    }

    /// Waits for the next pass that fails, once `act` is done.
    async fn failure_after(&self, act: impl FnOnce()) {
        let before = self.failures();
        act();
        self.until(|| self.failures() > before).await;
    }
}

impl Observer for Recorder {
    fn views_changed(&self, views: Vec<View>) {
        self.hear(Heard::Views(views));
    }
    fn status(&self, status: SyncStatus) {
        self.hear(Heard::Status(status));
    }
    fn actions_dropped(&self) {
        self.hear(Heard::Dropped);
    }
    fn signed_out(&self, reason: SignedOutReason) {
        self.hear(Heard::SignedOut(reason));
    }
}

impl TokenStore for Recorder {
    fn save(&self, _tokens: TokenPair) -> Result<(), TokenSaveError> {
        Ok(())
    }
}

impl Logger for Recorder {
    fn log(&self, _level: LogLevel, _message: String) {}
}

/// A Device with one Mailbox, whose Inbox holds one unread Message.
struct Device {
    server: FakeServer,
    engine: Engine,
    recorder: Arc<Recorder>,
    clock: WallClock,
    dir: TempDir,
    mailbox: Uuid,
    message: Message,
}

fn open(
    server: &FakeServer,
    dir: &Path,
    clock: &WallClock,
    signed_in: Option<LastMe>,
) -> (Engine, Arc<Recorder>) {
    let recorder = Arc::new(Recorder::default());
    let config = EngineConfig {
        data_dir: dir.join("engine"),
        server_url: "https://posthouse.test".into(),
        app: AppVersion {
            platform: Platform::Mac,
            version: "1.4.0".into(),
            build: "212".into(),
        },
        signed_in,
    };
    let seams = Seams {
        transport: Arc::new(server.clone()),
        runtime: tokio::runtime::Handle::current(),
        jitter: Arc::new(|| 0.0),
        clock: clock.seam(),
        log_level: LogLevel::Warn,
        upload_piece: UPLOAD_PIECE,
        attachments_kept: ATTACHMENTS_KEPT,
    };
    let (saves, observes, logs) = (recorder.clone(), recorder.clone(), recorder.clone());
    let engine = Engine::open_with(config, server.sign_in(), saves, observes, logs, seams).unwrap();
    (engine, recorder)
}

impl Device {
    /// Signed in, and synced.
    async fn new() -> Device {
        let server = FakeServer::new();
        let mailbox = server.add_mailbox();
        let inbox = server.label(mailbox, LabelRole::Inbox);
        let message = server.deliver(mailbox, "Lunch", "ada@example.org", &[inbox]);
        let dir = tempfile::tempdir().unwrap();
        let clock = WallClock::new();
        let (engine, recorder) = open(&server, dir.path(), &clock, None);
        let device = Device {
            server,
            engine,
            recorder,
            clock,
            dir,
            mailbox,
            message,
        };
        device.recorder.idle_after(|| device.engine.start()).await;
        device
    }

    /// Quits the app and opens it again.
    async fn relaunch(&mut self) {
        self.engine.stop().await;
        self.open_again(None);
    }

    fn open_again(&mut self, signed_in: Option<LastMe>) {
        let elsewhere = tempfile::tempdir().unwrap();
        // The old engine goes first, as the old app does.
        self.engine = open(&self.server, elsewhere.path(), &self.clock, None).0;
        (self.engine, self.recorder) = open(&self.server, self.dir.path(), &self.clock, signed_in);
    }

    fn store(&self) -> Arc<Store> {
        self.engine.store().unwrap()
    }

    async fn set(&self, flag: Flag, set: bool) -> Vec<Uuid> {
        let ids = vec![self.message.id];
        self.engine
            .set_flag(self.mailbox, ids, flag, set, None)
            .await
            .unwrap()
            .message_ids
    }

    /// The Flags the reader shows on the Message.
    fn shown(&self) -> Vec<Flag> {
        let store = self.store();
        let thread = store.thread(self.mailbox, self.message.thread_id).unwrap();
        thread[0].flags.clone()
    }

    /// Its Thread's row in the Inbox.
    fn row(&self) -> Row {
        let label_id = self.server.label(self.mailbox, LabelRole::Inbox);
        let mailbox_id = self.mailbox;
        let view = View {
            mailbox_id,
            label_id,
        };
        self.store().rows(view, 0, 1).unwrap().remove(0)
    }

    /// The Flags the server has on it.
    fn on_server(&self) -> Vec<Flag> {
        self.server.flags(self.mailbox, self.message.id)
    }

    fn batches(&self) -> usize {
        self.server.requests_to("/actions").len()
    }

    /// Whether every Action has left the outbox.
    fn outbox_is_empty(&self) -> bool {
        self.store().mailboxes_waiting().unwrap().is_empty()
    }
}

fn offline() -> Result<posthouse_engine::sync::transport::Response, TransportError> {
    Err(TransportError("offline".into()))
}

#[tokio::test(start_paused = true)]
async fn a_change_shows_at_once_and_reaches_the_server_once() {
    let d = Device::new().await;
    assert!(d.row().unread);
    let (arrived, release) = d.server.gate(to("/actions"));

    let idles = d.recorder.idles();
    assert_eq!(d.set(Flag::Read, true).await, [d.message.id]);

    // Before the server has answered.
    arrived.await.unwrap();
    assert_eq!(d.shown(), [Flag::Read]);
    assert!(!d.row().unread);
    assert_eq!(d.on_server(), []);
    release.send(()).unwrap();
    d.recorder.until(|| d.recorder.idles() > idles).await;
    assert_eq!(d.on_server(), [Flag::Read]);
    assert_eq!(d.shown(), [Flag::Read]);
    assert!(d.outbox_is_empty());
    assert_eq!(d.batches(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_change_that_already_shows_queues_nothing() {
    let d = Device::new().await;
    d.server.set_offline(true);
    d.set(Flag::Starred, true).await;

    assert!(d.set(Flag::Starred, true).await.is_empty());
    assert!(d.set(Flag::Read, false).await.is_empty());

    assert_eq!(d.store().unsent_actions().unwrap(), 1);
}

#[tokio::test(start_paused = true)]
async fn changes_made_offline_survive_quitting_and_reach_the_server_in_order() {
    let mut d = Device::new().await;
    d.server.set_offline(true);
    d.recorder.failure_after(|| d.engine.sync_now()).await;
    d.set(Flag::Starred, true).await;
    d.set(Flag::Read, true).await;
    d.set(Flag::Starred, false).await;
    assert_eq!(d.shown(), [Flag::Read]);

    d.relaunch().await;

    assert_eq!(d.shown(), [Flag::Read]);
    assert!(!d.row().unread);
    assert_eq!(d.store().unsent_actions().unwrap(), 3);
    d.recorder.failure_after(|| d.engine.start()).await;
    d.server.set_offline(false);
    d.recorder.idle_after(|| d.engine.network_changed()).await;
    assert_eq!(d.on_server(), [Flag::Read]);
    assert_eq!(d.shown(), [Flag::Read]);
    assert_eq!(d.server.acted(d.mailbox).len(), 3);
    assert!(d.outbox_is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_batch_whose_answer_was_lost_is_sent_again_under_the_same_ids() {
    let d = Device::new().await;
    d.server.lose_next_results();
    let idles = d.recorder.idles();

    d.set(Flag::Starred, true).await;
    d.recorder.until(|| d.recorder.idles() > idles).await;

    assert_eq!(d.batches(), 2);
    assert_eq!(d.server.acted(d.mailbox).len(), 1, "applied once");
    assert_eq!(d.shown(), [Flag::Starred]);
    assert!(d.outbox_is_empty());
}

#[tokio::test(start_paused = true)]
async fn an_action_stays_until_its_version_has_synced() {
    let d = Device::new().await;
    d.server.fail_next(to("/changes"), offline());

    let failures = d.recorder.failures();
    d.set(Flag::Starred, true).await;
    d.recorder.until(|| d.recorder.failures() > failures).await;

    assert_eq!(d.on_server(), [Flag::Starred]);
    assert_eq!(d.shown(), [Flag::Starred]);
    assert!(!d.outbox_is_empty());
    assert_eq!(d.store().unsent_actions().unwrap(), 0);
    let idles = d.recorder.idles();
    d.recorder.until(|| d.recorder.idles() > idles).await;
    assert!(d.outbox_is_empty());
    assert_eq!(d.batches(), 1);
}

#[tokio::test(start_paused = true)]
async fn changes_from_two_devices_merge() {
    let d = Device::new().await;
    d.server.set_offline(true);
    d.recorder.failure_after(|| d.engine.sync_now()).await;
    d.set(Flag::Starred, true).await;
    // On another Device.
    d.server.mark_read(d.mailbox, d.message.id);

    d.server.set_offline(false);
    d.recorder.idle_after(|| d.engine.sync_now()).await;

    for flags in [d.shown(), d.on_server()] {
        assert!(flags.contains(&Flag::Read) && flags.contains(&Flag::Starred));
    }
}

#[tokio::test(start_paused = true)]
async fn a_rejected_actions_effect_goes_and_the_reason_is_kept_until_told() {
    let mut d = Device::new().await;
    d.server.set_offline(true);
    d.recorder.failure_after(|| d.engine.sync_now()).await;
    d.set(Flag::Starred, true).await;
    d.set(Flag::Read, true).await;
    d.server.reject_next("too-large");

    d.server.set_offline(false);
    d.recorder.idle_after(|| d.engine.sync_now()).await;

    // Only the first was rejected.
    assert_eq!(d.shown(), [Flag::Read]);
    assert!(!d.row().starred);
    assert!(d.outbox_is_empty());
    assert_eq!(d.recorder.count(|h| *h == Heard::Dropped), 1);
    d.relaunch().await;
    let dropped = d.store().dropped_actions().unwrap();
    assert_eq!(dropped.len(), 1);
    assert_eq!(dropped[0].subject.as_deref(), Some("Lunch"));
    assert!(
        matches!(&dropped[0].change, Change::ChangeFlags { add, .. } if *add == [Flag::Starred])
    );
    let DropReason::Rejected(why) = &dropped[0].reason else {
        panic!("{dropped:?}")
    };
    assert_eq!(why.name(), Some("too-large"));

    let told = dropped[0].position;
    d.engine.forget_dropped_actions(told).await.unwrap();

    assert_eq!(d.store().dropped_actions().unwrap(), []);
}

/// The Actions can't be sent, so what shows afterwards is the outbox laid over the new state.
#[tokio::test(start_paused = true)]
async fn a_resync_keeps_the_outbox_and_lays_it_over_the_new_state() {
    for restored in [false, true] {
        let d = Device::new().await;
        d.server.set_offline(true);
        d.recorder.failure_after(|| d.engine.sync_now()).await;
        d.set(Flag::Starred, true).await;
        if restored {
            d.server.restore();
        }
        d.server.mark_read(d.mailbox, d.message.id);
        d.server.expire_changes(d.mailbox);
        d.server.set_offline(false);
        d.server
            .fail_next(to("/actions"), Ok(problem(500, "broken", None)));

        d.recorder.failure_after(|| d.engine.sync_now()).await;

        assert_eq!(d.server.requests_to("/labels").len(), 2, "it resynced");
        assert_eq!(d.on_server(), [Flag::Read]);
        assert_eq!(d.shown(), [Flag::Read, Flag::Starred]);
        assert!(d.row().starred);
        assert_eq!(d.store().unsent_actions().unwrap(), 1);
        let idles = d.recorder.idles();
        d.recorder.until(|| d.recorder.idles() > idles).await;
        assert_eq!(d.on_server(), [Flag::Read, Flag::Starred]);
        assert!(d.outbox_is_empty());
    }
}

/// `/v1/me` tells the Device of the restore, but the Resync it calls for fails at first. Until it
/// is done, an Action may name a System label the server has made again.
#[tokio::test(start_paused = true)]
async fn after_a_restore_nothing_is_sent_until_the_mailbox_has_resynced() {
    let d = Device::new().await;
    for _ in 0..5 {
        d.server.mark_read(d.mailbox, d.message.id);
    }
    d.recorder.idle_after(|| d.engine.sync_now()).await;
    d.server.set_offline(true);
    d.recorder.failure_after(|| d.engine.sync_now()).await;
    d.set(Flag::Starred, true).await;
    d.server.restore();
    d.server.edit(d.mailbox, |mailbox| {
        mailbox.messages[0].version = 2;
        mailbox.summary.version = 2;
    });
    d.server.set_offline(false);
    d.server.fail_next(to("/changes"), offline());

    d.recorder
        .failure_after(|| d.engine.refresh_mailboxes())
        .await;

    assert_eq!(d.server.acted(d.mailbox), []);
    assert!(d.shown().contains(&Flag::Starred));
    assert!(!d.outbox_is_empty());

    d.recorder.idle_after(|| d.engine.sync_now()).await;
    assert!(d.on_server().contains(&Flag::Starred));
    assert!(d.shown().contains(&Flag::Starred));
    assert!(d.outbox_is_empty());
}

/// The restored server doesn't know the Device's tokens, so the person signs in again.
#[tokio::test(start_paused = true)]
async fn actions_wait_through_signing_in_again_after_a_restore() {
    let mut d = Device::new().await;
    d.server.set_offline(true);
    d.recorder.failure_after(|| d.engine.sync_now()).await;
    d.set(Flag::Starred, true).await;
    d.server.restore_without_tokens();
    d.server.set_offline(false);
    d.engine.sync_now();
    let signed_out = |heard: &Heard| *heard == Heard::SignedOut(SignedOutReason::SignInAgain);
    d.recorder.until(|| d.recorder.count(signed_out) == 1).await;

    let (user_id, history) = (d.server.user(), d.server.history());
    d.open_again(Some(LastMe { user_id, history }));
    assert_eq!(d.shown(), [Flag::Starred]);
    d.recorder.idle_after(|| d.engine.start()).await;

    assert_eq!(d.on_server(), [Flag::Starred]);
    assert_eq!(d.shown(), [Flag::Starred]);
    assert!(d.outbox_is_empty());
}

/// The restore lost what the first Action did, and the person has changed their mind since. The
/// Device hears of the restore from `/v1/me`, or only when it asks for changes.
#[tokio::test(start_paused = true)]
async fn after_a_restore_actions_with_a_result_go_again_first_under_the_same_ids() {
    for from_me in [true, false] {
        let d = Device::new().await;
        d.server.fail_next(to("/changes"), offline());
        let failures = d.recorder.failures();
        d.set(Flag::Starred, true).await;
        d.recorder.until(|| d.recorder.failures() > failures).await;
        let before = d.server.acted(d.mailbox);
        assert_eq!(before.len(), 1);
        d.server.set_offline(true);
        d.recorder.failure_after(|| d.engine.sync_now()).await;
        d.set(Flag::Starred, false).await;

        d.server.restore();
        d.server.edit(d.mailbox, |mailbox| {
            mailbox.acted.clear();
            mailbox.messages[0].flags.clear();
            mailbox.messages[0].version = 2;
            mailbox.summary.version = 2;
        });
        d.server.set_offline(false);
        let sync = || match from_me {
            true => d.engine.refresh_mailboxes(),
            false => d.engine.sync_now(),
        };
        d.recorder.idle_after(sync).await;

        let after: Vec<Action> = d.server.acted(d.mailbox);
        assert_eq!(after.len(), 2);
        assert_eq!(after[0], before[0]);
        assert_eq!(d.on_server(), []);
        assert_eq!(d.shown(), []);
        assert!(d.outbox_is_empty());
    }
}

/// Nothing else waits, so there is nothing to send until the restore is heard of. No `/v1/me`
/// follows to have the Mailbox looked at again.
#[tokio::test(start_paused = true)]
async fn a_restore_heard_of_by_changes_alone_sends_an_action_with_a_result_again() {
    let d = Device::new().await;
    d.server.fail_next(to("/changes"), offline());
    let failures = d.recorder.failures();
    d.set(Flag::Starred, true).await;
    d.recorder.until(|| d.recorder.failures() > failures).await;
    d.server.restore();
    d.server.edit(d.mailbox, |mailbox| {
        mailbox.acted.clear();
        mailbox.messages[0].flags.clear();
        mailbox.messages[0].version = 2;
        mailbox.summary.version = 2;
    });

    d.recorder.idle_after(|| d.engine.sync_now()).await;

    assert_eq!(d.on_server(), [Flag::Starred]);
    assert_eq!(d.shown(), [Flag::Starred]);
    assert!(d.outbox_is_empty());
}

/// The Device last pulled before the restore, and its batch arrives after it. The second Action
/// alone would leave the star the first one sets.
#[tokio::test(start_paused = true)]
async fn a_restore_between_a_pull_and_a_send_keeps_the_order_actions_were_taken_in() {
    let d = Device::new().await;
    d.server.fail_next(to("/changes"), offline());
    let failures = d.recorder.failures();
    d.set(Flag::Starred, true).await;
    d.recorder.until(|| d.recorder.failures() > failures).await;
    let first = d.server.acted(d.mailbox).remove(0);
    let (arrived, release) = d.server.gate(to("/actions"));
    let idles = d.recorder.idles();
    d.set(Flag::Starred, false).await;
    d.engine.sync_now();
    arrived.await.unwrap();

    d.server.restore();
    d.server.edit(d.mailbox, |mailbox| {
        mailbox.acted.clear();
        mailbox.messages[0].flags.clear();
        mailbox.messages[0].version = 2;
        mailbox.summary.version = 2;
    });
    release.send(()).unwrap();
    d.recorder.until(|| d.recorder.idles() > idles).await;

    let acted = d.server.acted(d.mailbox);
    assert_eq!(acted.len(), 2);
    assert_eq!(acted[0], first);
    assert_eq!(d.on_server(), []);
    assert_eq!(d.shown(), []);
    assert!(d.outbox_is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_batch_refused_with_no_restore_waits_rather_than_going_again_at_once() {
    let d = Device::new().await;
    d.server
        .fail_next(to("/actions"), Ok(problem(410, "changes-expired", None)));
    let (failures, idles) = (d.recorder.failures(), d.recorder.idles());

    d.set(Flag::Starred, true).await;
    d.recorder.until(|| d.recorder.failures() > failures).await;

    assert_eq!(d.batches(), 1);
    d.recorder.until(|| d.recorder.idles() > idles).await;
    let sent = d.server.requests_to("/actions");
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[1].at - sent[0].at, Duration::from_secs(1));
    assert_eq!(d.on_server(), [Flag::Starred]);
}

/// As in a store from an older engine.
#[tokio::test(start_paused = true)]
async fn a_device_that_knows_no_history_sends_nothing_until_it_hears_of_one() {
    let mut d = Device::new().await;
    d.engine.stop().await;
    let path = d.dir.path().join("engine/store.sqlite");
    let conn = rusqlite::Connection::open(path).unwrap();
    assert_eq!(conn.execute("DELETE FROM last_me", []).unwrap(), 1);
    drop(conn);
    d.relaunch().await;
    d.set(Flag::Starred, true).await;
    d.server.fail_next(to("/v1/me"), offline());

    d.recorder.failure_after(|| d.engine.start()).await;
    assert_eq!(d.batches(), 0);
    let idles = d.recorder.idles();
    d.recorder.until(|| d.recorder.idles() > idles).await;

    assert_eq!(d.on_server(), [Flag::Starred]);
}

#[tokio::test(start_paused = true)]
async fn an_action_doesnt_cut_short_the_servers_retry_after() {
    let d = Device::new().await;
    d.server
        .fail_next(to("/changes"), Ok(problem(503, "unavailable", Some(30))));
    d.recorder.failure_after(|| d.engine.sync_now()).await;
    let failed = tokio::time::Instant::now();
    let idles = d.recorder.idles();

    d.set(Flag::Starred, true).await;
    d.recorder.until(|| d.recorder.idles() > idles).await;

    let sent = d.server.requests_to("/actions")[0].at;
    assert_eq!(sent - failed, Duration::from_secs(30));
}

#[tokio::test(start_paused = true)]
async fn mail_still_arrives_while_the_server_cant_take_an_action() {
    let d = Device::new().await;
    d.server
        .fail_next(to("/actions"), Ok(problem(400, "bad-request", None)));
    let inbox = d.server.label(d.mailbox, LabelRole::Inbox);
    let new = d
        .server
        .deliver(d.mailbox, "Dinner", "ada@example.org", &[inbox]);
    let failures = d.recorder.failures();

    d.set(Flag::Starred, true).await;
    d.recorder.until(|| d.recorder.failures() > failures).await;

    let arrived = d.store().thread(d.mailbox, new.thread_id).unwrap();
    assert_eq!(arrived.len(), 1);
    assert_eq!(d.shown(), [Flag::Starred]);
    assert_eq!(d.store().unsent_actions().unwrap(), 1);
}

#[tokio::test(start_paused = true)]
async fn actions_wait_90_days_and_are_then_dropped_and_told() {
    const DAY: Duration = Duration::from_secs(24 * 60 * 60);
    let d = Device::new().await;
    d.server.set_offline(true);
    d.recorder.failure_after(|| d.engine.sync_now()).await;
    d.set(Flag::Starred, true).await;
    d.clock.sleep_through(2 * DAY);
    d.set(Flag::Read, true).await;
    d.clock.sleep_through(89 * DAY);

    d.server.set_offline(false);
    d.recorder.idle_after(|| d.engine.sync_now()).await;

    assert_eq!(d.on_server(), [Flag::Read]);
    assert_eq!(d.shown(), [Flag::Read]);
    assert_eq!(d.recorder.count(|h| *h == Heard::Dropped), 1);
    let dropped = d.store().dropped_actions().unwrap();
    let reasons: Vec<_> = dropped.iter().map(|d| &d.reason).collect();
    assert_eq!(reasons, [&DropReason::TooOld]);
}

#[tokio::test(start_paused = true)]
async fn a_mailbox_that_goes_drops_its_actions_and_says_so() {
    let d = Device::new().await;
    d.server.add_mailbox();
    d.server.set_offline(true);
    d.recorder.failure_after(|| d.engine.sync_now()).await;
    d.set(Flag::Starred, true).await;
    d.server.remove_mailbox(d.mailbox);

    d.server.set_offline(false);
    d.recorder.idle_after(|| d.engine.refresh_mailboxes()).await;

    assert!(d.outbox_is_empty());
    assert_eq!(d.recorder.count(|h| *h == Heard::Dropped), 1);
    let dropped = d.store().dropped_actions().unwrap();
    assert_eq!(dropped[0].reason, DropReason::MailboxGone);
    assert_eq!(dropped[0].subject.as_deref(), Some("Lunch"));

    // A store with no Mailboxes may become another User's, who isn't told.
    let (user_id, history) = (Uuid::now_v7(), d.server.history());
    let store = d.store();
    let last = LastMe { user_id, history };
    store.write(move |w| w.set_last_me(last)).unwrap();
    assert_eq!(store.dropped_actions().unwrap(), []);
}

/// The fake server refuses a batch over the limits.
#[tokio::test(start_paused = true)]
async fn a_long_outbox_goes_in_batches_the_server_takes_in_order() {
    let d = Device::new().await;
    let many: Vec<Uuid> = (0..1500)
        .map(|_| {
            d.server
                .deliver(d.mailbox, "Many", "ada@example.org", &[])
                .id
        })
        .collect();
    d.recorder.idle_after(|| d.engine.sync_now()).await;
    d.server.set_offline(true);
    d.recorder.failure_after(|| d.engine.sync_now()).await;
    let store = d.store();
    let many = d
        .engine
        .set_flag(d.mailbox, many, Flag::Starred, true, None);
    assert_eq!(many.await.unwrap().message_ids.len(), 1500);
    for n in 0..120 {
        d.set(Flag::Read, n % 2 == 0).await;
    }
    let waiting = store.unsent_actions().unwrap();
    assert_eq!(waiting, 122, "1,000 Messages to an Action");

    d.server.set_offline(false);
    d.recorder.idle_after(|| d.engine.sync_now()).await;

    let acted = d.server.acted(d.mailbox);
    assert_eq!(acted.len(), 122);
    let read = |action: &Action| match &action.change {
        Change::ChangeFlags { add, .. } => add.contains(&Flag::Read),
        change => panic!("{change:?}"),
    };
    let order: Vec<bool> = acted[2..].iter().map(read).collect();
    assert_eq!(order, (0..120).map(|n| n % 2 == 0).collect::<Vec<_>>());
    assert!(d.outbox_is_empty());
}

// The end of a sign-in

impl Recorder {
    async fn signed_out(&self) -> SignedOutReason {
        let ended = || {
            let heard = self.heard.lock().unwrap();
            heard.iter().find_map(|heard| match heard {
                Heard::SignedOut(reason) => Some(*reason),
                _ => None,
            })
        };
        self.until(|| ended().is_some()).await;
        ended().unwrap()
    }
}

impl Device {
    /// What the next launch would find was lost.
    fn lost(&self) -> Option<LostChanges> {
        lost_changes::read(&self.dir.path().join("engine"))
    }
}

/// Offline, with two changes the server hasn't heard of.
async fn a_device_with_two_unsent_actions() -> Device {
    let d = Device::new().await;
    d.server.set_offline(true);
    d.recorder.failure_after(|| d.engine.sync_now()).await;
    d.set(Flag::Starred, true).await;
    d.set(Flag::Read, true).await;
    d
}

fn revoke(d: &Device) {
    d.server.revoke();
    d.server.set_offline(false);
    d.engine.sync_now();
}

#[tokio::test(start_paused = true)]
async fn a_revoked_device_says_how_many_actions_its_store_took_with_it() {
    let d = a_device_with_two_unsent_actions().await;

    revoke(&d);

    let revoked = SignedOutReason::DeviceRevoked { lost: Some(2) };
    assert_eq!(d.recorder.signed_out().await, revoked);
    assert!(!d.dir.path().join("engine").exists());
}

#[tokio::test(start_paused = true)]
async fn a_store_that_cant_be_counted_is_deleted_all_the_same() {
    let d = a_device_with_two_unsent_actions().await;
    let path = d.dir.path().join("engine/store.sqlite");
    let other = rusqlite::Connection::open(path).unwrap();
    other
        .execute_batch("PRAGMA foreign_keys = OFF; DROP TABLE outbox")
        .unwrap();
    drop(other);

    revoke(&d);

    let revoked = SignedOutReason::DeviceRevoked { lost: None };
    assert_eq!(d.recorder.signed_out().await, revoked);
    assert!(!d.dir.path().join("engine").exists());
}

/// Its write waits behind another, so it is in the outbox neither before the count nor after it.
/// The deletion waits for neither.
#[tokio::test(start_paused = true)]
async fn an_action_on_its_way_in_as_the_device_is_revoked_may_have_been_lost() {
    let d = Device::new().await;
    let (begun, has_begun) = std::sync::mpsc::channel();
    let (release, released) = std::sync::mpsc::channel::<()>();
    let store = d.store();
    let writing = std::thread::spawn(move || {
        let _ = store.write(move |_| {
            begun.send(()).unwrap();
            let _ = released.recv();
            Ok(())
        });
    });
    has_begun.recv().unwrap();
    let ids = vec![d.message.id];
    let mut change = Box::pin(d.engine.set_flag(d.mailbox, ids, Flag::Starred, true, None));
    // Its task runs up to the write while this one waits its turn.
    assert!(futures::poll!(&mut change).is_pending());
    tokio::task::yield_now().await;

    revoke(&d);

    let revoked = SignedOutReason::DeviceRevoked { lost: None };
    assert_eq!(d.recorder.signed_out().await, revoked);
    assert!(!d.dir.path().join("engine").exists());
    release.send(()).unwrap();
    let _ = change.await;
    writing.join().unwrap();
}

/// The store has closed by the second try, so it can't be counted again.
#[cfg(unix)]
#[tokio::test(start_paused = true)]
async fn a_deletion_tried_again_gives_the_first_trys_count() {
    use std::os::unix::fs::PermissionsExt;

    let d = a_device_with_two_unsent_actions().await;
    let mode = |m| std::fs::set_permissions(d.dir.path(), std::fs::Permissions::from_mode(m));
    mode(0o555).unwrap();
    d.recorder.failure_after(|| revoke(&d)).await;
    mode(0o755).unwrap();

    assert_eq!(d.engine.sign_out().await, Ok(()));

    let revoked = SignedOutReason::DeviceRevoked { lost: Some(2) };
    assert_eq!(d.recorder.signed_out().await, revoked);
    assert!(!d.dir.path().join("engine").exists());
}

/// The app quit before it deleted the tokens. The new store has no History to name, so the server
/// can't say that the Device was revoked.
#[tokio::test(start_paused = true)]
async fn a_launch_with_the_tokens_of_a_revoked_device_still_knows_what_was_lost() {
    let mut d = a_device_with_two_unsent_actions().await;
    revoke(&d);
    d.recorder.signed_out().await;

    d.open_again(None);
    d.server.revoke();
    d.engine.start();

    assert_eq!(d.recorder.signed_out().await, SignedOutReason::SignInAgain);
    assert_eq!(d.lost(), Some(LostChanges { count: Some(2) }));
}

/// The app quit between keeping the count and deleting the store.
#[tokio::test(start_paused = true)]
async fn a_store_counted_again_isnt_added_to_the_first_count() {
    for (kept, lost) in [(Some(2), Some(2)), (Some(1), Some(2)), (None, None)] {
        let d = a_device_with_two_unsent_actions().await;
        let dir = d.dir.path().join("engine");
        lost_changes::keep(&dir, LostChanges { count: kept }).unwrap();

        revoke(&d);

        let revoked = SignedOutReason::DeviceRevoked { lost };
        assert_eq!(d.recorder.signed_out().await, revoked);
        assert_eq!(d.lost(), Some(LostChanges { count: lost }));
    }
}

/// The same, and then the server was restored, so the store is kept for the next sign-in.
#[tokio::test(start_paused = true)]
async fn actions_kept_after_all_arent_said_to_be_lost() {
    let d = a_device_with_two_unsent_actions().await;
    let two = LostChanges { count: Some(2) };
    lost_changes::keep(&d.dir.path().join("engine"), two).unwrap();
    d.server.restore_without_tokens();
    d.server.set_offline(false);
    d.engine.sync_now();

    assert_eq!(d.recorder.signed_out().await, SignedOutReason::SignInAgain);
    assert_eq!(d.lost(), None);
}

#[tokio::test(start_paused = true)]
async fn a_loss_that_cant_be_kept_stops_nothing() {
    let d = a_device_with_two_unsent_actions().await;
    // Where it is written first.
    std::fs::create_dir(d.dir.path().join("engine.lost-changes.new")).unwrap();

    revoke(&d);

    let revoked = SignedOutReason::DeviceRevoked { lost: Some(2) };
    assert_eq!(d.recorder.signed_out().await, revoked);
    assert!(!d.dir.path().join("engine").exists());
    assert_eq!(d.lost(), None);
}

/// The app warned them first.
#[tokio::test(start_paused = true)]
async fn someone_signing_out_leaves_no_count() {
    let d = a_device_with_two_unsent_actions().await;
    d.server.set_offline(false);

    assert_eq!(d.engine.sign_out().await, Ok(()));

    assert_eq!(d.recorder.signed_out().await, SignedOutReason::SignedOut);
    assert_eq!(d.lost(), None);
}

// Archiving

/// A Thread of a Device's, to archive: some of its Messages carry Inbox, and some never did.
struct Mixed {
    device: Device,
    inbox: Uuid,
    archive: Uuid,
    /// Oldest first, as `labels` lists them.
    messages: Vec<Message>,
}

impl Mixed {
    async fn new() -> Mixed {
        let device = Device::new().await;
        let (server, mailbox) = (&device.server, device.mailbox);
        let inbox = server.label(mailbox, LabelRole::Inbox);
        let archive = server.label(mailbox, LabelRole::Archive);
        let sent = server.label(mailbox, LabelRole::Sent);
        let work = server.add_label(mailbox, "Work");
        let thread = device.message.thread_id;
        let mut messages = vec![device.message.clone()];
        for labels in [&[inbox, work][..], &[sent], &[inbox, archive], &[sent]] {
            messages.push(reply(&device, thread, labels));
        }
        device
            .recorder
            .idle_after(|| device.engine.sync_now())
            .await;
        Mixed {
            device,
            inbox,
            archive,
            messages,
        }
    }

    async fn change(&self, changes: Vec<LabelChange>) -> Vec<LabelChange> {
        let d = &self.device;
        let done = d.engine.change_labels(d.mailbox, changes, None).await;
        done.unwrap().changes
    }

    /// As the app does: only the Messages in Inbox.
    async fn archive(&self) -> Vec<LabelChange> {
        let in_inbox = self
            .messages
            .iter()
            .filter(|m| m.labels.contains(&self.inbox));
        self.change(vec![LabelChange {
            message_ids: in_inbox.map(|m| m.id).collect(),
            add: vec![self.archive],
            remove: vec![self.inbox],
        }])
        .await
    }

    async fn undo(&self, done: Vec<LabelChange>) -> Vec<LabelChange> {
        let opposite = |change: LabelChange| LabelChange {
            message_ids: change.message_ids,
            add: change.remove,
            remove: change.add,
        };
        self.change(done.into_iter().map(opposite).collect()).await
    }

    /// Each Message's Labels as the reader shows them, then as the server has them.
    fn labels(&self) -> [Vec<Vec<Uuid>>; 2] {
        let d = &self.device;
        let thread = d.store().thread(d.mailbox, d.message.thread_id).unwrap();
        let on_server = |m: &Message| d.server.labels(d.mailbox, m.id);
        [
            thread.into_iter().map(|m| sorted(m.labels)).collect(),
            self.messages.iter().map(on_server).map(sorted).collect(),
        ]
    }

    fn before(&self) -> Vec<Vec<Uuid>> {
        self.messages
            .iter()
            .map(|m| sorted(m.labels.clone()))
            .collect()
    }

    fn archived(&self) -> Vec<Vec<Uuid>> {
        let mut labels = self.before();
        for labels in &mut labels {
            if labels.contains(&self.inbox) {
                labels.retain(|label| ![self.inbox, self.archive].contains(label));
                labels.push(self.archive);
                labels.sort_unstable();
            }
        }
        labels
    }

    /// The Thread's row in the Label's View, if it is there.
    fn row_in(&self, label_id: Uuid) -> Option<Row> {
        let mailbox_id = self.device.mailbox;
        let view = View {
            mailbox_id,
            label_id,
        };
        let store = self.device.store();
        let rows = store.rows(view, 0, 100).unwrap();
        assert_eq!(rows.len(), store.row_count(view).unwrap() as usize);
        rows.into_iter().next()
    }
}

fn sorted(mut labels: Vec<Uuid>) -> Vec<Uuid> {
    labels.sort_unstable();
    labels
}

/// New mail in the Thread.
fn reply(d: &Device, thread: Uuid, labels: &[Uuid]) -> Message {
    let mut message = d
        .server
        .deliver(d.mailbox, "Lunch", "bo@example.org", labels);
    d.server
        .change(d.mailbox, message.id, |m| m.thread_id = thread);
    message.thread_id = thread;
    message
}

#[tokio::test(start_paused = true)]
async fn archiving_offline_moves_the_thread_between_views_at_once() {
    let m = Mixed::new().await;
    let d = &m.device;
    d.server.set_offline(true);
    d.recorder.failure_after(|| d.engine.sync_now()).await;

    m.archive().await;

    assert_eq!(m.labels(), [m.archived(), m.before()]);
    assert_eq!(m.row_in(m.inbox), None);
    // Sorted by the newest it archived, though later Messages aren't in Archive.
    let row = m.row_in(m.archive).unwrap();
    assert_eq!(row.sorted_at, m.messages[3].received_at);
    assert_eq!(row.received_at, m.messages[4].received_at);
    let labels = d.store().thread_labels(d.mailbox, d.message.thread_id);
    let labels = labels.unwrap();
    assert!(labels.contains(&m.archive) && !labels.contains(&m.inbox));
    // Again, it has nothing left to do.
    assert_eq!(m.archive().await, []);
    assert_eq!(d.store().unsent_actions().unwrap(), 1);

    d.server.set_offline(false);
    d.recorder.idle_after(|| d.engine.sync_now()).await;
    assert_eq!(m.labels(), [m.archived(), m.archived()]);
    assert!(m.row_in(m.archive).is_some() && m.row_in(m.inbox).is_none());
    assert!(d.outbox_is_empty());
}

/// It wasn't in Archive before, unlike the one above.
#[tokio::test(start_paused = true)]
async fn archiving_brings_a_thread_into_the_archive_and_tells_both_views() {
    let d = Device::new().await;
    let mailbox_id = d.mailbox;
    let [inbox, archive] = [LabelRole::Inbox, LabelRole::Archive].map(|role| View {
        mailbox_id,
        label_id: d.server.label(mailbox_id, role),
    });
    let store = d.store();
    let threads = |view| {
        let rows = store.rows(view, 0, 10).unwrap();
        rows.iter().map(|row| row.thread_id).collect::<Vec<_>>()
    };
    assert_eq!(threads(inbox), [d.message.thread_id]);
    assert!(threads(archive).is_empty());
    let told = |view| {
        d.recorder
            .count(|h| matches!(h, Heard::Views(views) if views.contains(&view)))
    };
    let before = [told(inbox), told(archive)];
    d.server.set_offline(true);

    let change = LabelChange {
        message_ids: vec![d.message.id],
        add: vec![archive.label_id],
        remove: vec![inbox.label_id],
    };
    d.engine
        .change_labels(mailbox_id, vec![change], None)
        .await
        .unwrap();

    assert!(threads(inbox).is_empty());
    assert_eq!(threads(archive), [d.message.thread_id]);
    assert!(told(inbox) > before[0] && told(archive) > before[1]);
}

/// The server's migration made a Label the person had named Archive the System label.
#[tokio::test(start_paused = true)]
async fn a_label_the_device_holds_can_become_the_archive() {
    let d = Device::new().await;
    d.server.edit(d.mailbox, |mailbox| {
        mailbox
            .labels
            .retain(|label| label.role != Some(LabelRole::Archive));
    });
    let own = d.server.add_label(d.mailbox, "ARCHIVE");
    let theirs = d
        .server
        .deliver(d.mailbox, "Old", "ada@example.org", &[own]);
    // It has never heard of the Archive that the fake began with.
    let dir = tempfile::tempdir().unwrap();
    let (engine, recorder) = open(&d.server, dir.path(), &d.clock, None);
    recorder.idle_after(|| engine.start()).await;
    let store = engine.store().unwrap();
    let held = || {
        let labels = store.labels(d.mailbox).unwrap();
        labels.into_iter().find(|label| label.id == own).unwrap()
    };
    assert_eq!(held().role, None);

    d.server.edit(d.mailbox, |mailbox| {
        mailbox.summary.version += 1;
        let version = mailbox.summary.version;
        let label = mailbox.labels.iter_mut().find(|l| l.id == own).unwrap();
        (label.name, label.role) = ("Archive".into(), Some(LabelRole::Archive));
        label.version = version;
    });
    recorder.idle_after(|| engine.sync_now()).await;

    assert_eq!(held().name, "Archive");
    assert_eq!(held().role, Some(LabelRole::Archive));
    let change = LabelChange {
        message_ids: vec![d.message.id],
        add: vec![own],
        remove: vec![d.server.label(d.mailbox, LabelRole::Inbox)],
    };
    engine
        .change_labels(d.mailbox, vec![change], None)
        .await
        .unwrap();
    let view = View {
        mailbox_id: d.mailbox,
        label_id: own,
    };
    let rows = store.rows(view, 0, 10).unwrap();
    let threads: Vec<_> = rows.iter().map(|row| row.thread_id).collect();
    assert_eq!(threads, [theirs.thread_id, d.message.thread_id]);
}

/// The server is restored to before the migration that made its Archives, which then makes them
/// again under other IDs. The old one is gone or, if it was a person's Label that has since been
/// named Archive, is only theirs again. Returns the new one.
fn restore_and_remake_the_archive(m: &Mixed, was_a_persons: bool) -> Uuid {
    let d = &m.device;
    let remade = Uuid::now_v7();
    d.server.restore();
    d.server.edit(d.mailbox, |mailbox| {
        mailbox.acted.clear();
        let old = mailbox.labels.iter_mut().find(|l| l.id == m.archive);
        let old = old.unwrap();
        let archive = Label {
            id: remade,
            ..old.clone()
        };
        if was_a_persons {
            (old.name, old.role) = ("Old stuff".into(), None);
        } else {
            mailbox.labels.retain(|label| label.id != m.archive);
        }
        mailbox.labels.push(archive);
        for (message, before) in mailbox.messages.iter_mut().zip(&m.messages) {
            message.labels = before.labels.clone();
        }
        for message in &mut mailbox.messages {
            message.labels.retain(|label| *label != m.archive);
        }
    });
    remade
}

/// Whether or not the server had answered the archive, which the restore undid. An undo and a redo
/// taken with the old ID find the new one.
#[tokio::test(start_paused = true)]
async fn an_archive_goes_to_the_archive_a_restored_server_made_again() {
    for (answered, was_a_persons) in [(false, false), (true, false), (false, true)] {
        let m = Mixed::new().await;
        let d = &m.device;
        d.server
            .deliver(d.mailbox, "Old", "ada@example.org", &[m.archive]);
        d.recorder.idle_after(|| d.engine.sync_now()).await;
        let done = if answered {
            d.server.fail_next(to("/changes"), offline());
            let failures = d.recorder.failures();
            let done = m.archive().await;
            d.recorder.until(|| d.recorder.failures() > failures).await;
            assert_eq!(d.server.acted(d.mailbox).len(), 1);
            done
        } else {
            d.server.set_offline(true);
            d.recorder.failure_after(|| d.engine.sync_now()).await;
            m.archive().await
        };
        let remade = restore_and_remake_the_archive(&m, was_a_persons);
        d.server.set_offline(false);
        let (arrived, release) = d.server.gate(to("/messages"));
        let idles = d.recorder.idles();
        d.engine.refresh_mailboxes();
        arrived.await.unwrap();

        // Part-way through the Resync, the Device knows only the new one, and shows what the old
        // one held there.
        let archives: Vec<_> = d.store().labels(d.mailbox).unwrap();
        let archives = archives
            .iter()
            .filter(|l| l.role == Some(LabelRole::Archive));
        assert_eq!(archives.map(|l| l.id).collect::<Vec<_>>(), [remade]);
        let view = View {
            mailbox_id: d.mailbox,
            label_id: remade,
        };
        assert_eq!(d.store().row_count(view).unwrap(), 2);
        assert_eq!(m.row_in(m.inbox), None);

        release.send(()).unwrap();
        d.recorder.until(|| d.recorder.idles() > idles).await;
        let [shown, on_server] = m.labels();
        for (at, before) in m.messages.iter().enumerate() {
            let in_inbox = before.labels.contains(&m.inbox);
            assert_eq!(on_server[at].contains(&remade), in_inbox, "{at}");
            assert!(!on_server[at].contains(&m.inbox), "{at}");
        }
        assert_eq!(shown, on_server);
        assert!(m.row_in(remade).is_some() && m.row_in(m.inbox).is_none());
        assert_eq!(m.row_in(m.archive), None);
        assert!(d.outbox_is_empty());

        if was_a_persons {
            // The old ID is that Label's, so it means that one now.
            continue;
        }
        let undone = m.undo(done).await;
        // It alone was in Archive before, and is still.
        let kept = 3;
        for (at, labels) in m.labels()[0].iter().enumerate() {
            let was_in_inbox = m.messages[at].labels.contains(&m.inbox);
            assert_eq!(labels.contains(&m.inbox), was_in_inbox, "{at}");
            assert_eq!(labels.contains(&remade), at == kept, "{at}");
        }
        m.undo(undone).await;
        assert!(m.row_in(remade).is_some() && m.row_in(m.inbox).is_none());
        assert_eq!(m.labels()[0], shown);
    }
}

/// The rest of the change is made. A Message it leaves with no Label is still in the Inbox.
#[tokio::test(start_paused = true)]
async fn a_label_to_add_that_is_gone_is_passed_over() {
    let m = Mixed::new().await;
    let d = &m.device;
    let gone = Uuid::now_v7();
    let change = |message: &Message| LabelChange {
        message_ids: vec![message.id],
        add: vec![gone],
        remove: vec![m.inbox],
    };

    assert_eq!(m.change(vec![change(&m.messages[0])]).await, []);
    assert!(d.outbox_is_empty());

    let done = m.change(vec![change(&m.messages[1])]).await;
    let lost_inbox = LabelChange {
        add: vec![],
        ..change(&m.messages[1])
    };
    assert_eq!(done, [lost_inbox]);
    m.go_online().await;
    let mut labels = m.before();
    labels[1].retain(|label| *label != m.inbox);
    assert_eq!(m.labels(), [labels.clone(), labels]);
}

/// Another Device deletes the Label while the move to it waits.
#[tokio::test(start_paused = true)]
async fn a_waiting_move_to_a_label_that_goes_shows_as_the_server_will_leave_it() {
    let m = Mixed::new().await;
    let d = &m.device;
    let trips = d.server.add_label(d.mailbox, "Trips");
    d.recorder.idle_after(|| d.engine.sync_now()).await;
    m.go_offline().await;
    let ids: Vec<_> = m.messages.iter().map(|message| message.id).collect();
    m.change(vec![LabelChange {
        message_ids: ids,
        add: vec![trips],
        remove: vec![m.inbox],
    }])
    .await;
    assert!(m.row_in(trips).is_some() && m.row_in(m.inbox).is_none());

    d.server.delete_label(d.mailbox, trips);
    d.server.set_offline(false);
    d.server
        .fail_next(to("/actions"), Ok(problem(500, "broken", None)));
    d.recorder.failure_after(|| d.engine.sync_now()).await;

    assert_eq!(d.store().unsent_actions().unwrap(), 1);
    // The first had no other, so it is back in the Inbox.
    let mut left = m.before();
    for labels in &mut left[1..] {
        labels.retain(|label| *label != m.inbox);
    }
    assert_eq!(m.labels(), [left.clone(), m.before()]);
    assert_eq!(m.row_in(m.inbox).unwrap().sorted_at, d.message.received_at);
    d.recorder.idle_after(|| d.engine.sync_now()).await;
    assert_eq!(m.labels(), [left.clone(), left]);
    assert!(d.outbox_is_empty());
}

/// Undone while the archive waits, once the server has it but the Device hasn't synced that, and
/// once it has.
#[tokio::test(start_paused = true)]
async fn undoing_an_archive_puts_back_the_labels_each_message_had() {
    for when in ["waiting", "sent", "synced"] {
        let m = Mixed::new().await;
        let d = &m.device;
        let archived = match when {
            "waiting" => {
                d.server.set_offline(true);
                d.recorder.failure_after(|| d.engine.sync_now()).await;
                m.archive().await
            }
            "sent" => {
                d.server.fail_next(to("/changes"), offline());
                let failures = d.recorder.failures();
                let archived = m.archive().await;
                d.recorder.until(|| d.recorder.failures() > failures).await;
                assert_eq!(m.labels()[1], m.archived());
                assert!(!d.outbox_is_empty());
                archived
            }
            _ => {
                let idles = d.recorder.idles();
                let archived = m.archive().await;
                d.recorder.until(|| d.recorder.idles() > idles).await;
                assert!(d.outbox_is_empty());
                archived
            }
        };

        let undone = m.undo(archived.clone()).await;

        assert_eq!(m.labels()[0], m.before(), "{when}");
        assert_eq!(
            m.row_in(m.inbox).unwrap().sorted_at,
            m.messages[3].received_at
        );
        d.server.set_offline(false);
        d.recorder.idle_after(|| d.engine.sync_now()).await;
        assert_eq!(m.labels(), [m.before(), m.before()], "{when}");
        assert!(d.outbox_is_empty());

        // And the undo's opposite archives it again.
        m.undo(undone).await;
        assert_eq!(m.labels()[0], m.archived(), "{when}");
    }
}

/// The reply comes while the archive waits, or after it has synced.
#[tokio::test(start_paused = true)]
async fn a_reply_to_an_archived_thread_shows_it_in_inbox_and_archive() {
    for waiting in [true, false] {
        let m = Mixed::new().await;
        let d = &m.device;
        if waiting {
            d.server.set_offline(true);
            d.recorder.failure_after(|| d.engine.sync_now()).await;
        }
        let idles = d.recorder.idles();
        let archived = m.archive().await;
        if !waiting {
            d.recorder.until(|| d.recorder.idles() > idles).await;
            assert!(d.outbox_is_empty());
            assert_eq!(m.labels(), [m.archived(), m.archived()]);
        }
        d.server.set_offline(false);
        let new = reply(d, d.message.thread_id, &[m.inbox]);
        d.recorder.idle_after(|| d.engine.sync_now()).await;

        assert_eq!(m.row_in(m.inbox).unwrap().sorted_at, new.received_at);
        let row = m.row_in(m.archive).unwrap();
        assert_eq!(row.sorted_at, m.messages[3].received_at);

        // Undoing the archive leaves the reply alone.
        m.undo(archived).await;
        let mut before = m.before();
        before.push(vec![m.inbox]);
        assert_eq!(m.labels()[0], before);
    }
}

/// The other Device's change syncs first, while the server can't take the archive.
#[tokio::test(start_paused = true)]
async fn archiving_keeps_a_label_another_device_added() {
    let m = Mixed::new().await;
    let d = &m.device;
    d.server.set_offline(true);
    d.recorder.failure_after(|| d.engine.sync_now()).await;
    m.archive().await;
    let travel = d.server.add_label(d.mailbox, "Travel");
    d.server
        .change(d.mailbox, d.message.id, |m| m.labels.push(travel));

    d.server.set_offline(false);
    d.server
        .fail_next(to("/actions"), Ok(problem(500, "broken", None)));
    d.recorder.failure_after(|| d.engine.sync_now()).await;

    let both = sorted(vec![m.archive, travel]);
    let [shown, on_server] = m.labels();
    assert_eq!(shown[0], both);
    assert_eq!(on_server[0], sorted(vec![m.inbox, travel]));
    let idles = d.recorder.idles();
    d.recorder.until(|| d.recorder.idles() > idles).await;
    for labels in m.labels() {
        assert_eq!(labels[0], both);
    }
}

#[tokio::test(start_paused = true)]
async fn a_dropped_archive_names_its_labels_though_the_mailbox_has_gone() {
    let m = Mixed::new().await;
    let d = &m.device;
    d.server.add_mailbox();
    d.server.set_offline(true);
    d.recorder.failure_after(|| d.engine.sync_now()).await;
    m.archive().await;
    d.server.remove_mailbox(d.mailbox);

    d.server.set_offline(false);
    d.recorder.idle_after(|| d.engine.refresh_mailboxes()).await;

    let dropped = d.store().dropped_actions().unwrap();
    let roles: Vec<_> = dropped[0].labels.iter().map(|label| label.role).collect();
    assert_eq!(roles, [Some(LabelRole::Archive), Some(LabelRole::Inbox)]);
}

/// The fake server refuses an Action that names more than 1,000 Messages.
#[tokio::test(start_paused = true)]
async fn a_change_of_labels_to_many_messages_is_split() {
    let d = Device::new().await;
    let inbox = d.server.label(d.mailbox, LabelRole::Inbox);
    let archive = d.server.label(d.mailbox, LabelRole::Archive);
    let message_ids: Vec<Uuid> = (0..1500)
        .map(|_| {
            let message = d
                .server
                .deliver(d.mailbox, "Many", "ada@example.org", &[inbox]);
            message.id
        })
        .collect();
    d.recorder.idle_after(|| d.engine.sync_now()).await;
    let change = LabelChange {
        message_ids: message_ids.clone(),
        add: vec![archive],
        remove: vec![inbox],
    };
    let idles = d.recorder.idles();

    let done = d
        .engine
        .change_labels(d.mailbox, vec![change.clone()], None)
        .await;

    assert_eq!(done.unwrap().changes, [change]);
    d.recorder.until(|| d.recorder.idles() > idles).await;
    let sizes: Vec<_> = d.server.acted(d.mailbox).iter().map(names).collect();
    assert_eq!(sizes, [1000, 500]);
    assert_eq!(d.server.labels(d.mailbox, message_ids[1499]), [archive]);
}

/// How many Messages the Action names.
fn names(action: &Action) -> usize {
    action.change.message_ids().len()
}

// Deleting

impl Mixed {
    fn trash(&self) -> Uuid {
        self.device
            .server
            .label(self.device.mailbox, LabelRole::Trash)
    }

    /// As the app does: Trash is added, and the other Labels stay.
    async fn delete(&self, messages: &[Message]) -> Vec<LabelChange> {
        self.change(vec![LabelChange {
            message_ids: messages.iter().map(|m| m.id).collect(),
            add: vec![self.trash()],
            remove: vec![],
        }])
        .await
    }

    /// These Labels, one list for each Message, with Trash on the Messages at `places` too.
    fn trashed(&self, mut labels: Vec<Vec<Uuid>>, places: &[usize]) -> Vec<Vec<Uuid>> {
        for &place in places {
            labels[place].push(self.trash());
            labels[place].sort_unstable();
        }
        labels
    }

    /// How many Messages the Thread's row in each View counts, for those that list it.
    fn counts(&self) -> Vec<(String, i64)> {
        let labels = self.device.store().labels(self.device.mailbox).unwrap();
        let count = |label: Label| Some((label.name, self.row_in(label.id)?.message_count));
        labels.into_iter().filter_map(count).collect()
    }

    async fn go_offline(&self) {
        let d = &self.device;
        d.server.set_offline(true);
        d.recorder.failure_after(|| d.engine.sync_now()).await;
    }

    async fn go_online(&self) {
        let d = &self.device;
        let idles = d.recorder.idles();
        d.server.set_offline(false);
        d.engine.sync_now();
        // The first Idle can be of a pass that began before the last Action was taken.
        let done = || d.recorder.idles() > idles && d.outbox_is_empty();
        d.recorder.until(done).await;
    }
}

fn counted(counts: &[(&str, i64)]) -> Vec<(String, i64)> {
    counts
        .iter()
        .map(|(name, n)| ((*name).into(), *n))
        .collect()
}

#[tokio::test(start_paused = true)]
async fn a_thread_deleted_offline_is_only_in_trash_and_undo_puts_each_message_back() {
    let m = Mixed::new().await;
    let d = &m.device;
    let before = m.counts();
    assert_eq!(
        before,
        counted(&[("Archive", 5), ("Inbox", 5), ("Sent", 5), ("Work", 5)])
    );
    m.go_offline().await;

    let deleted = m.delete(&m.messages).await;

    let trashed = m.trashed(m.before(), &[0, 1, 2, 3, 4]);
    assert_eq!(m.labels(), [trashed.clone(), m.before()]);
    assert_eq!(m.counts(), counted(&[("Trash", 5)]));
    let labels = d.store().thread_labels(d.mailbox, d.message.thread_id);
    assert_eq!(labels.unwrap(), [m.trash()]);
    m.go_online().await;
    assert_eq!(m.labels(), [trashed.clone(), trashed]);
    assert_eq!(m.counts(), counted(&[("Trash", 5)]));

    m.go_offline().await;
    m.undo(deleted).await;
    assert_eq!(m.labels()[0], m.before());
    assert_eq!(m.counts(), before);
    m.go_online().await;
    assert_eq!(m.labels(), [m.before(), m.before()]);
    assert_eq!(m.counts(), before);
}

/// The Message deleted is the only one Starred, the only one unread, and the newest in Inbox.
#[tokio::test(start_paused = true)]
async fn deleting_one_message_takes_it_out_of_its_threads_other_rows() {
    let m = Mixed::new().await;
    let d = &m.device;
    let gone = &m.messages[3];
    let rest: Vec<_> = m
        .messages
        .iter()
        .map(|m| m.id)
        .filter(|id| *id != gone.id)
        .collect();
    for (messages, flag) in [(rest, Flag::Read), (vec![gone.id], Flag::Starred)] {
        let set = d
            .engine
            .set_flag(d.mailbox, messages, flag, true, None)
            .await;
        assert!(!set.unwrap().message_ids.is_empty());
    }
    let row = m.row_in(m.inbox).unwrap();
    assert!(row.unread && row.starred);

    m.delete(std::slice::from_ref(gone)).await;

    // It was the only one in Archive.
    assert_eq!(
        m.counts(),
        counted(&[("Inbox", 4), ("Sent", 4), ("Trash", 1), ("Work", 4)])
    );
    let row = m.row_in(m.inbox).unwrap();
    assert_eq!(row.sorted_at, m.messages[1].received_at);
    assert_eq!(row.received_at, m.messages[4].received_at);
    assert!(!row.unread && !row.starred);
    let row = m.row_in(m.trash()).unwrap();
    assert_eq!(row.sorted_at, gone.received_at);
    assert_eq!(row.received_at, gone.received_at);
    assert!(row.unread && row.starred);
}

/// One of its Messages was in Trash already, so it stays there.
#[tokio::test(start_paused = true)]
async fn undoing_the_delete_of_a_thread_partly_in_trash_leaves_what_was_there() {
    let m = Mixed::new().await;
    m.go_offline().await;
    let first = m.delete(&m.messages[1..2]).await;
    let deleted = m.delete(&m.messages).await;
    assert_eq!(m.counts(), counted(&[("Trash", 5)]));

    m.undo(deleted).await;
    assert_eq!(m.labels()[0], m.trashed(m.before(), &[1]));
    m.undo(first).await;
    assert_eq!(m.labels()[0], m.before());
    m.go_online().await;
    assert_eq!(m.labels(), [m.before(), m.before()]);
}

/// The reply comes while the delete waits, or after it has synced.
#[tokio::test(start_paused = true)]
async fn a_reply_to_a_deleted_thread_shows_alone_and_the_rest_stay_in_trash() {
    for waiting in [true, false] {
        let m = Mixed::new().await;
        let d = &m.device;
        m.go_offline().await;
        let deleted = m.delete(&m.messages).await;
        if !waiting {
            m.go_online().await;
        }
        let new = reply(d, d.message.thread_id, &[m.inbox]);
        m.go_online().await;

        assert_eq!(m.counts(), counted(&[("Inbox", 1), ("Trash", 5)]));
        let row = m.row_in(m.inbox).unwrap();
        assert_eq!(row.sorted_at, new.received_at);
        assert_eq!(row.people, [new.from.clone(), new.to.clone()].concat());
        let row = m.row_in(m.trash()).unwrap();
        assert_eq!(row.received_at, m.messages[4].received_at);
        let mut labels = m.trashed(m.before(), &[0, 1, 2, 3, 4]);
        labels.push(vec![m.inbox]);
        assert_eq!(m.labels()[0], labels);

        // Undoing the delete brings the rest back beside it.
        m.undo(deleted).await;
        assert_eq!(m.row_in(m.trash()), None);
        assert_eq!(m.row_in(m.inbox).unwrap().message_count, 6);
    }
}

#[tokio::test(start_paused = true)]
async fn an_archive_then_a_delete_are_undone_in_order() {
    for offline in [true, false] {
        let m = Mixed::new().await;
        m.go_offline().await;
        let archived = m.archive().await;
        let deleted = m.delete(&m.messages).await;
        assert_eq!(m.counts(), counted(&[("Trash", 5)]));
        if !offline {
            m.go_online().await;
        }

        m.undo(deleted).await;
        assert_eq!(m.labels()[0], m.archived());
        assert_eq!(m.row_in(m.trash()), None);
        assert!(m.row_in(m.archive).is_some() && m.row_in(m.inbox).is_none());
        m.undo(archived).await;
        assert_eq!(m.labels()[0], m.before());

        m.go_online().await;
        assert_eq!(m.labels(), [m.before(), m.before()]);
    }
}

// Junk

impl Mixed {
    fn junk(&self) -> Uuid {
        self.device
            .server
            .label(self.device.mailbox, LabelRole::Junk)
    }

    /// As the app does, for a Message in the Inbox and Work.
    async fn mark_junk(&self, message: &Message) -> Vec<LabelChange> {
        let mut remove = message.labels.clone();
        remove.push(self.archive);
        self.change(vec![LabelChange {
            message_ids: vec![message.id],
            add: vec![self.junk()],
            remove,
        }])
        .await
    }

    fn view(&self, label_id: Uuid) -> View {
        View {
            mailbox_id: self.device.mailbox,
            label_id,
        }
    }

    /// The Thread's Messages, by ID.
    fn in_thread(&self, thread: Uuid) -> Vec<Uuid> {
        let thread = self.device.store().thread(self.device.mailbox, thread);
        thread.unwrap().into_iter().map(|m| m.id).collect()
    }

    fn thread_of(&self, message: &Message) -> Uuid {
        let store = self.device.store();
        let thread = store.thread_of(self.device.mailbox, message.id);
        thread.unwrap().unwrap()
    }
}

/// Only the server threads, so until then it is one Thread in both Views.
#[tokio::test(start_paused = true)]
async fn junk_marked_offline_changes_its_labels_at_once_and_its_thread_once_online() {
    let m = Mixed::new().await;
    let d = &m.device;
    let (spam, thread) = (&m.messages[1], d.message.thread_id);
    let everything = m.in_thread(thread);
    let before = m.counts();
    m.go_offline().await;

    let marked = m.mark_junk(spam).await;

    let mut labels = m.before();
    labels[1] = vec![m.junk()];
    assert_eq!(m.labels(), [labels.clone(), m.before()]);
    assert_eq!(
        m.counts(),
        counted(&[("Archive", 5), ("Inbox", 5), ("Junk", 5), ("Sent", 5)])
    );
    assert_eq!(m.thread_of(spam), thread);
    let listed = |label| d.store().listed_message(m.view(label), thread).unwrap();
    assert_eq!(listed(m.junk()), Some(spam.id));
    assert_eq!(listed(m.inbox), Some(m.messages[3].id));
    assert_eq!(listed(m.trash()), None);

    m.go_online().await;
    let own = m.thread_of(spam);
    assert_ne!(own, thread);
    assert_eq!(m.in_thread(own), [spam.id]);
    let rest = everything.iter().copied().filter(|id| *id != spam.id);
    assert_eq!(m.in_thread(thread), rest.collect::<Vec<_>>());
    assert_eq!(
        m.counts(),
        counted(&[("Archive", 4), ("Inbox", 4), ("Junk", 1), ("Sent", 4)])
    );

    m.go_offline().await;
    m.undo(marked).await;
    // Its own Thread is in the Views it was in.
    assert_eq!(m.thread_of(spam), own);
    assert_eq!(d.store().thread(d.mailbox, own).unwrap()[0].labels.len(), 2);
    assert_eq!(m.row_in(m.junk()), None);
    m.go_online().await;
    assert_eq!(m.in_thread(thread), everything);
    assert_eq!(m.labels(), [m.before(), m.before()]);
    assert_eq!(m.counts(), before);
    assert!(m.in_thread(own).is_empty());
}

/// Times are whole seconds, so Messages can share one.
#[tokio::test(start_paused = true)]
async fn the_message_that_lists_a_thread_carries_the_label_though_others_came_with_it() {
    let m = Mixed::new().await;
    let d = &m.device;
    let thread = d.message.thread_id;
    let trashed = reply(d, thread, &[m.inbox, m.trash()]);
    let at = trashed.received_at.clone();
    for message in &m.messages {
        d.server.change(d.mailbox, message.id, |message| {
            message.received_at = at.clone();
        });
    }
    d.recorder.idle_after(|| d.engine.sync_now()).await;
    let listed = |label| d.store().listed_message(m.view(label), thread).unwrap();
    // The newest by ID of those that carry it: not those with another, or in Trash.
    assert_eq!(listed(m.inbox), Some(m.messages[3].id));
    assert_eq!(listed(m.trash()), Some(trashed.id));
    assert_eq!(listed(m.junk()), None);

    // As the outbox leaves them, before the server hears.
    m.go_offline().await;
    m.mark_junk(&m.messages[3]).await;

    assert_eq!(listed(m.inbox), Some(m.messages[1].id));
    assert_eq!(listed(m.junk()), Some(m.messages[3].id));
}

/// It happens on another Device, and this one hears of it.
#[tokio::test(start_paused = true)]
async fn a_thread_whose_last_message_leaves_it_is_gone_from_every_view() {
    let d = Device::new().await;
    let [inbox, junk] = [LabelRole::Inbox, LabelRole::Junk].map(|role| View {
        mailbox_id: d.mailbox,
        label_id: d.server.label(d.mailbox, role),
    });
    let (left, own) = (d.message.thread_id, Uuid::now_v7());
    let told = |heard: &Heard| {
        let Heard::Views(views) = heard else {
            return false;
        };
        [inbox, junk].iter().all(|view| views.contains(view))
    };
    let before = d.recorder.count(told);

    d.server.change(d.mailbox, d.message.id, |message| {
        message.thread_id = own;
        message.labels = vec![junk.label_id];
    });
    d.recorder.idle_after(|| d.engine.sync_now()).await;

    let store = d.store();
    assert_eq!(store.thread(d.mailbox, left).unwrap(), []);
    assert!(store.thread_labels(d.mailbox, left).unwrap().is_empty());
    assert_eq!(store.row_count(inbox).unwrap(), 0);
    let rows = store.rows(junk, 0, 10).unwrap();
    assert_eq!(rows.iter().map(|r| r.thread_id).collect::<Vec<_>>(), [own]);
    assert_eq!(d.recorder.count(told), before + 1);
    assert_eq!(store.thread_of(d.mailbox, Uuid::now_v7()).unwrap(), None);
}

// Labels

impl Mixed {
    async fn make(&self, name: &str) -> Uuid {
        let d = &self.device;
        d.engine.create_label(d.mailbox, name.into()).await.unwrap()
    }

    async fn rename(&self, label: Uuid, name: &str) -> Result<(), EngineError> {
        let d = &self.device;
        d.engine.rename_label(d.mailbox, label, name.into()).await
    }

    async fn remove(&self, label: Uuid) {
        let d = &self.device;
        d.engine.delete_label(d.mailbox, label).await.unwrap();
    }

    /// Adds and takes off a Label each, on these of the Messages.
    async fn relabel(&self, places: &[usize], add: &[Uuid], remove: &[Uuid]) -> Vec<LabelChange> {
        self.change(vec![LabelChange {
            message_ids: places.iter().map(|&at| self.messages[at].id).collect(),
            add: add.to_vec(),
            remove: remove.to_vec(),
        }])
        .await
    }

    /// The names of the person's own Labels as the sidebar has them, then as the server does.
    fn names(&self) -> [Vec<String>; 2] {
        let d = &self.device;
        let own = |labels: Vec<Label>| {
            let own = labels.into_iter().filter(|label| label.role.is_none());
            let mut names: Vec<_> = own.map(|label| label.name).collect();
            names.sort_unstable();
            names
        };
        let mut on_server = Vec::new();
        d.server
            .edit(d.mailbox, |mailbox| on_server.clone_from(&mailbox.labels));
        [own(d.store().labels(d.mailbox).unwrap()), own(on_server)]
    }

    fn work(&self) -> Uuid {
        let labels = self.device.store().labels(self.device.mailbox).unwrap();
        labels.iter().find(|label| label.name == "Work").unwrap().id
    }

    fn dropped(&self) -> Vec<(Change, DropReason)> {
        let dropped = self.device.store().dropped_actions().unwrap();
        dropped.into_iter().map(|d| (d.change, d.reason)).collect()
    }
}

#[tokio::test(start_paused = true)]
async fn a_label_made_offline_can_be_applied_renamed_and_deleted_before_any_of_it_is_sent() {
    for deleted in [false, true] {
        let mut m = Mixed::new().await;
        m.go_offline().await;

        let label = m.make(" Trips/ 2026 ").await;
        assert_eq!(m.names()[0], ["Trips/2026", "Work"]);
        m.relabel(&[0, 1], &[label], &[]).await;
        assert_eq!(m.row_in(label).unwrap().message_count, 5);
        let mut labels = m.before();
        for labels in &mut labels[..2] {
            labels.push(label);
            labels.sort_unstable();
        }
        assert_eq!(m.labels(), [labels.clone(), m.before()]);
        m.rename(label, "Holidays").await.unwrap();
        assert_eq!(m.names()[0], ["Holidays", "Work"]);
        assert_eq!(m.names()[1], ["Work"]);
        if deleted {
            m.remove(label).await;
            labels = m.before();
            assert_eq!(m.names()[0], ["Work"]);
            assert_eq!(m.row_in(label), None);
        }
        assert_eq!(m.labels()[0], labels);

        // All of it is in the store.
        m.device.relaunch().await;
        assert_eq!(m.labels()[0], labels);
        m.device
            .recorder
            .failure_after(|| m.device.engine.start())
            .await;
        m.go_online().await;

        let d = &m.device;
        assert_eq!(m.labels(), [labels.clone(), labels], "{deleted}");
        let [shown, on_server] = m.names();
        assert_eq!(shown, on_server);
        assert_eq!(shown.contains(&"Holidays".to_owned()), !deleted);
        assert_eq!(d.server.acted(d.mailbox).len(), if deleted { 4 } else { 3 });
        assert!(m.dropped().is_empty());
    }
}

/// The mail put on it here gets the other's Label instead, and the person is told.
#[tokio::test(start_paused = true)]
async fn a_label_whose_name_another_device_took_meanwhile_gives_way_to_that_one() {
    let m = Mixed::new().await;
    let d = &m.device;
    m.go_offline().await;
    let ours = m.make("TRIPS").await;
    let done = m.relabel(&[0, 2], &[ours], &[]).await;
    let theirs = d.server.add_label(d.mailbox, "Trips");

    m.go_online().await;

    assert_eq!(m.names(), [["Trips", "Work"], ["Trips", "Work"]]);
    let mut labels = m.before();
    for at in [0, 2] {
        labels[at].push(theirs);
        labels[at].sort_unstable();
    }
    assert_eq!(m.labels(), [labels.clone(), labels]);
    let dropped = m.dropped();
    let [(Change::CreateLabel { name, .. }, DropReason::Rejected(why))] = &dropped[..] else {
        panic!("{dropped:?}")
    };
    assert_eq!(name, "TRIPS");
    assert_eq!(why.name(), Some("label-name-taken"));
    assert_eq!(why.label_id, Some(theirs));
    assert_eq!(d.recorder.count(|heard| *heard == Heard::Dropped), 1);

    // An undo from before still names the one made here.
    m.undo(done).await;
    assert_eq!(m.labels()[0], m.before());
}

#[tokio::test(start_paused = true)]
async fn a_taken_name_that_was_given_up_since_is_no_news() {
    for deleted in [false, true] {
        let m = Mixed::new().await;
        let d = &m.device;
        m.go_offline().await;
        let label = m.make("Trips").await;
        m.relabel(&[0], &[label], &[]).await;
        m.rename(label, "Holidays").await.unwrap();
        m.rename(label, "Journeys").await.unwrap();
        if deleted {
            m.remove(label).await;
        }
        for taken in ["Trips", "Trips 2", "Holidays"] {
            d.server.add_label(d.mailbox, taken);
        }

        m.go_online().await;

        assert_eq!(m.dropped(), []);
        let [shown, on_server] = m.names();
        assert_eq!(shown, on_server);
        assert_eq!(shown.contains(&"Journeys".to_owned()), !deleted);
        let mut labels = m.before();
        if !deleted {
            labels[0].push(label);
            labels[0].sort_unstable();
        }
        assert_eq!(m.labels(), [labels.clone(), labels]);
    }
}

/// As when a System label has the name, which mail must not be moved to by accident.
#[tokio::test(start_paused = true)]
async fn what_names_a_label_that_cant_be_made_is_given_up_and_told_of_with_it() {
    for too_old in [false, true] {
        let m = Mixed::new().await;
        let d = &m.device;
        m.go_offline().await;
        let label = m.make("Trips").await;
        m.relabel(&[0], &[label], &[]).await;
        m.relabel(&[1], &[label], &[]).await;
        let kept = m.make("Kept").await;
        if too_old {
            d.clock
                .sleep_through(Duration::from_secs(91 * 24 * 60 * 60));
        } else {
            d.server.reject_next("label-name-taken");
        }

        m.go_online().await;

        let dropped = d.store().dropped_actions().unwrap();
        let named: Vec<_> = dropped
            .iter()
            .map(|dropped| {
                let labels = dropped.labels.iter().map(|label| label.name.as_str());
                (labels.collect::<Vec<_>>(), dropped.subject.is_some())
            })
            .collect();
        let told = [
            (vec![], false),
            (vec!["Trips"], true),
            (vec!["Trips"], true),
        ];
        assert_eq!(named[..3], told);
        assert_eq!(dropped.len(), if too_old { 4 } else { 3 });
        assert_eq!(m.row_in(kept), None);
        assert_eq!(m.labels(), [m.before(), m.before()]);
        let [shown, on_server] = m.names();
        assert_eq!(shown, on_server);
        assert!(!shown.contains(&"Trips".to_owned()));
    }
}

#[tokio::test(start_paused = true)]
async fn a_name_that_wont_do_is_refused_and_nothing_is_queued() {
    let m = Mixed::new().await;
    let d = &m.device;
    m.go_offline().await;
    let clients = m.make("Work/Clients").await;
    let home = m.make("Émile").await;
    let queued = d.store().unsent_actions().unwrap();
    let taken = |name: &str| LabelRefusal::Taken { name: name.into() };
    let long = "é".repeat(256);

    for (name, refusal) in [
        ("", LabelRefusal::Empty),
        (" / // ", LabelRefusal::Empty),
        (&long, LabelRefusal::TooLong),
        (" wORK ", taken("Work")),
        ("/work//clients/", taken("Work/Clients")),
        ("éMILE", taken("Émile")),
        ("E\u{301}mile", taken("Émile")),
        ("inbox", taken("Inbox")),
    ] {
        let refused = Err(EngineError::LabelRefused(refusal.clone()));
        let made = d.engine.create_label(d.mailbox, name.into()).await;
        assert_eq!(made.map(drop), refused, "{name}");
        assert_eq!(
            d.store().label_refusal(d.mailbox, name, None).unwrap(),
            Some(refusal),
            "{name}"
        );
        // It may have the name of one that moves with it, which gives that up.
        if name != " wORK " && name != "/work//clients/" {
            assert_eq!(m.rename(m.work(), name).await, refused, "{name}");
        }
    }
    let system = Err(EngineError::LabelRefused(LabelRefusal::System));
    assert_eq!(m.rename(m.inbox, "Post").await, system);
    assert_eq!(d.engine.delete_label(d.mailbox, m.inbox).await, system);
    // Its own name is not another's.
    assert_eq!(m.rename(home, "Émile").await, Ok(()));
    assert_eq!(d.store().unsent_actions().unwrap(), queued);
    assert_eq!(m.rename(home, "ÉMILE").await, Ok(()));

    // A child's name is refused as its parent's would be.
    m.make("Job/clients").await;
    let refused = EngineError::LabelRefused(taken("Job/clients"));
    assert_eq!(m.rename(m.work(), "Job").await, Err(refused));
    let long = "é".repeat(250);
    let refused = EngineError::LabelRefused(LabelRefusal::TooLong);
    assert_eq!(m.rename(m.work(), &long).await, Err(refused));
    let names = m.names()[0].clone();
    assert!(names.contains(&"Work".to_owned()) && names.contains(&"Work/Clients".to_owned()));
    m.remove(clients).await;
    m.go_online().await;
    assert!(m.dropped().is_empty());
}

/// To a new place, to under itself, and up into the place of one that was only in its name. The
/// server refuses a name that is taken when its turn comes, so the order matters.
#[tokio::test(start_paused = true)]
async fn renaming_a_label_takes_those_nested_under_it_along() {
    for (made, renamed, to, names) in [
        (
            &["Work/A", "Work/A/B", "Workshop"][..],
            "Work",
            "Job/Now",
            &["Job/Now", "Job/Now/A", "Job/Now/A/B", "Workshop"][..],
        ),
        (
            &["Work/B", "Work/A/B"],
            "Work",
            "work/A",
            &["work/A", "work/A/A/B", "work/A/B"],
        ),
        (
            &["Up/In", "Up/In/In", "Up/In/In/In"],
            "Up/In",
            "Up",
            &["Up", "Up/In", "Up/In/In", "Work"],
        ),
        (&["Work/A"], "Work", "WORK", &["WORK", "WORK/A"]),
    ] {
        let m = Mixed::new().await;
        m.go_offline().await;
        let mut label = m.work();
        for name in made {
            let made = m.make(name).await;
            if *name == renamed {
                label = made;
            }
        }

        m.rename(label, to).await.unwrap();

        assert_eq!(m.names()[0], names);
        m.go_online().await;
        assert_eq!(m.names(), [names, names]);
        assert!(m.dropped().is_empty());
    }
}

#[tokio::test(start_paused = true)]
async fn a_message_that_loses_its_last_label_shows_in_the_inbox_before_and_after_a_sync() {
    let m = Mixed::new().await;
    let d = &m.device;
    let (work, sent) = (m.work(), m.messages[2].labels[0]);
    m.relabel(&[1], &[], &[m.inbox]).await;
    m.relabel(&[4], &[m.trash(), work], &[sent]).await;
    m.go_online().await;
    let before = m.labels()[1].clone();
    assert_eq!(before[1], [work]);
    assert_eq!(before[4], sorted(vec![m.trash(), work]));
    m.go_offline().await;

    let done = m.relabel(&[1], &[], &[work]).await;
    let swapped = LabelChange {
        message_ids: vec![m.messages[1].id],
        add: vec![m.inbox],
        remove: vec![work],
    };
    assert_eq!(done, [swapped]);
    assert_eq!(m.labels()[0][1], [m.inbox]);
    m.undo(done).await;
    assert_eq!(m.labels()[0], before);

    // Its View goes, and nothing else does.
    m.make("Work/Clients").await;
    m.remove(work).await;
    let mut left = before;
    left[1] = vec![m.inbox];
    left[4] = vec![m.trash()];
    assert_eq!(m.labels()[0], left);
    assert_eq!(m.row_in(work), None);
    assert_eq!(m.names()[0], ["Work/Clients"]);
    m.go_online().await;
    assert_eq!(m.labels(), [left.clone(), left.clone()]);

    // It comes out of Trash to the Inbox, though the app names only Trash.
    m.go_offline().await;
    let done = m.relabel(&[4], &[], &[m.trash()]).await;
    left[4] = vec![m.inbox];
    assert_eq!(m.labels()[0], left);
    m.go_online().await;
    assert_eq!(m.labels(), [left.clone(), left.clone()]);
    m.undo(done).await;
    assert_eq!(m.labels()[0][4], [m.trash()]);
    assert!(m.dropped().is_empty());
    assert_eq!(
        d.store()
            .thread(d.mailbox, d.message.thread_id)
            .unwrap()
            .len(),
        5
    );
}

/// This Device takes one off while it is offline, or takes the Message out of Trash or Junk. The
/// other has taken the last one off, or deleted it.
#[tokio::test(start_paused = true)]
async fn a_message_two_devices_each_take_a_label_off_ends_in_the_inbox() {
    for deleted in [false, true] {
        for from in ["another", "trash", "junk"] {
            let m = Mixed::new().await;
            let d = &m.device;
            let work = m.work();
            let other = match from {
                "trash" => m.trash(),
                "junk" => m.junk(),
                _ => d.server.add_label(d.mailbox, "Home"),
            };
            d.recorder.idle_after(|| d.engine.sync_now()).await;
            m.relabel(&[1], &[], &[m.inbox]).await;
            // An undo puts Work back only where the change took it off.
            let lost: &[Uuid] = if from == "junk" { &[work] } else { &[] };
            let done = m.relabel(&[1], &[other], lost).await;
            m.go_online().await;
            m.go_offline().await;

            m.undo(done).await;
            let labels = d.store();
            let thread = m.thread_of(&m.messages[1]);
            let shown = || {
                let thread = labels.thread(d.mailbox, thread).unwrap();
                let message = thread.into_iter().find(|t| t.id == m.messages[1].id);
                message.unwrap().labels
            };
            assert_eq!(shown(), [work], "{from}");
            if deleted {
                d.server.delete_label(d.mailbox, work);
            } else {
                d.server.change(d.mailbox, m.messages[1].id, |message| {
                    message.labels.retain(|label| *label != work);
                });
            }
            // This Device hears of that before the server hears of its own.
            d.server.set_offline(false);
            d.server
                .fail_next(to("/actions"), Ok(problem(500, "broken", None)));
            d.recorder.failure_after(|| d.engine.sync_now()).await;
            let expected = if from == "junk" && !deleted {
                work
            } else {
                m.inbox
            };
            assert_eq!(shown(), [expected], "{from} {deleted}");

            m.go_online().await;
            let on_server = d.server.labels(d.mailbox, m.messages[1].id);
            assert_eq!(on_server, [expected], "{from} {deleted}");
        }
    }
}

/// The restore undid the Label's making, and another Device took the name before this one was back.
#[tokio::test(start_paused = true)]
async fn a_label_made_before_a_restore_is_made_again_or_gives_way() {
    for taken in [false, true] {
        let m = Mixed::new().await;
        let d = &m.device;
        d.server.fail_next(to("/changes"), offline());
        let failures = d.recorder.failures();
        let label = m.make("Trips").await;
        m.relabel(&[0], &[label], &[]).await;
        d.recorder.until(|| d.recorder.failures() > failures).await;
        d.server.restore();
        d.server.edit(d.mailbox, |mailbox| {
            mailbox.acted.clear();
            mailbox.labels.retain(|l| l.id != label);
            for message in &mut mailbox.messages {
                message.labels.retain(|l| *l != label);
            }
        });
        let trips = if taken {
            d.server.add_label(d.mailbox, "Trips")
        } else {
            label
        };
        d.engine.refresh_mailboxes();
        m.go_online().await;

        let mut labels = m.before();
        labels[0].push(trips);
        labels[0].sort_unstable();
        assert_eq!(m.labels(), [labels.clone(), labels], "{taken}");
        assert_eq!(m.names(), [["Trips", "Work"], ["Trips", "Work"]]);
        assert_eq!(m.dropped().len(), usize::from(taken));
    }
}

/// The server refuses it, so the Label is back, on the mail it was on.
#[tokio::test(start_paused = true)]
async fn a_rename_or_a_delete_the_server_refuses_is_undone_and_told() {
    let m = Mixed::new().await;
    let d = &m.device;
    let work = m.work();
    m.relabel(&[1], &[], &[m.inbox]).await;
    m.go_online().await;
    let before = m.labels()[0].clone();
    m.go_offline().await;
    d.server.add_label(d.mailbox, "Jobs");
    m.rename(work, "jobs").await.unwrap();
    assert_eq!(m.names()[0], ["jobs"]);
    m.go_online().await;
    assert_eq!(m.names(), [["Jobs", "Work"], ["Jobs", "Work"]]);

    m.go_offline().await;
    m.remove(work).await;
    assert_eq!(m.row_in(work), None);
    d.server.reject_next("system-label");
    m.go_online().await;

    assert_eq!(m.names()[0], ["Jobs", "Work"]);
    assert_eq!(m.labels()[0], before);
    assert!(m.row_in(work).is_some());
    let dropped = d.store().dropped_actions().unwrap();
    let names = dropped.iter().map(|dropped| dropped.labels[0].name.clone());
    assert_eq!(names.collect::<Vec<_>>(), ["Work", "Work"]);
}

/// All of it before the server hears any: the undo still names the Label.
#[tokio::test(start_paused = true)]
async fn undoing_junk_after_its_label_was_deleted_here_shows_it_in_the_inbox() {
    let m = Mixed::new().await;
    let work = m.work();
    m.relabel(&[1], &[], &[m.inbox]).await;
    m.go_online().await;
    m.go_offline().await;
    let marked = m.relabel(&[1], &[m.junk()], &[m.inbox, work]).await;
    m.remove(work).await;

    m.undo(marked).await;

    assert_eq!(m.labels()[0][1], [m.inbox]);
    m.go_online().await;
    assert_eq!(m.labels()[0][1], [m.inbox]);
    assert_eq!(m.labels()[1][1], [m.inbox]);
}

/// The name it is given at last is one that a Label here gives up first, so it can't be made under
/// that. The mail keeps the Label it was given, and nobody else's.
#[tokio::test(start_paused = true)]
async fn a_label_renamed_to_a_name_given_up_here_keeps_its_mail_though_its_first_was_taken() {
    for (deleted, on_mail) in [(true, true), (false, true), (true, false), (false, false)] {
        let m = Mixed::new().await;
        let d = &m.device;
        let home = d.server.add_label(d.mailbox, "Home");
        d.recorder.idle_after(|| d.engine.sync_now()).await;
        m.go_offline().await;
        let ours = m.make("Trips").await;
        if on_mail {
            m.relabel(&[0], &[ours], &[m.inbox]).await;
        }
        if deleted {
            m.remove(home).await;
        } else {
            m.rename(home, "Old home").await.unwrap();
        }
        m.rename(ours, "Home").await.unwrap();
        let shown = m.labels()[0].clone();
        assert_eq!(shown[0].contains(&ours), on_mail);
        d.server.add_label(d.mailbox, "Trips");

        m.go_online().await;

        assert_eq!(m.labels(), [shown.clone(), shown], "{deleted}");
        let old: &[&str] = if deleted { &[] } else { &["Old home"] };
        let names = [&["Home"], old, &["Trips", "Work"]].concat();
        assert_eq!(m.names(), [names.clone(), names]);
        assert_eq!(m.dropped(), []);
    }
}

/// While it waited, the mail lost its only other Label and got it back.
#[tokio::test(start_paused = true)]
async fn mail_a_deleted_label_was_on_isnt_left_in_the_inbox_when_its_name_was_taken() {
    let m = Mixed::new().await;
    let d = &m.device;
    let work = m.work();
    m.relabel(&[1], &[], &[m.inbox]).await;
    m.go_online().await;
    m.go_offline().await;
    let trips = m.make("Trips").await;
    m.relabel(&[1], &[trips], &[]).await;
    m.relabel(&[1], &[], &[work]).await;
    m.relabel(&[1], &[work], &[]).await;
    m.remove(trips).await;
    assert_eq!(m.labels()[0][1], [work]);
    d.server.add_label(d.mailbox, "Trips");

    m.go_online().await;

    assert_eq!(m.labels().map(|labels| labels[1].clone()), [[work], [work]]);
    assert_eq!(m.dropped(), []);
}

/// One was there before, and one was made here since. The other Device's own stay where they are.
#[tokio::test(start_paused = true)]
async fn what_was_nested_under_a_label_whose_name_was_taken_still_moves_with_it() {
    let m = Mixed::new().await;
    let d = &m.device;
    d.server.add_label(d.mailbox, "Trips/Before");
    d.recorder.idle_after(|| d.engine.sync_now()).await;
    m.go_offline().await;
    let trips = m.make("Trips").await;
    m.make("Trips/Since").await;
    m.rename(trips, "Holidays").await.unwrap();
    m.rename(trips, "Journeys").await.unwrap();
    let mut names = m.names()[0].clone();
    for name in ["Trips", "Trips/Theirs", "Holidays"] {
        d.server.add_label(d.mailbox, name);
        names.push(name.into());
    }
    names.sort_unstable();

    m.go_online().await;

    assert_eq!(m.names(), [names.clone(), names]);
    assert_eq!(m.dropped(), []);
}

#[tokio::test(start_paused = true)]
async fn a_rename_moves_all_that_is_nested_or_nothing() {
    let m = Mixed::new().await;
    let d = &m.device;
    m.make("Work/A").await;
    m.make("Work/B").await;
    m.go_online().await;
    m.go_offline().await;
    m.rename(m.work(), "Jobs").await.unwrap();
    assert_eq!(m.names()[0], ["Jobs", "Jobs/A", "Jobs/B"]);
    d.server.add_label(d.mailbox, "jobs/b");

    m.go_online().await;

    let names = ["Work", "Work/A", "Work/B", "jobs/b"];
    assert_eq!(m.names(), [names, names]);
    assert_eq!(m.dropped().len(), 1);
}

/// The server has answered, but the other Device's Label hasn't come yet.
#[tokio::test(start_paused = true)]
async fn a_label_that_gave_way_can_be_changed_and_undone_at_once_by_its_old_id() {
    for change in ["undo", "rename", "delete"] {
        let m = Mixed::new().await;
        let d = &m.device;
        m.go_offline().await;
        let ours = m.make("Trips").await;
        let done = m.relabel(&[0], &[ours], &[]).await;
        let theirs = d.server.add_label(d.mailbox, "TRIPS");
        d.server.set_offline(false);
        d.server.fail_next(to("/changes"), offline());
        d.recorder.failure_after(|| d.engine.sync_now()).await;
        assert!(m.labels()[0][0].contains(&theirs), "{change}");

        match change {
            "undo" => assert_eq!(m.undo(done).await.len(), 1),
            "rename" => m.rename(ours, "Journeys").await.unwrap(),
            _ => m.remove(ours).await,
        }

        let renamed = change == "rename";
        let has = |labels: &[Vec<Vec<Uuid>>; 2]| [0, 1].map(|at| labels[at][0].contains(&theirs));
        assert_eq!(has(&m.labels())[0], renamed, "{change}");
        m.go_online().await;
        assert_eq!(has(&m.labels()), [renamed, renamed], "{change}");
        let names: &[&str] = match change {
            "undo" => &["TRIPS", "Work"],
            "rename" => &["Journeys", "Work"],
            _ => &["Work"],
        };
        assert_eq!(m.names(), [names, names]);
    }
}

#[tokio::test(start_paused = true)]
async fn changing_a_label_that_has_gone_says_so() {
    let m = Mixed::new().await;
    let d = &m.device;
    let work = m.work();
    d.server.delete_label(d.mailbox, work);
    d.recorder.idle_after(|| d.engine.sync_now()).await;

    let gone = Err(EngineError::LabelRefused(LabelRefusal::Gone));
    assert_eq!(m.rename(work, "Jobs").await, gone);
    assert_eq!(d.engine.delete_label(d.mailbox, work).await, gone);
    let refusal = d.store().label_refusal(d.mailbox, "Jobs", Some(work));
    assert_eq!(refusal.unwrap(), Some(LabelRefusal::Gone));
    assert!(d.outbox_is_empty());
}

/// The Message comes on the first page, as the server left it after both changes. The rest hasn't
/// come, so they still wait. The first made again would take its last Label off, and the second
/// would leave it in the Inbox too.
#[tokio::test(start_paused = true)]
async fn a_change_the_message_already_has_isnt_made_again_over_it() {
    let m = Mixed::new().await;
    let d = &m.device;
    let work = m.work();
    let home = d.server.add_label(d.mailbox, "Home");
    m.relabel(&[1], &[home], &[m.inbox]).await;
    m.go_online().await;
    m.go_offline().await;
    m.relabel(&[1], &[], &[work]).await;
    m.relabel(&[1], &[work], &[home]).await;
    d.server.set_offline(false);
    d.server.fail_next(to("/changes"), offline());
    d.recorder.failure_after(|| d.engine.sync_now()).await;
    // It comes on a page after the Message, and that one fails.
    let (from, labels) = ("ada@example.org", [m.inbox]);
    d.server.deliver(d.mailbox, "Later", from, &labels);
    d.server.page_size(1);
    let next_page = |request: &Request| {
        to("/changes")(request) && request.query.iter().any(|(name, _)| *name == "cursor")
    };
    d.server.fail_next(next_page, offline());
    d.recorder.failure_after(|| d.engine.sync_now()).await;

    assert!(!d.outbox_is_empty());
    assert_eq!(m.labels().map(|labels| labels[1].clone()), [[work], [work]]);
    assert_eq!(m.relabel(&[1], &[work], &[]).await, []);
    m.go_online().await;
    assert_eq!(m.labels().map(|labels| labels[1].clone()), [[work], [work]]);
}

/// It answers with the results it has, so nothing it applied waits as if it hadn't been.
#[tokio::test(start_paused = true)]
async fn a_batch_the_server_fails_part_way_keeps_the_results_it_has() {
    let m = Mixed::new().await;
    let d = &m.device;
    m.go_offline().await;
    let (starred, read) = (Flag::Starred, Flag::Read);
    d.set(starred, true).await;
    d.set(read, true).await;
    d.server.fail_after(1);
    let failures = d.recorder.failures();

    m.go_online().await;

    assert_eq!(d.recorder.failures(), failures);

    assert_eq!(d.on_server(), [starred, read]);
    let applied = d.server.acted(d.mailbox);
    assert_eq!(applied.len(), 2, "each once");
}

/// The name to spare is one that nothing is nested under, so far as the Device knows. What another
/// has nested under it all the same isn't this Label's, and stays where it is.
#[tokio::test(start_paused = true)]
async fn a_label_made_under_a_name_to_spare_takes_nothing_of_anothers_along() {
    for (known, refused) in [(true, false), (true, true), (false, false), (false, true)] {
        let m = Mixed::new().await;
        let d = &m.device;
        let private = || d.server.add_label(d.mailbox, "Trips 2/Private");
        if known {
            private();
            d.recorder.idle_after(|| d.engine.sync_now()).await;
        }
        m.go_offline().await;
        let trips = m.make("Trips").await;
        m.rename(trips, "Holidays").await.unwrap();
        if !known {
            private();
        }
        d.server.add_label(d.mailbox, "Trips");
        if refused {
            d.server.add_label(d.mailbox, "Holidays");
        }

        m.go_online().await;

        let mut names = vec!["Holidays", "Trips", "Trips 2/Private", "Work"];
        if refused {
            names.insert(2, if known { "Trips 3" } else { "Trips 2" });
            names.sort_unstable();
        }
        assert_eq!(m.names(), [names.clone(), names], "{known} {refused}");
        assert_eq!(m.dropped().len(), usize::from(refused));
    }
}

/// The first new name is taken too, so the second rename finds the Label under the name to spare.
/// The person asks for that one at first, or once the Label has been refused.
#[tokio::test(start_paused = true)]
async fn each_later_rename_takes_along_only_what_was_nested_here() {
    for afterwards in [false, true] {
        let m = Mixed::new().await;
        let d = &m.device;
        m.go_offline().await;
        let trips = m.make("Trips").await;
        m.make("Trips/Clients").await;
        m.rename(trips, "Holidays").await.unwrap();
        for name in ["Trips", "Trips 2/Private", "Holidays"] {
            d.server.add_label(d.mailbox, name);
        }
        if afterwards {
            let made_again = |request: &Request| {
                let body = String::from_utf8_lossy(request.body.as_deref().unwrap_or_default());
                to("/actions")(request) && body.contains("Trips 2")
            };
            d.server.set_offline(false);
            d.server.fail_next(made_again, offline());
            d.recorder.failure_after(|| d.engine.sync_now()).await;
            m.go_offline().await;
        }
        m.rename(trips, "Journeys").await.unwrap();

        m.go_online().await;

        let names = [
            "Holidays",
            "Journeys",
            "Journeys/Clients",
            "Trips",
            "Trips 2/Private",
            "Work",
        ];
        assert_eq!(m.names(), [names, names], "{afterwards}");
        assert_eq!(m.dropped(), []);
    }
}

/// Its own name no longer matters, but what is nested under it was shown under the new one.
#[tokio::test(start_paused = true)]
async fn a_refused_rename_of_a_label_deleted_since_is_told_if_others_were_to_move_with_it() {
    for nested in [false, true] {
        let m = Mixed::new().await;
        let d = &m.device;
        let work = m.work();
        if nested {
            d.server.add_label(d.mailbox, "Work/Clients");
            d.recorder.idle_after(|| d.engine.sync_now()).await;
        }
        m.go_offline().await;
        m.rename(work, "Jobs").await.unwrap();
        m.remove(work).await;
        d.server.add_label(d.mailbox, "Jobs");

        m.go_online().await;

        let names: &[&str] = if nested {
            &["Jobs", "Work/Clients"]
        } else {
            &["Jobs"]
        };
        assert_eq!(m.names(), [names, names]);
        assert_eq!(m.dropped().len(), usize::from(nested));
    }
}

/// The name was free here, as the first Label had been renamed. That was refused, so the server
/// still has it by the old name until it is deleted. The second mustn't give way to it.
#[tokio::test(start_paused = true)]
async fn a_label_never_gives_way_to_one_that_is_giving_its_name_up() {
    for deleted in [false, true] {
        let m = Mixed::new().await;
        let d = &m.device;
        m.go_offline().await;
        let first = m.make("Trips").await;
        m.rename(first, "Holidays").await.unwrap();
        let second = m.make("Trips").await;
        m.relabel(&[0], &[second], &[m.inbox]).await;
        if deleted {
            m.remove(first).await;
        } else {
            m.rename(first, "Journeys").await.unwrap();
        }
        let shown = m.labels()[0].clone();
        assert_eq!(shown[0], [second]);
        d.server.add_label(d.mailbox, "Holidays");

        m.go_online().await;

        assert_eq!(m.labels(), [shown.clone(), shown], "{deleted}");
        let first: &[&str] = if deleted { &[] } else { &["Journeys"] };
        let names = [&["Holidays"], first, &["Trips", "Work"]].concat();
        assert_eq!(m.names(), [names.clone(), names]);
        assert_eq!(m.dropped(), []);
    }
}

/// What each step is done to, by the name it was first given here or had on the server.
enum Step {
    Make(&'static str, &'static str),
    /// Puts it on the first Message, in place of the Inbox.
    Mail(&'static str),
    /// Puts the second on the first Message in place of the first.
    Move(&'static str, &'static str),
    Rename(&'static str, &'static str),
}

/// Renames of what a Label is under, of what is under it, and of what has its name, some of which
/// the server refuses. Each Label ends with the name it was last given here, and so on its mail.
#[tokio::test(start_paused = true)]
async fn each_label_ends_with_the_name_it_was_last_given_whatever_was_refused_on_the_way() {
    use Step::{Mail, Make, Move, Rename};
    let of_the_parent = [
        Rename("Work", "Jobs"),
        Make("new", "Work/New"),
        Mail("new"),
        Rename("Work", "Plans"),
    ];
    let of_the_parent_after = [
        Rename("Work", "Jobs"),
        Make("new", "Jobs/New"),
        Mail("new"),
        Rename("Work", "Plans"),
    ];
    let of_the_holder = [
        Make("new", "Trips"),
        Make("under", "Trips/x"),
        Mail("under"),
        Rename("Foo", "Bar"),
    ];
    let of_both = [
        Rename("Work/A", "X"),
        Make("new", "Work/A"),
        Mail("new"),
        Rename("Work", "Jobs"),
        Rename("Work/A", "Y"),
    ];
    let of_the_holders_parent = [
        Rename("Work", "Jobs"),
        Make("new", "Work/A"),
        Mail("new"),
        Rename("Work", "Plans"),
    ];
    // Told of, as the first Label keeps the name. The mail of the two isn't mixed.
    let of_the_holder_alone = [
        Mail("Work"),
        Rename("Work", "Jobs"),
        Make("new", "Work"),
        Move("Work", "new"),
    ];
    type Sequence<'a> = (&'a str, &'a [&'a str], &'a [Step], &'a [&'a str]);
    let sequences: [Sequence; 6] = [
        (
            "D",
            &["Jobs"],
            &of_the_holder_alone,
            &["Jobs", "Work", "Work 2"],
        ),
        (
            "A",
            &["Jobs"],
            &of_the_parent,
            &["Jobs", "Plans", "Work/New"],
        ),
        (
            "A after",
            &["Jobs"],
            &of_the_parent_after,
            &["Jobs", "Plans", "Plans/New"],
        ),
        (
            "A2",
            &[],
            &of_the_holder,
            &["Bar", "Trips", "Trips/x", "Work"],
        ),
        ("B", &["X"], &of_both, &["Jobs", "Jobs/A", "X", "Y"]),
        (
            "C",
            &["Jobs"],
            &of_the_holders_parent,
            &["Jobs", "Plans", "Plans/A", "Work/A"],
        ),
    ];
    let mut wrong = Vec::new();
    for (sequence, theirs, steps, names) in sequences {
        let m = Mixed::new().await;
        let d = &m.device;
        let mut labels = HashMap::from([("Work", m.work())]);
        for there in match sequence {
            "A2" => &["Foo"][..],
            "B" | "C" => &["Work/A"],
            _ => &[],
        } {
            labels.insert(there, d.server.add_label(d.mailbox, there));
        }
        d.recorder.idle_after(|| d.engine.sync_now()).await;
        m.go_offline().await;
        for step in steps {
            match *step {
                Make(label, name) => drop(labels.insert(label, m.make(name).await)),
                Mail(label) => drop(m.relabel(&[0], &[labels[label]], &[m.inbox]).await),
                Move(from, to) => {
                    drop(m.relabel(&[0], &[labels[to]], &[labels[from]]).await);
                }
                Rename(label, name) => m.rename(labels[label], name).await.unwrap(),
            }
        }
        let (shown, told) = match sequence {
            "D" => (vec!["Work 2".to_owned()], 2),
            _ => (m.on_mail(), 0),
        };
        for name in theirs {
            d.server.add_label(d.mailbox, name);
        }
        if sequence == "A2" {
            d.server.rename_label(d.mailbox, labels["Foo"], "Trips");
        }

        m.go_online().await;

        let now = (m.names(), m.on_mail(), m.dropped().len());
        let names: Vec<_> = names.iter().map(|&name| name.to_owned()).collect();
        let right = ([names.clone(), names], shown, told);
        if now != right {
            wrong.push(format!("{sequence}:\n  left  {now:?}\n  right {right:?}"));
        }
    }
    assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
}

impl Mixed {
    /// The names of the first Message's Labels, as the Device shows them.
    fn on_mail(&self) -> Vec<String> {
        let d = &self.device;
        let labels = d.store().labels(d.mailbox).unwrap();
        let on_mail = &self.labels()[0][0];
        let on_mail = labels.into_iter().filter(|l| on_mail.contains(&l.id));
        on_mail.map(|label| label.name).collect()
    }
}

/// The list of them wouldn't fit in a request, and to leave some out would split them up.
#[tokio::test(start_paused = true)]
async fn a_label_with_more_nested_than_a_request_holds_cant_be_renamed() {
    let m = Mixed::new().await;
    let d = &m.device;
    let far = "x".repeat(200);
    for n in 0..240 {
        d.server.add_label(d.mailbox, &format!("Work/{n}/{far}"));
    }
    d.recorder.idle_after(|| d.engine.sync_now()).await;

    let refused = Err(EngineError::LabelRefused(LabelRefusal::TooManyNested));
    assert_eq!(m.rename(m.work(), "Jobs").await, refused);
    let refusal = d.store().label_refusal(d.mailbox, "Jobs", Some(m.work()));
    assert_eq!(refusal.unwrap(), Some(LabelRefusal::TooManyNested));
    assert!(d.outbox_is_empty());

    // One Action of the most that fits is taken by the server.
    for label in d.store().labels(d.mailbox).unwrap() {
        if label.name.starts_with("Work/1") {
            d.server.delete_label(d.mailbox, label.id);
        }
    }
    d.recorder.idle_after(|| d.engine.sync_now()).await;
    m.rename(m.work(), "Jobs").await.unwrap();
    m.go_online().await;
    let [here, there] = m.names();
    assert_eq!(here, there);
    assert!(here.iter().all(|name| name.starts_with("Jobs")));
}

/// The other Device's came while this one's still waited, so the person saw both.
#[tokio::test(start_paused = true)]
async fn a_label_renamed_once_both_were_here_doesnt_take_the_others_place() {
    let m = Mixed::new().await;
    let d = &m.device;
    m.go_offline().await;
    let ours = m.make("Trips").await;
    m.relabel(&[0], &[ours], &[m.inbox]).await;
    let theirs = d.server.add_label(d.mailbox, "Trips");
    d.server.set_offline(false);
    d.server
        .fail_next(to("/actions"), Ok(problem(500, "broken", None)));
    d.recorder.failure_after(|| d.engine.sync_now()).await;
    m.go_offline().await;
    m.rename(theirs, "Theirs").await.unwrap();

    m.go_online().await;

    assert_eq!(m.names(), [["Theirs", "Trips", "Work"]; 2]);
    assert_eq!(m.labels().map(|labels| labels[0].clone()), [[ours], [ours]]);
    assert_eq!(m.dropped(), []);
}

/// The other Device's came while this one's still waited, and the person moved mail from it.
#[tokio::test(start_paused = true)]
async fn mail_moved_between_two_labels_of_one_name_keeps_the_one_it_was_moved_to() {
    let m = Mixed::new().await;
    let d = &m.device;
    m.go_offline().await;
    let ours = m.make("Trips").await;
    let theirs = d.server.add_label(d.mailbox, "Trips");
    d.server.edit(d.mailbox, |mailbox| {
        let version = mailbox.bump();
        let mut messages = mailbox.messages.iter_mut();
        let message = messages.find(|x| x.id == m.messages[0].id).unwrap();
        (message.version, message.labels) = (version, vec![theirs]);
    });
    d.server.set_offline(false);
    d.server
        .fail_next(to("/actions"), Ok(problem(500, "broken", None)));
    d.recorder.failure_after(|| d.engine.sync_now()).await;
    m.go_offline().await;
    assert_eq!(m.labels()[0][0], [theirs]);
    m.relabel(&[0], &[ours], &[theirs]).await;

    m.go_online().await;

    assert_eq!(m.labels().map(|labels| labels[0].clone()), [[ours], [ours]]);
    assert_eq!(m.names(), [["Trips", "Trips 2", "Work"]; 2]);
    assert_eq!(m.dropped().len(), 1, "it can't have the name it was given");
}

/// The first kept the name after all, as the server refused its rename. It was made here too, and
/// may have come back from the server while the second waited.
#[tokio::test(start_paused = true)]
async fn a_second_label_doesnt_give_way_to_the_first_of_that_name_made_here() {
    for came_back in [false, true] {
        let m = Mixed::new().await;
        let d = &m.device;
        if !came_back {
            m.go_offline().await;
        }
        let first = if came_back {
            d.server.fail_next(to("/changes"), offline());
            let failures = d.recorder.failures();
            let first = m.make("Trips").await;
            d.recorder.until(|| d.recorder.failures() > failures).await;
            m.go_offline().await;
            first
        } else {
            m.make("Trips").await
        };
        m.rename(first, "Holidays").await.unwrap();
        let second = m.make("Trips").await;
        m.relabel(&[0], &[second], &[m.inbox]).await;
        d.server.add_label(d.mailbox, "Holidays");
        if came_back {
            d.server.set_offline(false);
            d.server
                .fail_next(to("/actions"), Ok(problem(500, "broken", None)));
            d.recorder.failure_after(|| d.engine.sync_now()).await;
        }

        m.go_online().await;

        let on_mail = m.labels().map(|labels| labels[0].clone());
        assert_eq!(on_mail, [[second], [second]], "{came_back}");
        let names = ["Holidays", "Trips", "Trips 2", "Work"];
        assert_eq!(m.names(), [names, names]);
        assert_eq!(m.dropped().len(), 2);
    }
}

#[tokio::test(start_paused = true)]
async fn a_rename_goes_on_without_a_nested_label_that_couldnt_be_made() {
    let m = Mixed::new().await;
    let d = &m.device;
    m.go_offline().await;
    let clients = m.make("Work/Clients").await;
    m.relabel(&[0], &[clients], &[]).await;
    m.rename(m.work(), "Jobs").await.unwrap();
    d.server.reject_next("label-name-invalid");

    m.go_online().await;

    assert_eq!(m.names(), [["Jobs"], ["Jobs"]]);
    let dropped = m.dropped().into_iter().map(|(change, _)| change);
    let of_clients = |change: &Change| {
        matches!(
            change,
            Change::CreateLabel { .. } | Change::ChangeLabels { .. }
        )
    };
    assert_eq!(
        dropped.map(|c| of_clients(&c)).collect::<Vec<_>>(),
        [true; 2]
    );
}

impl Mixed {
    /// Deletes these for good, none of which is a draft. Returns those it did that to.
    async fn delete_forever(&self, messages: &[Message]) -> Vec<Uuid> {
        let unwanted = messages.iter().map(|message| Unwanted {
            message_id: message.id,
            draft: None,
        });
        let d = &self.device;
        let deleted = d
            .engine
            .delete_forever(d.mailbox, unwanted.collect(), vec![])
            .await;
        deleted.unwrap()
    }

    /// Which of the Messages the Mac shows, and which the server has.
    fn left(&self) -> [Vec<usize>; 2] {
        let d = &self.device;
        let thread = d.store().thread(d.mailbox, d.message.thread_id).unwrap();
        let mut held = Vec::new();
        d.server
            .edit(d.mailbox, |mailbox| held = mailbox.messages.clone());
        [thread, held].map(|there| {
            let is_there = |n: &usize| there.iter().any(|m| m.id == self.messages[*n].id);
            (0..self.messages.len()).filter(is_there).collect()
        })
    }
}

#[tokio::test(start_paused = true)]
async fn mail_deleted_for_good_offline_is_gone_at_once_and_only_from_trash() {
    let m = Mixed::new().await;
    let d = &m.device;
    m.go_offline().await;
    let [one, two] = [m.messages[0].id, m.messages[1].id];
    let moved = m.delete(&m.messages[..2]).await;

    assert_eq!(m.delete_forever(&m.messages).await, [one, two]);

    assert_eq!(m.left()[0], [2, 3, 4]);
    assert_eq!(d.store().thread_of(d.mailbox, one).unwrap(), None);
    assert!(
        m.counts()
            .iter()
            .all(|(name, n)| name != "Trash" && *n == 3)
    );
    // Nothing more can be done to it, and there is nothing to undo.
    assert_eq!(m.delete_forever(&m.messages).await, [] as [Uuid; 0]);
    let star = d
        .engine
        .set_flag(d.mailbox, vec![one], Flag::Starred, true, None);
    assert!(star.await.unwrap().message_ids.is_empty());
    m.undo(moved).await;
    assert_eq!(m.left()[0], [2, 3, 4]);
    m.go_online().await;
    assert_eq!(m.left(), [[2, 3, 4], [2, 3, 4]]);

    // And once all of the Thread is in Trash, the Thread goes too.
    m.delete(&m.messages[2..]).await;
    m.delete_forever(&m.messages).await;
    assert!(m.counts().is_empty());
    m.go_online().await;
    assert_eq!(m.left(), [[0; 0], [0; 0]]);
    assert!(m.counts().is_empty());
}

/// The server alone knows, and nothing is said to have failed.
#[tokio::test(start_paused = true)]
async fn mail_another_device_took_out_of_trash_comes_back_when_deleted_for_good() {
    let m = Mixed::new().await;
    let d = &m.device;
    m.delete(&m.messages[..2]).await;
    m.go_online().await;
    m.go_offline().await;
    let trash = m.trash();
    d.server.change(d.mailbox, m.messages[0].id, |message| {
        message.labels.retain(|label| *label != trash);
    });

    m.delete_forever(&m.messages[..2]).await;
    assert_eq!(m.left()[0], [2, 3, 4]);
    m.go_online().await;

    assert_eq!(m.left(), [[0, 2, 3, 4], [0, 2, 3, 4]]);
    assert!(d.store().dropped_actions().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_delete_for_good_that_the_server_refuses_shows_the_mail_again_and_is_told() {
    let m = Mixed::new().await;
    let d = &m.device;
    m.delete(&m.messages[..1]).await;
    m.go_online().await;
    d.server.reject_next("too-large");

    m.delete_forever(&m.messages[..1]).await;
    m.go_online().await;

    assert_eq!(m.left()[0], [0, 1, 2, 3, 4]);
    let dropped = d.store().dropped_actions().unwrap();
    assert!(matches!(dropped[0].change, Change::DeleteForever { .. }));
}

#[tokio::test(start_paused = true)]
async fn deleting_many_messages_for_good_is_split() {
    let d = Device::new().await;
    let trash = d.server.label(d.mailbox, LabelRole::Trash);
    let unwanted: Vec<_> = (0..1500)
        .map(|_| {
            let labels = [trash];
            let message = d
                .server
                .deliver(d.mailbox, "Many", "a@example.org", &labels);
            Unwanted {
                message_id: message.id,
                draft: None,
            }
        })
        .collect();
    d.recorder.idle_after(|| d.engine.sync_now()).await;
    let idles = d.recorder.idles();

    let deleted = d.engine.delete_forever(d.mailbox, unwanted, vec![]).await;

    assert_eq!(deleted.unwrap().len(), 1500);
    d.recorder.until(|| d.recorder.idles() > idles).await;
    let sizes: Vec<_> = d.server.acted(d.mailbox).iter().map(names).collect();
    assert_eq!(sizes, [1000, 500]);
}
