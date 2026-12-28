//! Body files against a fake server: what a download writes and deletes,
//! what `part()` reads, and a revoke seen by a download (docs/engine.md,
//! "Bodies").

mod support;

use std::path::PathBuf;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, SystemTime};

use posthouse_engine::engine::{
    ATTACHMENTS_KEPT, BODIES_DIR, Engine, EngineConfig, EngineError, Observer, Seams,
    SignedOutReason, SyncStatus, TokenSaveError, TokenStore, UPLOAD_PIECE,
};
use posthouse_engine::log::{LogLevel, Logger};
use posthouse_engine::lost_changes::{self, LostChanges};
use posthouse_engine::store::{Store, View};
use posthouse_engine::sync::AppVersion;
use posthouse_engine::sync::transport::Response;
use posthouse_protocol::{Flag, LabelRole, Message, Platform, TokenPair};
use support::{FakeServer, to};
use tempfile::TempDir;
use tokio::sync::Notify;
use uuid::Uuid;

/// Too old for prefetch: only `body()` downloads these.
const OLD: Duration = Duration::from_secs(40 * 24 * 60 * 60);

type OnLog = Box<dyn Fn(&str) + Send>;

/// The observer, token store and logger, keeping what it heard.
#[derive(Default)]
struct Recorder {
    statuses: Mutex<Vec<SyncStatus>>,
    signed_out: Mutex<Vec<SignedOutReason>>,
    /// The store, to see whether it is closed by `signed_out`.
    store: Mutex<Weak<Store>>,
    /// Handles on the store still open when `signed_out` was called.
    open_at_sign_out: Mutex<Option<usize>>,
    /// Runs with each line logged.
    on_log: Mutex<Option<OnLog>>,
    changed: Notify,
}

