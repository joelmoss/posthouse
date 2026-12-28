//! Message bodies, through the engine's public API against a fake server
//! (docs/engine.md, "Bodies").

mod support;

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use posthouse_engine::engine::{
    ATTACHMENTS_KEPT, BODIES_DIR, Engine, EngineConfig, EngineError, Observer, Seams,
    SignedOutReason, SyncStatus, TokenSaveError, TokenStore, UPLOAD_PIECE,
};
use posthouse_engine::log::{LogLevel, Logger};
use posthouse_engine::store::{DraftContent, LabelChange, Unwanted, View};
use posthouse_engine::sync::AppVersion;
use posthouse_protocol::{LabelRole, Message, Platform, TokenPair};
use support::{FakeServer, problem, to};
use tempfile::TempDir;
use tokio::sync::Notify;
use tokio::time::Instant;
use uuid::Uuid;

const DAY: Duration = Duration::from_secs(24 * 60 * 60);

/// The observer, token store and logger, keeping the statuses heard.
#[derive(Default)]
struct Recorder {
    statuses: Mutex<Vec<SyncStatus>>,
    changed: Notify,
}

impl Recorder {
    /// Waits until `done` holds for the statuses heard.
    async fn wait_for(&self, done: impl Fn(&[SyncStatus]) -> bool) {
        loop {
            let changed = self.changed.notified();
            if done(&self.statuses.lock().unwrap()) {
                return;
            }
            changed.await;
        }
    }

    /// Waits for the `n`th time the engine goes idle.
    async fn idle(&self, n: usize) {
        self.wait_for(|s| s.iter().filter(|s| **s == SyncStatus::Idle).count() >= n)
            .await;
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
    fn log(&self, _level: LogLevel, _message: String) {}
}

struct Harness {
    server: FakeServer,
    engine: Engine,
    recorder: Arc<Recorder>,
    dir: TempDir,
    mailbox: Uuid,
    inbox: Uuid,
}

impl Harness {
    fn bodies(&self) -> PathBuf {
        self.dir.path().join("engine").join(BODIES_DIR)
    }

    fn has_file(&self, message: &Message) -> bool {
        self.bodies().join(&message.raw).exists()
    }

    /// The names of the files in the bodies folder, sorted.
    fn files(&self) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(self.bodies())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    /// The downloads of the Message's raw message so far.
    fn downloads(&self, message: &Message) -> usize {
        self.server.requests_to(&raw_path(message)).len()
    }

    /// The raw downloads so far, by the hash asked for, in order.
    fn download_order(&self) -> Vec<String> {
        self.server
            .requests()
            .into_iter()
            .filter_map(|s| s.path.split("/raw/").nth(1).map(str::to_owned))
            .collect()
    }

