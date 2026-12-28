//! Prefetch's retries and waits, and how a body shows text beside its HTML,
//! through the engine's public API against a fake server (docs/engine.md,
//! "Bodies").

mod support;

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use posthouse_engine::engine::{
    ATTACHMENTS_KEPT, BODIES_DIR, Engine, EngineConfig, Observer, Seams, SignedOutReason,
    SyncStatus, TokenSaveError, TokenStore, UPLOAD_PIECE,
};
use posthouse_engine::log::{LogLevel, Logger};
use posthouse_engine::store::View;
use posthouse_engine::sync::AppVersion;
use posthouse_engine::sync::transport::Request;
use posthouse_protocol::{LabelRole, Message, Platform, TokenPair};
use support::{FakeServer, WallClock, problem};
use tempfile::TempDir;
use tokio::sync::Notify;
use tokio::time::Instant;
use uuid::Uuid;

const DAY: Duration = Duration::from_secs(24 * 60 * 60);

/// What the engine logs once a download has ended, and only the next pass fetches the body again.
const NEXT_PASS: &str = "prefetch tries a body again next pass";

/// A message with a mailing list's footer after its `multipart/alternative`.
const LIST_FOOTER: &[u8] = include_bytes!("../../mime/tests/samples/list-footer.eml");

/// The observer, token store and logger, keeping the statuses heard and what was logged.
#[derive(Default)]
struct Recorder {
    statuses: Mutex<Vec<SyncStatus>>,
    logs: Mutex<Vec<String>>,
    changed: Notify,
}

impl Recorder {
    /// Waits for the `n`th time the engine goes idle.
    async fn idle(&self, n: usize) {
        loop {
            let changed = self.changed.notified();
            let idle = |s: &&SyncStatus| **s == SyncStatus::Idle;
            if self.statuses.lock().unwrap().iter().filter(idle).count() >= n {
                return;
            }
            changed.await;
        }
    }

    /// Waits until the engine has logged something that starts with `start`.
    async fn logged(&self, start: &str) {
        loop {
            let changed = self.changed.notified();
            if self
                .logs
                .lock()
                .unwrap()
                .iter()
                .any(|l| l.starts_with(start))
            {
                return;
            }
            changed.await;
        }
    }
}

impl Observer for Recorder {
    fn views_changed(&self, _views: Vec<View>) {}
    fn status(&self, status: SyncStatus) {
        self.statuses.lock().unwrap().push(status);
        self.changed.notify_waiters();
    }
    fn actions_dropped(&self) {}
    fn signed_out(&self, _reason: SignedOutReason) {}
}

impl TokenStore for Recorder {
    fn save(&self, _tokens: TokenPair) -> Result<(), TokenSaveError> {
        Ok(())
    }
}

impl Logger for Recorder {
    fn log(&self, _level: LogLevel, message: String) {
        self.logs.lock().unwrap().push(message);
        self.changed.notify_waiters();
    }
}

struct Harness {
    server: FakeServer,
    engine: Engine,
    recorder: Arc<Recorder>,
    dir: TempDir,
    mailbox: Uuid,
    inbox: Uuid,
    clock: WallClock,
}

impl Harness {
    fn bodies(&self) -> PathBuf {
        self.dir.path().join("engine").join(BODIES_DIR)
    }

    fn has_file(&self, message: &Message) -> bool {
        self.bodies().join(&message.raw).exists()
    }

    /// The downloads of the Message's raw message so far.
    fn downloads(&self, message: &Message) -> Vec<support::Seen> {
        self.server.requests_to(&format!("/raw/{}", message.raw))
    }

    /// The `Range` of each download of the Message's raw message so far.
    fn ranges(&self, message: &Message) -> Vec<Option<String>> {
        self.downloads(message)
            .into_iter()
            .map(|s| s.range)
            .collect()
    }

    /// New mail received a day ago, whose raw message is `raw`.
    fn deliver(&self, raw: &[u8]) -> Message {
        self.server
            .deliver_raw(self.mailbox, raw, SystemTime::now() - DAY, &[self.inbox])
    }

    async fn start(&self) {
        self.engine.start();
        self.recorder.idle(1).await;
    }
}

fn harness() -> Harness {
    let server = FakeServer::new();
    let mailbox = server.add_mailbox();
    let inbox = server.label(mailbox, LabelRole::Inbox);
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
    let clock = WallClock::new();
    let seams = Seams {
        transport: Arc::new(server.clone()),
        runtime: tokio::runtime::Handle::current(),
        jitter: Arc::new(|| 0.0),
        clock: clock.seam(),
        log_level: LogLevel::Debug,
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
        dir,
        mailbox,
        inbox,
        clock,
    }
}

