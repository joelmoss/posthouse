//! The live connection, through the engine's public API against a fake
//! server, on tokio's paused clock (docs/engine.md, "Live").

mod support;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use posthouse_engine::engine::{
    ATTACHMENTS_KEPT, Engine, EngineConfig, Observer, Seams, SignedOutReason, SyncStatus,
    TokenSaveError, TokenStore, UPLOAD_PIECE,
};
use posthouse_engine::log::{LogLevel, Logger};
use posthouse_engine::store::View;
use posthouse_engine::sync::AppVersion;
use posthouse_engine::sync::transport::{LiveEvent, ReqwestTransport, TransportError};
use posthouse_protocol::{LabelRole, Nudge, Platform, TokenPair};
use support::{Events, FakeServer, Seen, WallClock, problem, to};
use tempfile::TempDir;
use tokio::sync::Notify;
use tokio::time::Instant;
use uuid::Uuid;

/// What the observer and token store hear.
#[derive(Default)]
struct Recorder {
    signed_out: Mutex<Option<SignedOutReason>>,
    statuses: Mutex<Vec<SyncStatus>>,
    changed: Notify,
    events: Mutex<Option<Events>>,
    /// The server, to ask whether the live connection is still open when
    /// `signed_out` is heard.
    server: Mutex<Option<FakeServer>>,
    live_open_at_sign_out: Mutex<Option<bool>>,
}

impl Observer for Recorder {
    fn views_changed(&self, _: Vec<View>) {}
    fn status(&self, status: SyncStatus) {
        self.statuses.lock().unwrap().push(status);
        self.changed.notify_waiters();
    }
    fn actions_dropped(&self) {}
    fn signed_out(&self, reason: SignedOutReason) {
        if let Some(server) = &*self.server.lock().unwrap() {
            *self.live_open_at_sign_out.lock().unwrap() = Some(server.live_is_open());
        }
        *self.signed_out.lock().unwrap() = Some(reason);
        self.changed.notify_waiters();
    }
}

impl TokenStore for Recorder {
    fn save(&self, tokens: TokenPair) -> Result<(), TokenSaveError> {
        if let Some(events) = &*self.events.lock().unwrap() {
            events
                .lock()
                .unwrap()
                .push(format!("saved {}", tokens.access_token));
        }
        Ok(())
    }
}

impl Logger for Recorder {
    fn log(&self, _: LogLevel, _: String) {}
}

struct Harness {
    server: FakeServer,
    engine: Engine,
    recorder: Arc<Recorder>,
    data_dir: std::path::PathBuf,
    _dir: TempDir,
    clock: WallClock,
}

/// An engine against a fake server that accepts live connections, started,
/// with its live connection open and the syncs it caused done.
async fn started(server: FakeServer) -> Harness {
    server.accept_live();
    let h = opened(server);
    h.engine.start();
    h.server.live_opens(1).await;
    settle().await;
    h
}

/// An engine against this server, not started.
fn opened(server: FakeServer) -> Harness {
    let dir = tempfile::tempdir().unwrap();
    let recorder = Arc::new(Recorder::default());
    *recorder.events.lock().unwrap() = Some(Arc::clone(&server.events));
    let data_dir = dir.path().join("engine");
    let config = EngineConfig {
        data_dir: data_dir.clone(),
        server_url: "https://posthouse.test".into(),
        app: AppVersion {
            platform: Platform::Mac,
            version: "1.4.0".into(),
            build: "212".into(),
        },
        signed_in: None,
    };
    let clock = WallClock::new();
    let seams = Seams {
        transport: Arc::new(server.clone()),
        runtime: tokio::runtime::Handle::current(),
        jitter: Arc::new(|| 0.0),
        clock: clock.seam(),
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
    )
    .unwrap();
    Harness {
        server,
        engine,
        recorder,
        data_dir,
        _dir: dir,
        clock,
    }
}

/// Lets every task run until all of them wait, well inside the 75 seconds
/// the live connection waits to hear something.
async fn settle() {
    tokio::time::sleep(Duration::from_millis(10)).await;
}

impl Harness {
    /// The subjects of the Mailbox's Inbox, by the store.
    fn inbox(&self, mailbox: Uuid) -> Vec<String> {
        let store = self.engine.store().unwrap();
        let view = View {
            mailbox_id: mailbox,
            label_id: self.server.label(mailbox, LabelRole::Inbox),
        };
        let mut subjects: Vec<String> = store
            .rows(view, 0, 100)
            .unwrap()
            .into_iter()
            .flat_map(|row| store.thread(mailbox, row.thread_id).unwrap())
            .map(|m| m.subject)
            .collect();
        subjects.sort();
        subjects
    }

    fn deliver(&self, mailbox: Uuid, subject: &str) {
        let inbox = self.server.label(mailbox, LabelRole::Inbox);
        self.server
            .deliver(mailbox, subject, "ada@example.org", &[inbox]);
    }

    /// The statuses the app has heard since this was last asked.
    fn statuses(&self) -> Vec<SyncStatus> {
        std::mem::take(&mut *self.recorder.statuses.lock().unwrap())
    }

    /// When each try to open the live connection came, from `since` on.
    fn tries_since(&self, since: Instant) -> Vec<Duration> {
        let live = self.server.requests_to("/v1/live");
        live.iter()
            .filter(|r| r.at >= since)
            .map(|r| r.at - since)
            .collect()
    }

    /// The requests after this instant.
    fn requests_since(&self, since: Instant) -> Vec<Seen> {
        self.server
            .requests()
            .into_iter()
            .filter(|r| r.at >= since)
            .collect()
    }