impl Recorder {
    /// Waits for the `n`th time the engine goes idle.
    async fn idle(&self, n: usize) {
        loop {
            let changed = self.changed.notified();
            let idle = self
                .statuses
                .lock()
                .unwrap()
                .iter()
                .filter(|s| **s == SyncStatus::Idle)
                .count();
            if idle >= n {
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
    fn signed_out(&self, reason: SignedOutReason) {
        let open = self.store.lock().unwrap().strong_count();
        *self.open_at_sign_out.lock().unwrap() = Some(open);
        self.signed_out.lock().unwrap().push(reason);
    }
}

impl TokenStore for Recorder {
    fn save(&self, _tokens: TokenPair) -> Result<(), TokenSaveError> {
        Ok(())
    }
}

impl Logger for Recorder {
    fn log(&self, _level: LogLevel, message: String) {
        if let Some(on_log) = &*self.on_log.lock().unwrap() {
            on_log(&message);
        }
    }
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
    fn data_dir(&self) -> PathBuf {
        self.dir.path().join("engine")
    }

    fn bodies(&self) -> PathBuf {
        self.data_dir().join(BODIES_DIR)
    }

    fn partial(&self, message: &Message) -> PathBuf {
        self.bodies().join(format!("{}.part", message.raw))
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

    fn downloads(&self, message: &Message) -> usize {
        self.server.requests_to(&raw_path(message)).len()
    }

    /// Old mail, whose raw message says `text`.
    fn deliver(&self, text: &str) -> Message {
        self.server.deliver_raw(
            self.mailbox,
            &plain(text),
            SystemTime::now() - OLD,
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

/// A `'static` copy of a path, for `to`.
fn leak(path: String) -> &'static str {
    Box::leak(path.into_boxed_str())
}

#[tokio::test(start_paused = true)]
async fn a_download_told_to_sign_in_again_keeps_the_store() {
    let h = harness();
    let message = h.deliver("Hello");
    h.start().await;

    h.server.restore_without_tokens();
    let answer = h.engine.body(h.mailbox, message.id, false).await;

    assert_eq!(answer, Err(EngineError::SignedOut));
    assert_eq!(
        *h.recorder.signed_out.lock().unwrap(),
        [SignedOutReason::SignInAgain]
    );
    assert!(h.data_dir().join("store.sqlite").exists());
    assert!(matches!(h.engine.store(), Err(EngineError::SignedOut)));
}

#[tokio::test(start_paused = true)]
async fn a_revoke_seen_by_a_download_signs_out_with_the_loop_idle() {
    let h = harness();
    let message = h.deliver("Hello");
    h.start().await;
    *h.recorder.store.lock().unwrap() = Arc::downgrade(&h.engine.store().unwrap());

    h.server.revoke();
    let revoked = h.engine.body(h.mailbox, message.id, false).await;

    assert_eq!(revoked, Err(EngineError::SignedOut));
    assert!(!h.data_dir().exists(), "the data directory is still there");
    assert_eq!(
        *h.recorder.signed_out.lock().unwrap(),
        [SignedOutReason::DeviceRevoked { lost: Some(0) }]
    );
    // Closed before its files went.
    assert_eq!(*h.recorder.open_at_sign_out.lock().unwrap(), Some(0));
    assert!(matches!(h.engine.store(), Err(EngineError::SignedOut)));
}

/// The app quits part-way through the delete. The loss is on the disk by then, and quitting waits
/// for the delete to end.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn quitting_during_a_delete_a_download_began_keeps_what_was_lost() {
    use std::os::unix::fs::PermissionsExt;

    let h = harness();
    let message = h.deliver("Hello");
    h.start().await;
    // So that the download is the one to hear of the revoke.
    h.engine.stop().await;
    let star = h
        .engine
        .set_flag(h.mailbox, vec![message.id], Flag::Starred, true, None);
    star.await.unwrap();
    // Some of the directory won't go, and saying so holds the delete up.
    let stuck = h.data_dir().join("stuck");
    std::fs::create_dir(&stuck).unwrap();
    std::fs::write(stuck.join("file"), "").unwrap();
    let mode = |m| std::fs::set_permissions(&stuck, std::fs::Permissions::from_mode(m));
    mode(0o555).unwrap();
    let (deleting, is_deleting) = std::sync::mpsc::channel();
    let (release, released) = std::sync::mpsc::channel::<()>();
    *h.recorder.on_log.lock().unwrap() = Some(Box::new(move |line| {
        if line.contains("couldn't delete the data directory") {
            deleting.send(()).unwrap();
            let _ = released.recv();
        }
    }));
    h.server.revoke();

    let body = h.engine.body(h.mailbox, message.id, false);
    let quit = async {
        tokio::task::spawn_blocking(move || is_deleting.recv().unwrap())
            .await
            .unwrap();
        let kept = lost_changes::read(&h.data_dir());
        let mut stop = Box::pin(h.engine.stop());
        let waits = futures::poll!(&mut stop).is_pending();
        release.send(()).unwrap();
        stop.await;
        (kept, waits)
    };
    let (_, (kept, waits)) = tokio::join!(body, quit);
    mode(0o755).unwrap();

    assert_eq!(kept, Some(LostChanges { count: Some(1) }));
    assert!(waits);
}

#[tokio::test(start_paused = true)]
async fn a_download_answered_after_a_halt_leaves_the_partial_file_alone() {
    let h = harness();
    let message = h.deliver("Hello");
    h.start().await;
    let (arrived, release) = h.server.gate(to(leak(raw_path(&message))));
    let partial = h.partial(&message);

    {
        let call = h.engine.body(h.mailbox, message.id, false);
        tokio::pin!(call);
        tokio::select! {
            outcome = &mut call => panic!("answered while held: {outcome:?}"),
            heard = arrived => heard.unwrap(),
        }
    }
    // The dropped engine's download stays on its way.
    let Harness { engine, dir, .. } = h;
    drop(engine);
    // A new engine's download, in the same folder.
    std::fs::write(&partial, b"From").unwrap();

    release.send(()).unwrap();
    tokio::time::sleep(Duration::from_secs(60)).await;

    assert_eq!(std::fs::read(&partial).unwrap(), b"From");
    let names: Vec<String> = std::fs::read_dir(partial.parent().unwrap())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names, [format!("{}.part", message.raw)]);
    drop(dir);
}

/// Told to sign in again, the engine leaves the directory to the next one, though the app may still
/// hold it.
#[tokio::test(start_paused = true)]
async fn a_download_answered_after_the_sign_in_ended_leaves_the_partial_file_alone() {
    let h = harness();
    let message = h.deliver("Hello");
    h.start().await;
    let (arrived, release) = h.server.gate(to(leak(raw_path(&message))));
    let partial = h.partial(&message);
    let mut body = std::pin::pin!(h.engine.body(h.mailbox, message.id, false));
    tokio::select! {
        outcome = &mut body => panic!("answered while held: {outcome:?}"),
        heard = arrived => heard.unwrap(),
    }

    h.server.set_user(uuid::Uuid::now_v7());
    h.engine.refresh_mailboxes();
    tokio::time::sleep(Duration::from_secs(60)).await;
    let ended = h.recorder.signed_out.lock().unwrap().clone();
    // The next engine's download, in the same folder.
    std::fs::write(&partial, b"From").unwrap();
    release.send(()).unwrap();
    let late = body.await;

    assert_eq!(ended, [SignedOutReason::SignInAgain]);
    assert_eq!(late, Err(EngineError::SignedOut));
    assert_eq!(std::fs::read(&partial).unwrap(), b"From");
    assert_eq!(h.files(), [format!("{}.part", message.raw)]);
}

#[tokio::test(start_paused = true)]
async fn a_partial_file_whose_message_is_deleted_goes_after_the_next_pass() {
    let h = harness();
    let kept = h.deliver("Kept");
    let lost = h.deliver(&"A long message. ".repeat(40));
    h.start().await;
    h.server.cut_next(to(leak(raw_path(&lost))), 200);
    assert_eq!(
        h.engine.body(h.mailbox, lost.id, false).await,
        Err(EngineError::Offline)
    );
    h.engine.body(h.mailbox, kept.id, false).await.unwrap();
    assert!(h.partial(&lost).exists());

    h.server.delete(h.mailbox, lost.id);
    h.engine.sync_now();
    h.recorder.idle(2).await;

    assert_eq!(h.files(), std::slice::from_ref(&kept.raw));
}

#[tokio::test(start_paused = true)]
async fn part_reads_only_a_cached_raw_message() {
    let h = harness();
    let message = h.deliver("Hello");
    h.start().await;

    assert_eq!(
        h.engine.part(h.mailbox, message.id, "1".into()).await,
        Err(EngineError::NotFound)
    );
    assert_eq!(h.downloads(&message), 0);

    h.engine.body(h.mailbox, message.id, false).await.unwrap();
    let part = h
        .engine
        .part(h.mailbox, message.id, "1".into())
        .await
        .unwrap();

    assert_eq!(part.content_type, "text/plain");
    assert_eq!(h.downloads(&message), 1);
}

#[tokio::test(start_paused = true)]
async fn a_resume_answered_with_the_whole_message_starts_the_file_again() {
    let h = harness();
    let text = "A long message. ".repeat(40);
    let message = h.deliver(&text);
    h.start().await;
    h.server.cut_next(to(leak(raw_path(&message))), 200);
    assert_eq!(
        h.engine.body(h.mailbox, message.id, false).await,
        Err(EngineError::Offline)
    );

    // A server that ignores `Range`.
    h.server.fail_next(
        to(leak(raw_path(&message))),
        Ok(Response {
            status: 200,
            headers: vec![("content-type".into(), "message/rfc822".into())],
            body: plain(&text),
        }),
    );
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
    assert_eq!(
        std::fs::read(h.bodies().join(&message.raw)).unwrap(),
        plain(&text)
    );
}