    /// New mail received `ago`, whose raw message says `text`.
    fn deliver(&self, text: &str, ago: Duration) -> Message {
        self.server.deliver_raw(
            self.mailbox,
            &plain(text),
            SystemTime::now() - ago,
            &[self.inbox],
        )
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
    )
    .unwrap();
    Harness {
        server,
        engine,
        recorder,
        dir,
        mailbox,
        inbox,
    }
}

fn raw_path(message: &Message) -> String {
    format!("/raw/{}", message.raw)
}

/// A plain-text raw message.
fn plain(text: &str) -> Vec<u8> {
    format!(
        "From: Ann <ann@example.org>\r\nTo: joel@example.com\r\nSubject: Hi\r\n\
         Content-Type: text/plain; charset=utf-8\r\n\r\n{text}\r\n"
    )
    .into_bytes()
}

/// An HTML raw message with a logo shown by `cid:`, as part 2.
fn with_logo() -> Vec<u8> {
    b"From: Ann <ann@example.org>\r\nTo: joel@example.com\r\nSubject: Logo\r\n\
      MIME-Version: 1.0\r\nContent-Type: multipart/related; boundary=\"b\"\r\n\r\n\
      --b\r\nContent-Type: text/html; charset=utf-8\r\n\r\n\
      <p>Our logo</p><img src=\"cid:Logo@Example.com\">\r\n\
      --b\r\nContent-Type: image/gif\r\nContent-ID: <logo@example.com>\r\n\
      Content-Transfer-Encoding: base64\r\n\r\n\
      R0lGODlhAQABAIAAAAAAAP///yH5BAEAAAAALAAAAAABAAEAAAIBRAA7\r\n--b--\r\n"
        .to_vec()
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

#[tokio::test(start_paused = true)]
async fn body_downloads_a_raw_message_once_then_reads_its_file() {
    let h = harness();
    // Too old for prefetch to fetch it first.
    let message = h.deliver("See you Thursday", 40 * DAY);
    h.start().await;
    assert_eq!(h.downloads(&message), 0);

    let first = h.engine.body(h.mailbox, message.id, false).await.unwrap();
    let second = h.engine.body(h.mailbox, message.id, false).await.unwrap();

    assert!(first.html.contains("See you Thursday"));
    assert!(!first.has_remote_content);
    assert_eq!(second, first);
    assert_eq!(h.downloads(&message), 1);
    assert_eq!(h.files(), std::slice::from_ref(&message.raw));
}

#[tokio::test(start_paused = true)]
async fn a_body_shows_its_inline_parts_by_the_part_number_part_serves() {
    let h = harness();
    let message = h.server.deliver_raw(
        h.mailbox,
        &with_logo(),
        SystemTime::now() - 40 * DAY,
        &[h.inbox],
    );
    let other = h.deliver("Another", 40 * DAY);
    h.start().await;

    let body = h.engine.body(h.mailbox, message.id, false).await.unwrap();
    let logo = h
        .engine
        .part(h.mailbox, message.id, "2".into())
        .await
        .unwrap();

    assert!(
        body.html
            .contains(&format!("posthouse-part://{}/2", message.id)),
        "{}",
        body.html
    );
    assert_eq!(logo.content_type, "image/gif");
    assert_eq!(&logo.bytes[..6], b"GIF89a");
    // Only the Message named is read.
    assert_eq!(
        h.engine.part(h.mailbox, other.id, "2".into()).await,
        Err(EngineError::NotFound)
    );
    assert_eq!(
        h.engine.part(h.mailbox, Uuid::now_v7(), "2".into()).await,
        Err(EngineError::NotFound)
    );
}

#[tokio::test(start_paused = true)]
async fn two_calls_for_one_body_share_its_download() {
    let h = harness();
    let message = h.deliver("Shared", 40 * DAY);
    h.start().await;
    let (arrived, release) = h.server.gate(to(leak(raw_path(&message))));

    let (first, second, ()) = tokio::join!(
        h.engine.body(h.mailbox, message.id, false),
        h.engine.body(h.mailbox, message.id, true),
        async {
            arrived.await.unwrap();
            // Let the second call find the download on its way.
            tokio::time::sleep(Duration::from_secs(1)).await;
            release.send(()).unwrap();
        },
    );

    assert!(first.unwrap().html.contains("Shared"));
    assert!(second.unwrap().html.contains("Shared"));
    assert_eq!(h.downloads(&message), 1);
}

#[tokio::test(start_paused = true)]
async fn bytes_that_dont_match_the_hash_leave_no_file_and_the_next_call_fetches_again() {
    let h = harness();
    let message = h.deliver("The real one", 40 * DAY);
    h.server.serve_raw(&message.raw, &plain("Something else"));
    h.start().await;

    let mismatched = h.engine.body(h.mailbox, message.id, false).await;

    assert!(
        matches!(mismatched, Err(EngineError::Bug { .. })),
        "{mismatched:?}"
    );
    assert!(h.files().is_empty(), "{:?}", h.files());

    h.server.serve_raw(&message.raw, &plain("The real one"));
    let body = h.engine.body(h.mailbox, message.id, false).await.unwrap();

    assert!(body.html.contains("The real one"));
    assert_eq!(h.downloads(&message), 2);
    assert_eq!(h.files(), std::slice::from_ref(&message.raw));
}

#[tokio::test(start_paused = true)]
async fn a_download_cut_off_resumes_from_where_it_stopped() {
    let h = harness();
    let message = h.deliver(&"A long message. ".repeat(40), 40 * DAY);
    h.start().await;
    h.server.cut_next(to(leak(raw_path(&message))), 200);

    let cut_off = h.engine.body(h.mailbox, message.id, false).await;

    assert_eq!(cut_off, Err(EngineError::Offline));
    assert!(!h.has_file(&message));
    let partial = h.bodies().join(format!("{}.part", message.raw));
    assert_eq!(std::fs::metadata(&partial).unwrap().len(), 200);

    let body = h.engine.body(h.mailbox, message.id, false).await.unwrap();

    assert!(body.html.contains("A long message."));
    let ranges: Vec<_> = h
        .server
        .requests_to(&raw_path(&message))
        .into_iter()
        .map(|s| s.range)
        .collect();
    assert_eq!(ranges, [None, Some("bytes=200-".into())]);
    assert_eq!(h.files(), std::slice::from_ref(&message.raw));
}

#[tokio::test(start_paused = true)]
async fn with_the_transport_offline_a_cached_body_still_returns() {
    let h = harness();
    let cached = h.deliver("Cached", 40 * DAY);
    let not_cached = h.deliver("Not cached", 40 * DAY);
    h.start().await;
    h.engine.body(h.mailbox, cached.id, false).await.unwrap();

    h.server.set_offline(true);

    let body = h.engine.body(h.mailbox, cached.id, false).await.unwrap();
    assert!(body.html.contains("Cached"));
    assert_eq!(
        h.engine.body(h.mailbox, not_cached.id, false).await,
        Err(EngineError::Offline)
    );
    assert_eq!(
        h.engine.body(h.mailbox, Uuid::now_v7(), false).await,
        Err(EngineError::NotFound)
    );
}

#[tokio::test(start_paused = true)]
async fn after_first_sync_bodies_from_the_last_30_days_are_prefetched() {
    let h = harness();
    let recent = h.deliver("Ten days ago", 10 * DAY);
    let old = h.deliver("Forty days ago", 40 * DAY);

    h.start().await;
    until("the recent body is cached", || h.has_file(&recent)).await;

    assert!(!h.has_file(&old));
    assert_eq!(h.downloads(&old), 0);
    // Cached: no second download.
    h.engine.body(h.mailbox, recent.id, false).await.unwrap();
    assert_eq!(h.downloads(&recent), 1);
}

#[tokio::test(start_paused = true)]
async fn prefetch_runs_newest_first_two_at_a_time_and_body_jumps_the_queue() {
    let h = harness();
    let a = h.deliver("A", DAY);
    let b = h.deliver("B", 2 * DAY);
    let c = h.deliver("C", 3 * DAY);
    let d = h.deliver("D", 4 * DAY);
    let (a_arrived, a_release) = h.server.gate(to(leak(raw_path(&a))));
    let (b_arrived, b_release) = h.server.gate(to(leak(raw_path(&b))));

    h.start().await;
    a_arrived.await.unwrap();
    b_arrived.await.unwrap();

    let body = h.engine.body(h.mailbox, d.id, false).await.unwrap();

    assert!(body.html.contains('D'));
    // The two newest start together, so which asks first is up to the file
    // calls before each request.
    let newest = |mut order: Vec<String>| {
        order[..2].sort();
        order
    };
    let mut a_and_b = [a.raw.clone(), b.raw.clone()];
    a_and_b.sort();
    assert_eq!(
        newest(h.download_order()),
        [a_and_b[0].clone(), a_and_b[1].clone(), d.raw.clone()]
    );

    a_release.send(()).unwrap();
    b_release.send(()).unwrap();
    until("every body is cached", || {
        [&a, &b, &c, &d].iter().all(|m| h.has_file(m))
    })
    .await;
    assert_eq!(
        newest(h.download_order()),
        [
            a_and_b[0].clone(),
            a_and_b[1].clone(),
            d.raw.clone(),
            c.raw.clone()
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn prefetch_waits_while_the_loop_backs_off() {
    let h = harness();
    let a = h.deliver("A", DAY);
    let b = h.deliver("B", 2 * DAY);
    let c = h.deliver("C", 3 * DAY);
    let (a_arrived, a_release) = h.server.gate(to(leak(raw_path(&a))));
    let (b_arrived, b_release) = h.server.gate(to(leak(raw_path(&b))));
    h.start().await;
    a_arrived.await.unwrap();
    b_arrived.await.unwrap();

    h.server
        .fail_next(to("/changes"), Ok(problem(503, "unavailable", Some(60))));
    h.engine.sync_now();
    h.recorder
        .wait_for(|s| matches!(s.last(), Some(SyncStatus::Offline { .. })))
        .await;
    let backed_off = Instant::now();
    a_release.send(()).unwrap();
    b_release.send(()).unwrap();
    until("the held bodies are cached", || {
        h.has_file(&a) && h.has_file(&b)
    })
    .await;
    tokio::time::sleep(Duration::from_secs(30)).await;
    assert_eq!(h.downloads(&c), 0, "prefetch went on while backing off");

    h.recorder.idle(2).await;
    until("the last body is cached", || h.has_file(&c)).await;

    let fetched = &h.server.requests_to(&raw_path(&c))[0];
    assert!(fetched.at >= backed_off + Duration::from_secs(60));
}

#[tokio::test(start_paused = true)]
async fn a_resync_deletes_the_bodies_no_message_refers_to() {
    let h = harness();
    let kept = h.deliver("Kept", 40 * DAY);
    let lost = h.deliver("Lost", 40 * DAY);
    h.start().await;
    h.engine.body(h.mailbox, kept.id, false).await.unwrap();
    h.engine.body(h.mailbox, lost.id, false).await.unwrap();
    assert_eq!(h.files().len(), 2);

    h.server.delete(h.mailbox, lost.id);
    h.server.expire_changes(h.mailbox);
    h.engine.sync_now();
    h.recorder.idle(2).await;

    assert_eq!(h.files(), std::slice::from_ref(&kept.raw));
}

#[tokio::test(start_paused = true)]
async fn removing_a_mailbox_deletes_its_bodies() {
    let h = harness();
    let other = h.server.add_mailbox();
    let other_inbox = h.server.label(other, LabelRole::Inbox);
    let kept = h.deliver("Kept", 40 * DAY);
    let gone = h.server.deliver_raw(
        other,
        &plain("Gone"),
        SystemTime::now() - 40 * DAY,
        &[other_inbox],
    );
    h.start().await;
    h.engine.body(h.mailbox, kept.id, false).await.unwrap();
    h.engine.body(other, gone.id, false).await.unwrap();

    h.server.remove_mailbox(other);
    h.engine.refresh_mailboxes();
    h.recorder.idle(2).await;

    assert_eq!(h.files(), std::slice::from_ref(&kept.raw));
    assert_eq!(
        h.engine.body(other, gone.id, false).await,
        Err(EngineError::NotFound)
    );
}

#[tokio::test(start_paused = true)]
async fn a_file_no_message_refers_to_is_deleted_once_synced_and_a_partial_one_in_use_is_kept() {
    let h = harness();
    let kept = h.deliver("Kept", 40 * DAY);
    std::fs::write(h.bodies().join("0".repeat(64)), b"left by a crash").unwrap();
    std::fs::write(h.bodies().join(format!("{}.part", "1".repeat(64))), b"cut").unwrap();
    std::fs::write(h.bodies().join(format!("{}.part", kept.raw)), b"From").unwrap();

    h.start().await;

    // The partial file of a Message's raw message stays, to resume.
    assert_eq!(h.files(), [format!("{}.part", kept.raw)]);
}

/// A `'static` copy of a path, for `to`.
fn leak(path: String) -> &'static str {
    Box::leak(path.into_boxed_str())
}

/// What the server passes over is shown again, and its body with it.
#[tokio::test(start_paused = true)]
async fn a_message_deleted_for_good_here_has_no_body_until_the_server_passes_it_over() {
    let h = harness();
    let trash = h.server.label(h.mailbox, LabelRole::Trash);
    let ago = SystemTime::now() - DAY;
    let raw = with_logo();
    let message = h.server.deliver_raw(h.mailbox, &raw, ago, &[trash]);
    h.start().await;
    let body = || h.engine.body(h.mailbox, message.id, false);
    let part = || h.engine.part(h.mailbox, message.id, "2".into());
    body().await.unwrap();
    part().await.unwrap();
    h.server.set_offline(true);

    let unwanted = Unwanted {
        message_id: message.id,
        draft: None,
    };
    let deleted = h
        .engine
        .delete_forever(h.mailbox, vec![unwanted], vec![])
        .await;

    assert_eq!(deleted.unwrap(), [message.id]);
    assert!(matches!(body().await, Err(EngineError::NotFound)));
    assert!(matches!(part().await, Err(EngineError::NotFound)));
    // Another Device takes it out of Trash first.
    h.server.edit(h.mailbox, |mailbox| {
        let version = mailbox.bump();
        let mut messages = mailbox.messages.iter_mut();
        let message = messages.find(|held| held.id == message.id).unwrap();
        message.labels = vec![h.inbox];
        message.version = version;
    });
    h.server.set_offline(false);
    h.engine.sync_now();
    let store = h.engine.store().unwrap();
    until("the delete is answered", || {
        store.mailboxes_waiting().unwrap().is_empty()
    })
    .await;
    body().await.unwrap();
    part().await.unwrap();
    assert_eq!(h.downloads(&message), 1, "its file was kept");
}

/// Its save has yet to go, so the server has never had it.
#[tokio::test(start_paused = true)]
async fn an_unsent_draft_deleted_for_good_has_no_body_until_it_is_saved_again() {
    let h = harness();
    h.server.add_drafts(h.mailbox);
    h.start().await;
    h.server.set_offline(true);
    let draft = Uuid::now_v7();
    let write = async |text: &str| {
        let content = DraftContent {
            text: text.into(),
            ..DraftContent::default()
        };
        let written = h.engine.write_draft(h.mailbox, draft, content).await;
        written.unwrap();
        h.engine.save_draft(h.mailbox, draft).await.unwrap();
    };
    write("first").await;
    let store = h.engine.store().unwrap();
    let state = || store.draft_state(h.mailbox, draft).unwrap().unwrap();
    let message = state().message_id;
    let body = || h.engine.body(h.mailbox, message, false);
    let part = || h.engine.part(h.mailbox, message, "1".into());
    assert!(body().await.unwrap().html.contains("first"));
    part().await.unwrap();

    let trash = h.server.label(h.mailbox, LabelRole::Trash);
    let binned = LabelChange {
        message_ids: vec![message],
        add: vec![trash],
        remove: vec![],
    };
    let moving = h.engine.change_labels(h.mailbox, vec![binned], None);
    moving.await.unwrap();
    let thread = store.thread_of(h.mailbox, message).unwrap().unwrap();
    let shown = store.thread(h.mailbox, thread).unwrap().remove(0);
    let unwanted = Unwanted {
        message_id: message,
        draft: Some(shown.raw),
    };
    let deleting = h
        .engine
        .delete_forever(h.mailbox, vec![unwanted], vec![draft]);
    assert_eq!(deleting.await.unwrap(), [message]);

    assert!(matches!(body().await, Err(EngineError::NotFound)));
    assert!(matches!(part().await, Err(EngineError::NotFound)));

    write("second").await;
    let message = state().message_id;
    let body = h.engine.body(h.mailbox, message, false).await;
    assert!(body.unwrap().html.contains("second"));
}

/// The pass that deletes the Message leaves alone what is on its way, and no other comes.
#[tokio::test(start_paused = true)]
async fn a_body_that_comes_after_its_message_has_gone_leaves_no_file() {
    for is_cut_off in [false, true] {
        let h = harness();
        let message = h.deliver("Late", 40 * DAY);
        let path = leak(raw_path(&message));
        h.start().await;
        let (arrived, release) = h.server.gate_answer(to(path));
        if is_cut_off {
            h.server.cut_next(to(path), 10);
        }
        let asking = h.engine.body(h.mailbox, message.id, false);
        let meanwhile = async {
            arrived.await.unwrap();
            h.server.delete(h.mailbox, message.id);
            h.engine.sync_now();
            h.recorder.idle(2).await;
            release.send(()).unwrap();
        };
        let (body, ()) = tokio::join!(asking, meanwhile);

        assert_eq!(h.files(), [""; 0], "cut off: {is_cut_off}");
        assert!(matches!(body, Err(EngineError::NotFound)), "{body:?}");
    }
}

/// The same mail comes again, as another Message, at each moment around the end of the download.
#[tokio::test(start_paused = true)]
async fn a_body_wanted_again_as_it_comes_too_late_is_there() {
    for pauses in [None].into_iter().chain((0..30).map(Some)) {
        let h = harness();
        let raw = plain("Again");
        let ago = SystemTime::now() - 40 * DAY;
        let first = h.server.deliver_raw(h.mailbox, &raw, ago, &[h.inbox]);
        h.start().await;
        let (arrived, release) = h.server.gate_answer(to(leak(raw_path(&first))));
        let asking = h.engine.body(h.mailbox, first.id, false);
        let meanwhile = async {
            arrived.await.unwrap();
            h.server.delete(h.mailbox, first.id);
            h.engine.sync_now();
            h.recorder.idle(2).await;
            let mut release = Some(release);
            if pauses.is_some() {
                release.take().unwrap().send(()).unwrap();
            }
            let second = h.server.deliver_raw(h.mailbox, &raw, ago, &[h.inbox]);
            for _ in 0..pauses.unwrap_or(0) {
                tokio::task::yield_now().await;
                std::thread::sleep(Duration::from_micros(200));
            }
            h.engine.sync_now();
            h.recorder.idle(3).await;
            if let Some(release) = release {
                release.send(()).unwrap();
            }
            let body = h.engine.body(h.mailbox, second.id, false).await;
            assert!(body.unwrap().html.contains("Again"), "{pauses:?}");
            second
        };
        let (_, second) = tokio::join!(asking, meanwhile);

        assert!(h.has_file(&second), "{pauses:?}");
        h.engine
            .part(h.mailbox, second.id, "1".into())
            .await
            .unwrap();
    }
}