    fn events(&self) -> Vec<String> {
        self.server.events.lock().unwrap().clone()
    }

    async fn signed_out(&self) -> SignedOutReason {
        loop {
            let changed = self.recorder.changed.notified();
            if let Some(reason) = *self.recorder.signed_out.lock().unwrap() {
                return reason;
            }
            changed.await;
        }
    }
}

fn paths(requests: &[Seen]) -> Vec<&str> {
    requests.iter().map(|r| r.path.as_str()).collect()
}

/// The time between each live connection the engine opened.
fn gaps(server: &FakeServer) -> Vec<Duration> {
    let opened = server.live_opened();
    opened.windows(2).map(|w| w[1].0 - w[0].0).collect()
}

// Nudges

#[tokio::test(start_paused = true)]
async fn a_mailbox_nudge_above_the_stored_version_pulls_changes() {
    let server = FakeServer::new();
    let mailbox = server.add_mailbox();
    let h = started(server).await;
    h.deliver(mailbox, "Lunch on Friday?");
    settle().await;
    assert!(h.inbox(mailbox).is_empty(), "nothing syncs unwoken");

    h.server.nudge_mailbox(mailbox);
    settle().await;

    assert_eq!(h.inbox(mailbox), ["Lunch on Friday?"]);
}

#[tokio::test(start_paused = true)]
async fn a_mailbox_nudge_at_the_stored_version_does_nothing() {
    let server = FakeServer::new();
    let mailbox = server.add_mailbox();
    let h = started(server).await;
    let before = Instant::now();

    h.server.nudge_mailbox(mailbox);
    settle().await;

    assert!(h.requests_since(before).is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_me_nudge_fetches_me_and_syncs_a_new_mailbox() {
    let server = FakeServer::new();
    server.add_mailbox();
    let h = started(server).await;
    let added = h.server.add_mailbox();
    h.deliver(added, "Welcome");
    let before = Instant::now();

    h.server.nudge(&Nudge::Me);
    settle().await;

    assert_eq!(paths(&h.requests_since(before))[0], "/v1/me");
    assert_eq!(h.inbox(added), ["Welcome"]);
}

#[tokio::test(start_paused = true)]
async fn a_nudge_for_a_mailbox_the_store_doesnt_have_fetches_me() {
    let server = FakeServer::new();
    let h = started(server).await;
    let added = h.server.add_mailbox();
    h.deliver(added, "Welcome");
    let before = Instant::now();

    h.server.nudge_mailbox(added);
    settle().await;

    assert_eq!(paths(&h.requests_since(before))[0], "/v1/me");
    assert_eq!(h.inbox(added), ["Welcome"]);
}

#[tokio::test(start_paused = true)]
async fn a_message_the_engine_cant_read_is_ignored() {
    let server = FakeServer::new();
    let mailbox = server.add_mailbox();
    let h = started(server).await;

    h.server
        .say_live(LiveEvent::Text(r#"{"type":"from-later"}"#.into()));
    h.deliver(mailbox, "Lunch on Friday?");
    h.server.nudge_mailbox(mailbox);
    settle().await;

    assert_eq!(h.server.live_opened().len(), 1);
    assert_eq!(h.inbox(mailbox), ["Lunch on Friday?"]);
}

// Connecting

#[tokio::test(start_paused = true)]
async fn the_connection_carries_the_access_token_and_the_app_version() {
    let h = started(FakeServer::new()).await;

    let live = h.server.requests_to("/v1/live");
    assert_eq!(live.len(), 1);
    assert_eq!(live[0].bearer.as_deref(), Some("pha_1"));
    assert_eq!(live[0].app.as_deref(), Some(support::APP));
}

#[tokio::test(start_paused = true)]
async fn every_connect_fetches_me_and_catches_up_on_what_it_missed() {
    let server = FakeServer::new();
    let mailbox = server.add_mailbox();
    let h = started(server).await;

    h.server.lose_live();
    h.deliver(mailbox, "Sent while away");
    h.server.live_opens(2).await;
    let reopened = h.server.live_opened()[1].0;
    settle().await;

    assert_eq!(
        paths(&h.requests_since(reopened))[..2],
        ["/v1/live", "/v1/me"]
    );
    assert_eq!(h.inbox(mailbox), ["Sent while away"]);
}

#[tokio::test(start_paused = true)]
async fn close_4001_refreshes_the_token_and_reconnects_at_once() {
    let server = FakeServer::new();
    server.add_mailbox();
    let h = started(server).await;
    h.server.expire_access_tokens();
    h.server.events.lock().unwrap().clear();
    let closed = Instant::now();

    h.server.close_live(4001);
    h.server.live_opens(2).await;
    settle().await;

    let opened = h.server.live_opened();
    assert_eq!(opened[1].1, "pha_2");
    assert_eq!(opened[1].0, closed, "no backoff");
    let events = h.events();
    let saved = events.iter().position(|e| e == "saved pha_2").unwrap();
    let live = events.iter().position(|e| e == "live pha_2").unwrap();
    let me = events
        .iter()
        .position(|e| e == "request /v1/me pha_2")
        .unwrap();
    assert!(saved < live && live < me, "{events:#?}");
    assert_eq!(
        events.iter().filter(|e| e.contains("auth/refresh")).count(),
        1,
        "{events:#?}"
    );
}

#[tokio::test(start_paused = true)]
async fn close_4001_for_a_revoked_device_signs_out() {
    let h = started(FakeServer::new()).await;
    h.server.revoke();

    h.server.close_live(4001);

    assert_eq!(
        h.signed_out().await,
        SignedOutReason::DeviceRevoked { lost: Some(0) }
    );
    assert!(!h.server.live_is_open());
}

#[tokio::test(start_paused = true)]
async fn close_4001_after_a_restore_signs_out_and_keeps_the_store() {
    let h = started(FakeServer::new()).await;
    h.server.restore_without_tokens();

    h.server.close_live(4001);

    assert_eq!(h.signed_out().await, SignedOutReason::SignInAgain);
    assert!(h.data_dir.join("store.sqlite").exists());
}

#[tokio::test(start_paused = true)]
async fn a_connection_refused_as_unauthorized_refreshes_and_tries_again_at_once() {
    let h = started(FakeServer::new()).await;
    h.server.expire_access_tokens();

    h.server.lose_live();
    h.server.live_opens(2).await;

    let live = h.server.requests_to("/v1/live");
    assert_eq!(live.len(), 3);
    assert_eq!(live[1].bearer.as_deref(), Some("pha_1"));
    assert_eq!(live[2].bearer.as_deref(), Some("pha_2"));
    assert_eq!(live[1].at, live[2].at, "no backoff after the refresh");
}

#[tokio::test(start_paused = true)]
async fn other_closes_and_a_lost_connection_reconnect_after_a_second() {
    let h = started(FakeServer::new()).await;
    let ends: [&dyn Fn(); 4] = [
        &|| h.server.close_live(1000),
        &|| h.server.close_live(1012),
        &|| h.server.close_live(1001),
        &|| h.server.lose_live(),
    ];

    for (n, end) in ends.into_iter().enumerate() {
        // A socket that has heard a ping has proved itself.
        h.server.say_live(LiveEvent::Heard);
        settle().await;
        let ended = Instant::now();
        end();
        h.server.live_opens(n + 2).await;

        assert_eq!(
            h.server.live_opened()[n + 1].0 - ended,
            Duration::from_secs(1)
        );
    }
}

#[tokio::test(start_paused = true)]
async fn connects_that_fail_back_off_as_the_spec_says() {
    let h = started(FakeServer::new()).await;
    let no_route = || Err(TransportError("no route".into()));
    h.server.fail_next(to("/v1/live"), no_route());
    h.server.fail_next(to("/v1/live"), no_route());
    h.server
        .fail_next(to("/v1/live"), Ok(problem(503, "unavailable", Some(30))));
    let lost = Instant::now();

    h.server.lose_live();
    h.server.live_opens(2).await;

    let tries: Vec<Duration> = h
        .server
        .requests_to("/v1/live")
        .iter()
        .skip(1)
        .map(|r| r.at - lost)
        .collect();
    // A second after losing it, then 2 more, then 4 more, then the 30 the
    // busy server asked for.
    let secs = [1, 3, 7, 37].map(Duration::from_secs);
    assert_eq!(tries, secs);
}

#[tokio::test(start_paused = true)]
async fn network_changed_cuts_the_wait_to_reconnect_short() {
    let h = started(FakeServer::new()).await;
    h.server
        .fail_next(to("/v1/live"), Err(TransportError("no route".into())));
    h.server.lose_live();
    // The first try fails at 1 second; the next waits 2 more.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let changed = Instant::now();

    h.engine.network_changed();
    h.server.live_opens(2).await;

    assert_eq!(h.server.live_opened()[1].0, changed);
}

#[tokio::test(start_paused = true)]
async fn after_sleeping_past_a_retry_after_the_live_connection_reconnects_on_waking() {
    let h = started(FakeServer::new()).await;
    h.server
        .fail_next(to("/v1/live"), Ok(problem(503, "unavailable", Some(600))));
    h.server.lose_live();
    // The first try, a second after losing it, is told to wait 10 minutes.
    tokio::time::sleep(Duration::from_millis(1500)).await;

    h.clock.sleep_through(Duration::from_secs(60 * 60));
    let woke = Instant::now();
    h.engine.woke();
    h.server.live_opens(2).await;

    assert_eq!(h.server.live_opened()[1].0, woke);
}

#[tokio::test(start_paused = true)]
async fn waking_before_a_retry_after_reconnects_at_its_time_not_later() {
    let h = started(FakeServer::new()).await;
    h.server
        .fail_next(to("/v1/live"), Ok(problem(503, "unavailable", Some(600))));
    h.server.lose_live();
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let refused = h.server.requests_to("/v1/live")[1].at;

    h.clock.sleep_through(Duration::from_secs(60));
    h.engine.woke();
    h.server.live_opens(2).await;

    // Ten minutes after the refusal by the wall clock: one of them asleep.
    assert_eq!(
        h.server.live_opened()[1].0,
        refused + Duration::from_secs(540)
    );
}

#[tokio::test(start_paused = true)]
async fn a_clock_set_back_on_waking_never_makes_the_wait_to_reconnect_longer() {
    let h = started(FakeServer::new()).await;
    h.server
        .fail_next(to("/v1/live"), Ok(problem(503, "unavailable", Some(600))));
    h.server.lose_live();
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let refused = h.server.requests_to("/v1/live")[1].at;

    h.clock.set_back(Duration::from_secs(2 * 60 * 60));
    h.engine.woke();
    h.server.live_opens(2).await;

    assert_eq!(
        h.server.live_opened()[1].0,
        refused + Duration::from_secs(600)
    );
}

#[tokio::test(start_paused = true)]
async fn after_waking_a_socket_that_answers_its_ping_stays_open() {
    let h = started(FakeServer::new()).await;

    h.clock.sleep_through(Duration::from_secs(60 * 60));
    h.engine.woke();
    tokio::time::sleep(Duration::from_secs(30)).await;

    assert_eq!(h.server.live_pings(), 1);
    assert_eq!(h.server.live_opened().len(), 1);
    assert!(h.server.live_is_open());
}

#[tokio::test(start_paused = true)]
async fn after_waking_a_socket_the_server_dropped_reconnects_within_seconds() {
    let h = started(FakeServer::new()).await;
    h.server.drop_live_silently();

    h.clock.sleep_through(Duration::from_secs(60 * 60));
    let woke = Instant::now();
    h.engine.woke();
    h.server.live_opens(2).await;

    // Ten seconds for an answer to the ping, then the usual second's wait,
    // not the 75 seconds of silence.
    assert_eq!(h.server.live_opened()[1].0 - woke, Duration::from_secs(11));
}

#[tokio::test(start_paused = true)]
async fn after_waking_only_the_answer_to_the_ping_proves_the_socket() {
    let h = started(FakeServer::new()).await;
    // The server's last ping before it dropped the socket, still unread.
    h.server.say_live(LiveEvent::Heard);
    h.server.drop_live_silently();

    h.clock.sleep_through(Duration::from_secs(60 * 60));
    let woke = Instant::now();
    h.engine.woke();
    h.server.live_opens(2).await;

    assert_eq!(h.server.live_opened()[1].0 - woke, Duration::from_secs(11));
}

#[tokio::test(start_paused = true)]
async fn after_waking_a_pong_from_an_earlier_wake_doesnt_prove_the_socket() {
    let h = started(FakeServer::new()).await;
    h.engine.woke();
    settle().await;
    // The first wake's pong again, as if the Mac slept once more before
    // reading it, and the server then dropped the socket.
    h.server.pong_again();
    h.server.drop_live_silently();

    h.clock.sleep_through(Duration::from_secs(60 * 60));
    let woke = Instant::now();
    h.engine.woke();
    h.server.live_opens(2).await;

    assert_eq!(h.server.live_opened()[1].0 - woke, Duration::from_secs(11));
}

#[tokio::test(start_paused = true)]
async fn after_waking_a_close_waiting_to_be_read_is_still_acted_on() {
    let server = FakeServer::new();
    server.add_mailbox();
    let h = started(server).await;
    h.server.expire_access_tokens();
    // The server closed for the expired token while the Mac slept, so the
    // ping can't be sent, but its Close waits to be read.
    h.server.close_live(4001);

    let woke = Instant::now();
    h.engine.woke();
    h.server.live_opens(2).await;

    let opened = h.server.live_opened();
    assert_eq!(opened[1].1, "pha_2");
    assert_eq!(opened[1].0, woke, "no backoff");
}

// Keeping it alive

#[tokio::test(start_paused = true)]
async fn seventy_five_seconds_of_silence_reconnects_and_the_reconnect_fetches_me() {
    let server = FakeServer::new();
    let mailbox = server.add_mailbox();
    let h = started(server).await;
    h.deliver(mailbox, "Sent while silent");

    h.server.live_opens(2).await;
    let reopened = h.server.live_opened()[1].0;
    settle().await;

    // 75 seconds of silence, then a second's backoff.
    assert_eq!(gaps(&h.server), [Duration::from_secs(76)]);
    assert_eq!(
        paths(&h.requests_since(reopened))[..2],
        ["/v1/live", "/v1/me"]
    );
    assert_eq!(h.inbox(mailbox), ["Sent while silent"]);
}

#[tokio::test(start_paused = true)]
async fn a_ping_keeps_the_connection_open() {
    let h = started(FakeServer::new()).await;

    for _ in 0..4 {
        tokio::time::sleep(Duration::from_secs(60)).await;
        h.server.say_live(LiveEvent::Heard);
    }

    assert_eq!(h.server.live_opened().len(), 1);
    assert!(h.server.live_is_open());
}

// Starting and stopping

#[tokio::test(start_paused = true)]
async fn stop_closes_the_connection_and_start_opens_it_again() {
    let h = started(FakeServer::new()).await;

    h.engine.stop().await;
    assert!(!h.server.live_is_open());
    assert_eq!(h.server.live_closes(), 1, "closed with a Close");
    tokio::time::sleep(Duration::from_secs(300)).await;
    assert_eq!(h.server.live_opened().len(), 1);

    h.engine.start();
    h.server.live_opens(2).await;
    settle().await;
    assert!(h.server.live_is_open());
}

#[tokio::test(start_paused = true)]
async fn stop_while_waiting_to_reconnect_returns_at_once() {
    let h = started(FakeServer::new()).await;
    h.server.close_live(1012);
    settle().await;
    let stopping = Instant::now();

    h.engine.stop().await;

    assert_eq!(Instant::now(), stopping);
    assert_eq!(h.server.live_opened().len(), 1);
}

// Syncing only what's behind

/// The Mailboxes whose changes or first sync these requests asked for.
fn synced(requests: &[Seen]) -> Vec<Uuid> {
    let mut ids: Vec<Uuid> = requests
        .iter()
        .filter(|r| r.path.ends_with("/changes") || r.path.ends_with("/labels"))
        .filter_map(|r| r.path.split('/').nth(3)?.parse().ok())
        .collect();
    ids.sort();
    ids.dedup();
    ids
}

#[tokio::test(start_paused = true)]
async fn start_fetches_me_once_and_syncs_each_mailbox_once() {
    let server = FakeServer::new();
    server.add_mailbox();
    server.add_mailbox();
    // A socket slower to open than `/v1/me` is to answer.
    server.delay_live(Duration::from_millis(5));
    let h = started(server).await;

    assert_eq!(h.server.requests_to("/v1/me").len(), 1);
    assert_eq!(h.server.requests_to("/labels").len(), 2);
    assert_eq!(h.server.requests_to("/changes").len(), 2);
}

#[tokio::test(start_paused = true)]
async fn a_mailbox_nudge_syncs_only_that_mailbox() {
    let server = FakeServer::new();
    let nudged = server.add_mailbox();
    let other = server.add_mailbox();
    let h = started(server).await;
    h.deliver(nudged, "Lunch on Friday?");
    h.deliver(other, "Dinner on Saturday?");
    let before = Instant::now();

    h.server.nudge_mailbox(nudged);
    settle().await;

    assert_eq!(synced(&h.requests_since(before)), [nudged]);
    assert!(h.inbox(other).is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_reconnect_syncs_only_the_mailboxes_that_are_behind() {
    let server = FakeServer::new();
    let behind = server.add_mailbox();
    server.add_mailbox();
    let h = started(server).await;

    h.server.lose_live();
    h.deliver(behind, "Sent while away");
    h.server.live_opens(2).await;
    let reopened = h.server.live_opened()[1].0;
    settle().await;

    let since = h.requests_since(reopened);
    assert_eq!(paths(&since)[..2], ["/v1/live", "/v1/me"]);
    assert_eq!(synced(&since), [behind]);
    assert_eq!(h.inbox(behind), ["Sent while away"]);
}

#[tokio::test(start_paused = true)]
async fn sync_now_syncs_every_mailbox() {
    let server = FakeServer::new();
    let mut mailboxes = vec![server.add_mailbox(), server.add_mailbox()];
    mailboxes.sort();
    let h = started(server).await;
    let before = Instant::now();

    h.engine.sync_now();
    settle().await;

    assert_eq!(synced(&h.requests_since(before)), mailboxes);
}

#[tokio::test(start_paused = true)]
async fn a_nudged_mailbox_whose_sync_failed_syncs_on_the_retry() {
    let server = FakeServer::new();
    let mailbox = server.add_mailbox();
    let h = started(server).await;
    h.deliver(mailbox, "Lunch on Friday?");
    h.server
        .fail_next(to("/changes"), Ok(problem(503, "unavailable", None)));

    h.server.nudge_mailbox(mailbox);
    tokio::time::sleep(Duration::from_secs(2)).await;

    assert_eq!(h.inbox(mailbox), ["Lunch on Friday?"]);
}

// Reconnect pacing

#[tokio::test(start_paused = true)]
async fn sockets_that_close_at_once_back_off() {
    let h = started(FakeServer::new()).await;

    for n in 0..4 {
        h.server.close_live(1000);
        h.server.live_opens(n + 2).await;
    }

    // The first gap includes the moment `started` waits.
    let secs = [1, 2, 4, 8].map(Duration::from_secs);
    let mut gaps = gaps(&h.server);
    gaps[0] -= Duration::from_millis(10);
    assert_eq!(gaps, secs);
}

#[tokio::test(start_paused = true)]
async fn repeated_4001s_back_off_after_the_first() {
    let h = started(FakeServer::new()).await;

    for n in 0..4 {
        h.server.close_live(4001);
        h.server.live_opens(n + 2).await;
    }

    let secs = [0, 1, 2, 4].map(Duration::from_secs);
    let mut gaps = gaps(&h.server);
    gaps[0] -= Duration::from_millis(10);
    assert_eq!(gaps, secs);
}

#[tokio::test(start_paused = true)]
async fn a_socket_that_heard_a_ping_resets_the_backoff() {
    let h = started(FakeServer::new()).await;
    h.server.close_live(1000);
    h.server.live_opens(2).await;
    h.server.close_live(1000);
    h.server.live_opens(3).await;

    h.server.say_live(LiveEvent::Heard);
    settle().await;
    h.server.close_live(1000);
    h.server.live_opens(4).await;

    let gaps = gaps(&h.server);
    assert_eq!(gaps[2] - Duration::from_millis(10), Duration::from_secs(1));
}

#[tokio::test(start_paused = true)]
async fn a_wake_while_connected_doesnt_cut_a_later_wait_short() {
    let h = started(FakeServer::new()).await;
    h.engine.network_changed();
    settle().await;
    h.server
        .fail_next(to("/v1/live"), Ok(problem(503, "unavailable", Some(120))));
    let closed = Instant::now();

    h.server.close_live(4001);
    h.server.live_opens(2).await;

    let live = h.server.requests_to("/v1/live");
    assert_eq!(live[1].at, closed);
    assert_eq!(live[2].at - closed, Duration::from_secs(120));
}

#[tokio::test(start_paused = true)]
async fn a_reconnect_after_a_server_restore_syncs_a_mailbox_ahead_of_the_server() {
    let server = FakeServer::new();
    let mailbox = server.add_mailbox();
    let h = started(server).await;
    h.deliver(mailbox, "Before the restore");
    h.server.nudge_mailbox(mailbox);
    settle().await;
    h.server.edit(mailbox, |m| m.summary.version = 1);

    h.server.lose_live();
    h.server.live_opens(2).await;
    let reopened = h.server.live_opened()[1].0;
    settle().await;

    assert_eq!(synced(&h.requests_since(reopened)), [mailbox]);
}

#[tokio::test(start_paused = true)]
async fn a_reconnect_after_a_server_restore_resyncs_a_mailbox_at_the_same_version() {
    let server = FakeServer::new();
    let mailbox = server.add_mailbox();
    let h = started(server).await;
    h.deliver(mailbox, "Lost in the restore");
    h.server.nudge_mailbox(mailbox);
    settle().await;
    assert_eq!(h.inbox(mailbox), ["Lost in the restore"]);

    // New mail then takes the version the lost Message had.
    h.server.lose_live();
    h.server.restore();
    h.server.edit(mailbox, |m| {
        m.summary.version -= 1;
        m.messages.clear();
    });
    h.deliver(mailbox, "Arrived since");
    let synced_version = h.engine.store().unwrap().synced_version(mailbox).unwrap();
    assert_eq!(synced_version, Some(h.server.version(mailbox)));
    h.server.live_opens(2).await;
    settle().await;

    assert_eq!(h.inbox(mailbox), ["Arrived since"]);
}

#[tokio::test(start_paused = true)]
async fn a_start_whose_first_pass_is_refused_waits_its_retry_after() {
    let server = FakeServer::new();
    server.fail_next(to("/v1/me"), Ok(problem(503, "unavailable", Some(120))));
    let h = started(server).await;

    // Inside the 75 seconds after which a silent connection reconnects,
    // whose catch-up is a new wake.
    tokio::time::sleep(Duration::from_secs(60)).await;

    assert_eq!(h.server.requests_to("/v1/me").len(), 1);
}

#[tokio::test(start_paused = true)]
async fn mail_comes_within_seconds_of_the_server_being_back() {
    let server = FakeServer::new();
    let mailbox = server.add_mailbox();
    let h = started(server).await;
    h.server.set_offline(true);
    h.server.lose_live();
    tokio::time::sleep(Duration::from_secs(5 * 60)).await;
    h.deliver(mailbox, "Sent during the outage");

    h.server.set_offline(false);
    tokio::time::sleep(Duration::from_secs(10)).await;

    assert_eq!(h.inbox(mailbox), ["Sent during the outage"]);
}

#[tokio::test(start_paused = true)]
async fn an_outage_is_tried_every_ten_seconds_then_every_minute() {
    let h = started(FakeServer::new()).await;
    h.server.set_offline(true);
    let lost = Instant::now();

    h.server.lose_live();
    tokio::time::sleep(Duration::from_secs(20 * 60)).await;

    let tries = h.tries_since(lost);
    let secs = [1, 3, 7, 15, 25, 35].map(Duration::from_secs);
    assert_eq!(tries[..6], secs);
    for pair in tries.windows(2) {
        let longest = if pair[0] < Duration::from_secs(600) {
            10
        } else {
            60
        };
        assert!(
            pair[1] - pair[0] <= Duration::from_secs(longest),
            "{pair:?}"
        );
    }
    let last = &tries[tries.len() - 2..];
    assert_eq!(last[1] - last[0], Duration::from_secs(60));
}

#[tokio::test(start_paused = true)]
async fn time_asleep_counts_towards_a_long_outage() {
    let h = started(FakeServer::new()).await;
    h.server.set_offline(true);
    h.server.lose_live();
    tokio::time::sleep(Duration::from_secs(30)).await;

    h.clock.sleep_through(Duration::from_secs(60 * 60));
    h.engine.woke();
    let woke = Instant::now();
    tokio::time::sleep(Duration::from_secs(90)).await;

    // Longer than the 10 seconds of a short outage, and doubling towards a minute.
    assert_eq!(h.tries_since(woke), [0, 16, 48].map(Duration::from_secs));
}

#[tokio::test(start_paused = true)]
async fn a_socket_lost_at_once_after_an_outage_is_soon_tried_again() {
    let h = started(FakeServer::new()).await;
    h.server.set_offline(true);
    h.server.lose_live();
    tokio::time::sleep(Duration::from_secs(5 * 60)).await;
    h.server.set_offline(false);
    h.server.live_opens(2).await;

    // As a server does to the sockets opened before it hears Nudges again.
    h.server.close_live(1012);
    h.server.live_opens(3).await;

    assert_eq!(gaps(&h.server)[1], Duration::from_secs(16));
}

/// As when only the server's database is out of reach.
#[tokio::test(start_paused = true)]
async fn waits_the_server_asked_for_dont_count_towards_the_backoff() {
    let h = started(FakeServer::new()).await;
    for _ in 0..60 {
        h.server
            .fail_next(to("/v1/live"), Ok(problem(503, "unavailable", Some(5))));
    }
    h.server.lose_live();
    h.server.live_opens(2).await;

    h.server.close_live(1012);
    h.server.live_opens(3).await;

    assert_eq!(gaps(&h.server)[1], Duration::from_secs(2));
}

/// The short waits are for a server that can't be reached, not for one that asks for less, or
/// answers what waiting won't change.
#[tokio::test(start_paused = true)]
async fn a_server_that_refuses_is_tried_ever_less_often() {
    for status in [429, 400, 426] {
        let h = started(FakeServer::new()).await;
        for _ in 0..6 {
            h.server
                .fail_next(to("/v1/live"), Ok(problem(status, "refused", None)));
        }
        let lost = Instant::now();

        h.server.lose_live();
        h.server.live_opens(2).await;

        let secs = [1, 3, 7, 15, 31, 63, 127].map(Duration::from_secs);
        assert_eq!(h.tries_since(lost), secs, "{status}");
    }
}

#[tokio::test(start_paused = true)]
async fn sockets_that_close_at_once_back_off_up_to_five_minutes() {
    let h = started(FakeServer::new()).await;

    for n in 0..10 {
        h.server.close_live(1000);
        h.server.live_opens(n + 2).await;
    }

    let secs = [128, 256, 300].map(Duration::from_secs);
    assert_eq!(gaps(&h.server)[7..], secs);
}

// What the app hears while it is down

#[tokio::test(start_paused = true)]
async fn a_connection_soon_back_isnt_said_to_be_down() {
    let h = started(FakeServer::new()).await;
    h.statuses();

    h.server.lose_live();
    tokio::time::sleep(Duration::from_secs(10)).await;

    assert_eq!(h.server.live_opened().len(), 2);
    // Only that it catches up.
    assert_eq!(h.statuses(), [SyncStatus::Syncing, SyncStatus::Idle]);
}

#[tokio::test(start_paused = true)]
async fn a_connection_down_for_two_seconds_is_connecting_until_it_has_caught_up() {
    let server = FakeServer::new();
    let h = started(server).await;
    h.statuses();
    h.server.delay_live(Duration::from_secs(5));

    h.server.lose_live();
    tokio::time::sleep(Duration::from_millis(1900)).await;
    assert_eq!(h.statuses(), []);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(h.statuses(), [SyncStatus::Connecting]);

    let (syncs, go_on) = h.server.gate(to("/v1/me"));
    h.server.live_opens(2).await;
    syncs.await.unwrap();
    assert_eq!(h.statuses(), [SyncStatus::Syncing]);
    go_on.send(()).unwrap();
    settle().await;
    assert_eq!(h.statuses(), [SyncStatus::Idle]);
}

#[tokio::test(start_paused = true)]
async fn a_server_that_cant_be_reached_is_offline_until_the_next_try() {
    let h = started(FakeServer::new()).await;
    h.statuses();
    h.server.set_offline(true);
    let lost = h.clock.now();

    h.server.lose_live();
    tokio::time::sleep(Duration::from_secs(8)).await;

    // Tried after 1, 3 and 7 seconds. It isn't said to be down before 2.
    let offline = [3, 7, 15].map(|secs| SyncStatus::Offline {
        retry_at: lost + Duration::from_secs(secs),
    });
    assert_eq!(h.statuses(), offline);

    h.server.set_offline(false);
    tokio::time::sleep(Duration::from_secs(8)).await;
    assert_eq!(h.statuses(), [SyncStatus::Syncing, SyncStatus::Idle]);
}

#[tokio::test(start_paused = true)]
async fn while_only_the_live_connection_fails_a_sync_that_works_leaves_it_connecting() {
    let server = FakeServer::new();
    server.add_mailbox();
    let h = started(server).await;
    for _ in 0..20 {
        h.server
            .fail_next(to("/v1/live"), Err(TransportError("blocked".into())));
    }
    h.statuses();
    let lost = Instant::now();
    h.server.lose_live();
    tokio::time::sleep(Duration::from_secs(60)).await;
    // The engine asks once whether requests work, though nothing else makes one.
    assert_eq!(h.statuses(), [SyncStatus::Connecting]);
    let asked = h.requests_since(lost);
    assert_eq!(asked.iter().filter(|r| r.path == "/v1/me").count(), 1);

    h.engine.sync_now();
    tokio::time::sleep(Duration::from_secs(30)).await;

    assert_eq!(h.statuses(), [SyncStatus::Syncing, SyncStatus::Connecting]);

    // Then requests fail too.
    h.server.set_offline(true);
    h.engine.sync_now();
    settle().await;
    let heard = h.statuses();
    assert!(
        matches!(heard.last(), Some(SyncStatus::Offline { .. })),
        "{heard:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_request_that_works_ends_offline_without_waiting_for_the_next_try() {
    let server = FakeServer::new();
    let mailbox = server.add_mailbox();
    let inbox = server.label(mailbox, LabelRole::Inbox);
    let raw = b"From: ada@example.org\r\nSubject: Lunch\r\n\r\nFriday?\r\n";
    // Too old to be prefetched, so that opening it asks the server.
    let old = std::time::SystemTime::now() - Duration::from_secs(90 * 24 * 60 * 60);
    let message = server.deliver_raw(mailbox, raw, old, &[inbox]);
    let h = started(server).await;
    h.server
        .fail_next(to("/v1/live"), Ok(problem(503, "unavailable", Some(600))));
    h.server
        .fail_next(to("/v1/me"), Err(TransportError("no route".into())));
    h.server.lose_live();
    tokio::time::sleep(Duration::from_secs(5)).await;
    let heard = h.statuses();
    assert!(
        matches!(heard.last(), Some(SyncStatus::Offline { .. })),
        "{heard:?}"
    );

    h.engine.body(mailbox, message.id, false).await.unwrap();
    settle().await;

    assert_eq!(h.statuses(), [SyncStatus::Connecting]);
}

#[tokio::test(start_paused = true)]
async fn a_start_whose_live_connection_fails_is_connecting_once_synced() {
    let server = FakeServer::new();
    server.accept_live();
    for _ in 0..20 {
        server.fail_next(to("/v1/live"), Err(TransportError("blocked".into())));
    }
    let h = opened(server);

    h.engine.start();
    tokio::time::sleep(Duration::from_secs(30)).await;

    assert_eq!(
        h.statuses(),
        [
            SyncStatus::Syncing,
            SyncStatus::Idle,
            SyncStatus::Connecting
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn without_a_live_connection_to_open_all_synced_is_idle() {
    let h = opened(FakeServer::new());

    h.engine.start();
    tokio::time::sleep(Duration::from_secs(30)).await;

    assert_eq!(h.statuses(), [SyncStatus::Syncing, SyncStatus::Idle]);

    // So it is after a later sync, by when a connection that was down would be said to be.
    h.engine.sync_now();
    settle().await;
    assert_eq!(h.statuses(), [SyncStatus::Syncing, SyncStatus::Idle]);
}

#[tokio::test(start_paused = true)]
async fn a_start_during_an_outage_is_never_up_to_date() {
    let server = FakeServer::new();
    server.add_mailbox();
    let h = started(server).await;
    h.server.set_offline(true);
    h.server.lose_live();
    tokio::time::sleep(Duration::from_secs(30)).await;
    h.engine.stop().await;
    h.statuses();

    h.engine.start();
    tokio::time::sleep(Duration::from_millis(500)).await;

    let heard = h.statuses();
    assert!(
        matches!(heard[..], [SyncStatus::Syncing, SyncStatus::Offline { .. }]),
        "{heard:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_start_after_an_outage_doesnt_begin_as_down() {
    let h = started(FakeServer::new()).await;
    h.server.set_offline(true);
    h.server.lose_live();
    tokio::time::sleep(Duration::from_secs(30)).await;
    h.engine.stop().await;
    h.server.set_offline(false);
    h.server.delay_live(Duration::from_secs(1));
    h.statuses();

    h.engine.start();
    tokio::time::sleep(Duration::from_secs(5)).await;

    assert_eq!(h.statuses(), [SyncStatus::Syncing, SyncStatus::Idle]);
}

#[tokio::test(start_paused = true)]
async fn a_connection_that_opens_and_closes_at_once_is_still_down() {
    let h = started(FakeServer::new()).await;
    for n in 0..4 {
        h.server.close_live(1000);
        h.server.live_opens(n + 2).await;
    }
    settle().await;
    h.statuses();

    h.server.close_live(1000);
    settle().await;

    assert_eq!(h.statuses(), [SyncStatus::Connecting]);
}

// Signing out

#[tokio::test(start_paused = true)]
async fn a_revoke_while_a_nudge_is_handled_closes_the_connection_then_signs_out() {
    let server = FakeServer::new();
    let mailbox = server.add_mailbox();
    let h = started(server).await;
    *h.recorder.server.lock().unwrap() = Some(h.server.clone());
    h.deliver(mailbox, "Lunch on Friday?");
    h.server.revoke();

    h.server.nudge_mailbox(mailbox);
    h.server.nudge_mailbox(mailbox);

    assert_eq!(
        h.signed_out().await,
        SignedOutReason::DeviceRevoked { lost: Some(0) }
    );
    assert_eq!(
        *h.recorder.live_open_at_sign_out.lock().unwrap(),
        Some(false)
    );
    assert!(!h.data_dir.exists());
}

#[tokio::test(start_paused = true)]
async fn a_revoke_the_live_connection_hears_signs_out_though_the_next_request_fails() {
    let h = started(FakeServer::new()).await;
    h.server.revoke();
    h.server.fail_next(
        to("/v1/me"),
        Err(posthouse_engine::sync::transport::TransportError(
            "no route".into(),
        )),
    );

    h.server.close_live(4001);
    settle().await;

    assert!(!h.data_dir.exists());
}

// Logs

/// Keeps what reaches the `Logger`.
#[derive(Default)]
struct Logs(Mutex<Vec<String>>);

impl Logger for Logs {
    fn log(&self, level: LogLevel, message: String) {
        self.0.lock().unwrap().push(format!("{level:?} {message}"));
    }
}

#[tokio::test]
async fn a_live_connect_at_trace_level_logs_no_tokens() {
    // Passes the `log` records tungstenite writes on to `tracing`, as an
    // app might.
    use tracing_subscriber::util::SubscriberInitExt;
    let _ = tracing_subscriber::registry().try_init();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let accepted = Arc::new(Notify::new());
    let accepting = Arc::clone(&accepted);
    tokio::spawn(async move {
        let mut sockets = Vec::new();
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            // Requests other than the live connection fail here.
            if let Ok(socket) = tokio_tungstenite::accept_async(stream).await {
                sockets.push(socket);
                accepting.notify_one();
            }
        }
    });
    let dir = tempfile::tempdir().unwrap();
    let logs = Arc::new(Logs::default());
    let recorder = Arc::new(Recorder::default());
    let seams = Seams {
        transport: Arc::new(ReqwestTransport::new(&url).unwrap()),
        runtime: tokio::runtime::Handle::current(),
        jitter: Arc::new(|| 0.0),
        clock: Arc::new(std::time::SystemTime::now),
        log_level: LogLevel::Trace,
        upload_piece: UPLOAD_PIECE,
        attachments_kept: ATTACHMENTS_KEPT,
    };
    let engine = Engine::open_with(
        EngineConfig {
            data_dir: dir.path().join("engine"),
            server_url: url,
            app: AppVersion {
                platform: Platform::Mac,
                version: "1.4.0".into(),
                build: "212".into(),
            },
            signed_in: None,
        },
        FakeServer::new().sign_in(),
        recorder.clone(),
        recorder,
        logs.clone(),
        seams,
    )
    .unwrap();

    engine.start();
    tokio::time::timeout(Duration::from_secs(10), accepted.notified())
        .await
        .expect("the live connection opens");
    let opened = || {
        let logs = logs.0.lock().unwrap();
        logs.iter().any(|l| l.contains("live connection open"))
    };
    for _ in 0..500 {
        if opened() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    engine.stop().await;

    assert!(opened());
    let logs = logs.0.lock().unwrap().clone();
    for line in &logs {
        assert!(!line.contains("pha_") && !line.contains("phr_"), "{line}");
    }
}