/// A plain-text raw message long enough to be cut off part way.
fn long(text: &str) -> Vec<u8> {
    format!(
        "From: Ann <ann@example.org>\r\nTo: joel@example.com\r\nSubject: Hi\r\n\
         Content-Type: text/plain; charset=utf-8\r\n\r\n{}\r\n",
        text.repeat(40)
    )
    .into_bytes()
}

/// A request for the Message's raw message.
fn raw_of(message: &Message) -> impl Fn(&Request) -> bool + Send + 'static {
    let path = format!("/raw/{}", message.raw);
    move |request| request.path.ends_with(&path)
}

/// Waits, on the paused clock, until `done` holds.
async fn until(what: &str, done: impl Fn() -> bool) {
    for _ in 0..10_000 {
        if done() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("never happened: {what}");
}

/// Waits until the Message has been downloaded `n` times and the engine
/// has acted on the last answer. A download is seen as it is asked for,
/// before the engine has the answer, so a test that sleeps or wakes the Mac
/// next would otherwise do it before the engine holds prefetch.
async fn answered(h: &Harness, message: &Message, n: usize, what: &str) {
    until(what, || h.downloads(message).len() == n).await;
    // The paused clock moves on only once every task waits, so this ends
    // after the engine has handled the answer.
    tokio::time::sleep(Duration::from_millis(10)).await;
}

#[tokio::test(start_paused = true)]
async fn a_text_part_beside_the_html_shows_in_the_body_escaped_once() {
    let h = harness();
    let message = h.server.deliver_raw(
        h.mailbox,
        LIST_FOOTER,
        SystemTime::now() - 40 * DAY,
        &[h.inbox],
    );
    h.start().await;

    let body = h.engine.body(h.mailbox, message.id, false).await.unwrap();

    assert!(
        body.html.contains(
            r#"<div style="white-space: pre-wrap">Tea mailing list &lt;list@example.org&gt;"#
        ),
        "{}",
        body.html
    );
    assert!(body.html.contains("&amp;lt;stop&amp;gt;"), "{}", body.html);
}

#[tokio::test(start_paused = true)]
async fn a_partial_file_the_server_cant_resume_is_fetched_whole_on_the_next_pass() {
    let h = harness();
    let raw = long("Resume me. ");
    let message = h.deliver(&raw);
    std::fs::write(h.bodies().join(format!("{}.part", message.raw)), &raw[..10]).unwrap();
    h.server.fail_next(
        raw_of(&message),
        Ok(problem(416, "range-not-satisfiable", None)),
    );

    h.start().await;
    // Asked for isn't enough: a pass skips a body whose download hasn't ended.
    h.recorder.logged(NEXT_PASS).await;
    h.engine.sync_now();
    h.recorder.idle(2).await;
    until("the body is cached", || h.has_file(&message)).await;

    assert_eq!(h.ranges(&message), [Some("bytes=10-".into()), None]);
}

#[tokio::test(start_paused = true)]
async fn prefetch_waits_for_retry_after_even_when_a_pass_syncs_first() {
    let h = harness();
    let message = h.deliver(&long("Later. "));
    h.server.fail_next(
        raw_of(&message),
        Ok(problem(429, "rate-limited", Some(3600))),
    );

    h.start().await;
    answered(&h, &message, 1, "prefetch is told to wait").await;
    let refused = h.downloads(&message)[0].at;
    tokio::time::sleep(Duration::from_secs(10)).await;
    h.engine.sync_now();
    h.recorder.idle(2).await;
    tokio::time::sleep_until(refused + Duration::from_secs(3590)).await;

    assert_eq!(h.downloads(&message).len(), 1, "prefetch didn't wait");

    until("the body is cached", || h.has_file(&message)).await;
    assert!(h.downloads(&message)[1].at >= refused + Duration::from_secs(3600));
}

#[tokio::test(start_paused = true)]
async fn prefetch_waits_for_retry_after_though_the_message_has_gone_meanwhile() {
    let h = harness();
    let gone = h.deliver(&long("Gone. "));
    let (arrived, release) = h.server.gate(raw_of(&gone));
    h.server
        .fail_next(raw_of(&gone), Ok(problem(429, "rate-limited", Some(3600))));

    h.start().await;
    arrived.await.unwrap();
    h.server.delete(h.mailbox, gone.id);
    h.engine.sync_now();
    h.recorder.idle(2).await;
    let refused = tokio::time::Instant::now();
    release.send(()).unwrap();
    // As in `answered`, this ends after the engine has handled the answer.
    tokio::time::sleep(Duration::from_millis(10)).await;
    let next = h.deliver(&long("Next. "));
    h.engine.sync_now();
    h.recorder.idle(3).await;
    tokio::time::sleep_until(refused + Duration::from_secs(3590)).await;

    assert_eq!(h.downloads(&next).len(), 0, "prefetch didn't wait");

    until("the body is cached", || h.has_file(&next)).await;
    assert_eq!(h.downloads(&gone).len(), 1, "it was asked for again");
}

#[tokio::test(start_paused = true)]
async fn after_sleeping_past_a_retry_after_prefetch_goes_on_when_the_mac_wakes() {
    let h = harness();
    let message = h.deliver(&long("Later. "));
    h.server.fail_next(
        raw_of(&message),
        Ok(problem(429, "rate-limited", Some(3600))),
    );
    h.start().await;
    answered(&h, &message, 1, "prefetch is told to wait").await;

    h.clock.sleep_through(Duration::from_secs(2 * 60 * 60));
    let woke = tokio::time::Instant::now();
    h.engine.woke();
    until("the body is cached", || h.has_file(&message)).await;

    // Not before the wake: an Instant subtraction stops at zero.
    let retried = h.downloads(&message)[1].at;
    assert!(retried >= woke && retried - woke < Duration::from_secs(1));
}

#[tokio::test(start_paused = true)]
async fn waking_before_a_retry_after_ends_holds_prefetch_to_its_time_not_later() {
    let h = harness();
    let message = h.deliver(&long("Later. "));
    h.server.fail_next(
        raw_of(&message),
        Ok(problem(429, "rate-limited", Some(3600))),
    );
    h.start().await;
    answered(&h, &message, 1, "prefetch is told to wait").await;
    let refused = h.downloads(&message)[0].at;

    h.clock.sleep_through(Duration::from_secs(10 * 60));
    h.engine.woke();
    tokio::time::sleep_until(refused + Duration::from_secs(50 * 60)).await;
    until("the body is cached", || h.has_file(&message)).await;

    // An hour after the refusal by the wall clock: ten minutes of it asleep.
    assert_eq!(
        h.downloads(&message)[1].at,
        refused + Duration::from_secs(50 * 60)
    );
}

#[tokio::test(start_paused = true)]
async fn an_expired_holds_wall_clock_time_doesnt_outlast_a_newer_hold() {
    let h = harness();
    let message = h.deliver(&long("Later. "));
    h.server.fail_next(
        raw_of(&message),
        Ok(problem(429, "rate-limited", Some(3600))),
    );
    h.start().await;
    answered(&h, &message, 1, "prefetch is told to wait an hour").await;
    // NTP sets the clock back an hour, so the first hold's wall-clock time
    // is still ahead once it ends on tokio's clock.
    h.clock.set_back(Duration::from_secs(60 * 60));
    h.server
        .fail_next(raw_of(&message), Ok(problem(429, "rate-limited", Some(60))));
    let refused = h.downloads(&message)[0].at;
    tokio::time::sleep_until(refused + Duration::from_secs(60 * 60)).await;
    answered(&h, &message, 2, "prefetch is told to wait a minute").await;

    h.clock.sleep_through(Duration::from_secs(10 * 60));
    let woke = tokio::time::Instant::now();
    h.engine.woke();
    until("the body is cached", || h.has_file(&message)).await;

    let retried = h.downloads(&message)[2].at;
    assert!(retried >= woke && retried - woke < Duration::from_secs(1));
}

#[tokio::test(start_paused = true)]
async fn a_cut_off_prefetch_backs_off_on_its_own_and_resumes_with_range() {
    let h = harness();
    let message = h.deliver(&long("Cut off. "));
    h.server.cut_next(raw_of(&message), 100);
    h.server.cut_next(raw_of(&message), 100);

    // No pass comes after the first: prefetch goes on by itself.
    h.start().await;
    until("the body is cached", || h.has_file(&message)).await;

    assert_eq!(
        h.ranges(&message),
        [None, Some("bytes=100-".into()), Some("bytes=200-".into())]
    );
    let at: Vec<Instant> = h.downloads(&message).iter().map(|s| s.at).collect();
    // 1 second, then 2.
    assert!(at[1] >= at[0] + Duration::from_secs(1), "{at:?}");
    assert!(at[1] < at[0] + Duration::from_secs(2), "{at:?}");
    assert!(at[2] >= at[1] + Duration::from_secs(2), "{at:?}");
}

#[tokio::test(start_paused = true)]
async fn a_resume_onto_a_damaged_partial_file_is_fetched_whole_on_the_next_pass() {
    let h = harness();
    let raw = long("Damaged. ");
    let message = h.deliver(&raw);
    std::fs::write(
        h.bodies().join(format!("{}.part", message.raw)),
        b"not these",
    )
    .unwrap();

    h.start().await;
    h.recorder.logged(NEXT_PASS).await;
    h.engine.sync_now();
    h.recorder.idle(2).await;
    until("the body is cached", || h.has_file(&message)).await;

    assert_eq!(h.ranges(&message), [Some("bytes=9-".into()), None]);
}
