//! The attachments of Messages against a fake server: what is downloaded and when, going on after a
//! lost connection, cancelling, and what is kept (docs/engine.md, "Attachments of a Message").

mod support;

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use posthouse_engine::engine::{
    ATTACHMENTS_DIR, ATTACHMENTS_KEPT, AttachmentDownload, AttachmentId, BODIES_DIR, Engine,
    EngineConfig, EngineError, Observer, Seams, SignedOutReason, SyncStatus, TokenSaveError,
    TokenStore, UPLOAD_PIECE,
};
use posthouse_engine::log::{LogLevel, Logger};
use posthouse_engine::store::{DraftContent, FileSource, View};
use posthouse_engine::sync::AppVersion;
use posthouse_protocol::{LabelRole, Message, Platform, TokenPair};
use support::{FakeServer, problem, to};
use tempfile::TempDir;
use tokio::sync::Notify;
use uuid::Uuid;

#[derive(Default)]
struct Recorder {
    idles: Mutex<usize>,
    logged: Mutex<Vec<String>>,
    signed_out: Mutex<Vec<SignedOutReason>>,
    saved: Mutex<Vec<TokenPair>>,
    /// What was under way each time the downloads changed.
    heard: Mutex<Vec<Vec<AttachmentDownload>>>,
    engine: Mutex<std::sync::Weak<Engine>>,
    changed: Notify,
}

impl Observer for Recorder {
    fn views_changed(&self, _: Vec<View>) {}
    fn status(&self, status: SyncStatus) {
        if status == SyncStatus::Idle {
            *self.idles.lock().unwrap() += 1;
            self.changed.notify_waiters();
        }
    }
    fn downloads_changed(&self) {
        if let Some(engine) = self.engine.lock().unwrap().upgrade() {
            let under_way = engine.attachment_downloads();
            self.heard.lock().unwrap().push(under_way);
        }
        self.changed.notify_waiters();
    }
    fn actions_dropped(&self) {}
    fn signed_out(&self, reason: SignedOutReason) {
        self.signed_out.lock().unwrap().push(reason);
    }
}

impl TokenStore for Recorder {
    fn save(&self, tokens: TokenPair) -> Result<(), TokenSaveError> {
        self.saved.lock().unwrap().push(tokens);
        Ok(())
    }
}

impl Logger for Recorder {
    fn log(&self, _: LogLevel, message: String) {
        self.logged.lock().unwrap().push(message);
    }
}

struct Harness {
    server: FakeServer,
    engine: Arc<Engine>,
    recorder: Arc<Recorder>,
    dir: Arc<TempDir>,
    mailbox: Uuid,
    inbox: Uuid,
}

fn harness(kept: u64) -> Harness {
    let server = FakeServer::new();
    let mailbox = server.add_mailbox();
    server.add_drafts(mailbox);
    let inbox = server.label(mailbox, LabelRole::Inbox);
    open(
        server,
        Arc::new(tempfile::tempdir().unwrap()),
        mailbox,
        inbox,
        kept,
    )
}

fn open(server: FakeServer, dir: Arc<TempDir>, mailbox: Uuid, inbox: Uuid, kept: u64) -> Harness {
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
        clock: Arc::new(SystemTime::now),
        log_level: LogLevel::Trace,
        upload_piece: UPLOAD_PIECE,
        attachments_kept: kept,
    };
    let engine = Engine::open_with(
        config,
        server.sign_in(),
        recorder.clone(),
        recorder.clone(),
        recorder.clone(),
        seams,
    );
    let engine = Arc::new(engine.unwrap());
    *recorder.engine.lock().unwrap() = Arc::downgrade(&engine);
    Harness {
        server,
        engine,
        recorder,
        dir,
        mailbox,
        inbox,
    }
}

impl Harness {
    /// Mail with these files, each a name and what it holds.
    fn deliver(&self, files: &[(&str, &[u8])]) -> Message {
        let received_at = SystemTime::now() - Duration::from_secs(60);
        self.server
            .deliver_raw(self.mailbox, &mail(files), received_at, &[self.inbox])
    }

    /// Syncs until all is here that comes by itself.
    async fn sync(&self) {
        let before = *self.recorder.idles.lock().unwrap();
        self.engine.start();
        self.engine.sync_now();
        loop {
            let changed = self.recorder.changed.notified();
            if *self.recorder.idles.lock().unwrap() > before {
                break;
            }
            changed.await;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }

    fn folder(&self) -> PathBuf {
        self.dir.path().join("engine").join(ATTACHMENTS_DIR)
    }

    fn names_in(&self, folder: &str) -> Vec<String> {
        let folder = self.dir.path().join("engine").join(folder);
        let entries = std::fs::read_dir(folder).into_iter().flatten();
        let mut names: Vec<String> = entries
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    /// Gets a copy, and returns what it holds.
    async fn copy(&self, message: &Message, part: &str) -> Result<Vec<u8>, EngineError> {
        copy(&self.engine, self.id(message, part)).await
    }

    /// Writes a draft with one file, and saves it.
    async fn draft_with(&self, holds: Vec<u8>) -> Uuid {
        let id = Uuid::now_v7();
        let content = DraftContent {
            subject: "Files".into(),
            ..DraftContent::default()
        };
        let write = self.engine.write_draft(self.mailbox, id, content);
        write.await.unwrap();
        let source = FileSource::Bytes(holds);
        let kind = "application/octet-stream".into();
        let attach = self
            .engine
            .attach_file(self.mailbox, id, "a.bin".into(), kind, source);
        attach.await.unwrap();
        self.engine.save_draft(self.mailbox, id).await.unwrap();
        id
    }

    fn id(&self, message: &Message, part: &str) -> AttachmentId {
        AttachmentId {
            mailbox_id: self.mailbox,
            message_id: message.id,
            raw: message.raw.clone(),
            part: part.into(),
        }
    }

    /// How many times this part was asked for.
    fn asks(&self, message: &Message, part: &str) -> usize {
        self.server.requests_to(&part_path(message, part)).len()
    }

    fn here(&self, message: &Message) -> Vec<String> {
        self.engine
            .attachments_here(self.mailbox, message.id, &message.raw)
            .unwrap()
    }
}

async fn copy(engine: &Engine, id: AttachmentId) -> Result<Vec<u8>, EngineError> {
    let dir = tempfile::tempdir().unwrap();
    let to = dir.path().join("Secret plans.bin");
    let copied = engine.copy_attachment(id, to.clone());
    match copied.await {
        Ok(()) => Ok(std::fs::read(to).unwrap()),
        Err(error) => {
            assert!(!to.exists(), "a copy that failed left something");
            Err(error)
        }
    }
}

fn part_path(message: &Message, part: &str) -> String {
    format!("/raw/{}/parts/{part}", message.raw)
}

fn leak(path: String) -> &'static str {
    Box::leak(path.into_boxed_str())
}

fn mail(files: &[(&str, &[u8])]) -> Vec<u8> {
    let mut raw = b"From: Ann <ann@example.org>\r\nTo: joel@example.com\r\nSubject: Files\r\n\
        Content-Type: multipart/mixed; boundary=b\r\n\r\n\
        --b\r\nContent-Type: text/plain\r\n\r\nSee attached.\r\n"
        .to_vec();
    for (name, holds) in files {
        raw.extend_from_slice(
            format!(
                "--b\r\nContent-Type: application/octet-stream; name=\"{name}\"\r\n\
                 Content-Transfer-Encoding: base64\r\n\r\n"
            )
            .as_bytes(),
        );
        posthouse_mime::encode_lines(holds, &mut raw);
        raw.extend_from_slice(b"\r\n");
    }
    raw.extend_from_slice(b"--b--\r\n");
    raw
}

/// More than opening a message downloads.
fn large(seed: u8) -> Vec<u8> {
    let bytes = (0..1_200_000_u32).map(|n| (n % 251) as u8 ^ seed);
    bytes.collect()
}

#[tokio::test(start_paused = true)]
async fn a_large_attachment_is_downloaded_only_when_it_is_asked_for() {
    let h = harness(ATTACHMENTS_KEPT);
    let holds = large(0);
    let message = h.deliver(&[("Secret plans.bin", &holds), ("a.txt", b"small")]);
    h.sync().await;

    let body = h.engine.body(h.mailbox, message.id, false).await.unwrap();
    assert!(body.html.contains("See attached."));
    let sent: usize = std::fs::metadata(
        h.dir
            .path()
            .join("engine")
            .join(BODIES_DIR)
            .join(format!("{}.shown", message.raw)),
    )
    .unwrap()
    .len() as usize;
    assert!(sent < 1000, "opening it downloaded {sent} bytes");
    assert_eq!(h.here(&message), Vec::<String>::new());
    assert_eq!(h.asks(&message, "2") + h.asks(&message, "3"), 0);

    assert_eq!(h.copy(&message, "2").await.unwrap(), holds);
    assert_eq!(h.copy(&message, "3").await.unwrap(), b"small");
    assert_eq!(h.here(&message), ["2", "3"]);
    assert_eq!(
        h.names_in(ATTACHMENTS_DIR),
        [format!("{}-2", message.raw), format!("{}-3", message.raw)]
    );

    // Here from now on, whatever the network does.
    h.server.set_offline(true);
    assert_eq!(h.copy(&message, "2").await.unwrap(), holds);
    assert_eq!(h.asks(&message, "2"), 1);
    // Nor does the web view get an empty one in its place.
    let part = h.engine.part(h.mailbox, message.id, "2".into()).await;
    assert_eq!(part, Err(EngineError::NotFound));

    let logged = h.recorder.logged.lock().unwrap().join("\n");
    assert!(!logged.contains("Secret"), "{logged}");
}

#[tokio::test(start_paused = true)]
async fn a_small_one_comes_with_its_message_and_opens_offline() {
    let h = harness(ATTACHMENTS_KEPT);
    let message = h.deliver(&[("a.txt", b"small"), ("empty", b"")]);
    h.sync().await;
    h.engine.body(h.mailbox, message.id, false).await.unwrap();
    h.server.set_offline(true);

    assert_eq!(h.here(&message), ["2", "3"]);
    assert_eq!(h.copy(&message, "2").await.unwrap(), b"small");
    assert_eq!(h.copy(&message, "3").await.unwrap(), b"");
    assert_eq!(h.asks(&message, "2"), 0);
    assert_eq!(h.copy(&message, "9").await, Err(EngineError::NotFound));
}

#[tokio::test(start_paused = true)]
async fn an_older_server_gives_the_whole_message() {
    let h = harness(ATTACHMENTS_KEPT);
    h.server.forget_bodies(true);
    let holds = large(0);
    let message = h.deliver(&[("a.bin", &holds)]);
    h.sync().await;

    let body = h.engine.body(h.mailbox, message.id, false).await.unwrap();

    assert!(body.html.contains("See attached."));
    assert_eq!(h.copy(&message, "2").await.unwrap(), holds);
    assert_eq!(h.asks(&message, "2"), 0);
}

/// Its files must all be there for it to be written on.
#[tokio::test(start_paused = true)]
async fn a_large_draft_from_elsewhere_opens_whole_after_it_was_read() {
    let elsewhere = harness(ATTACHMENTS_KEPT);
    elsewhere.sync().await;
    elsewhere.draft_with(large(0)).await;
    elsewhere.sync().await;
    let dir = Arc::new(tempfile::tempdir().unwrap());
    let (server, mailbox) = (elsewhere.server.clone(), elsewhere.mailbox);
    let h = open(server, dir, mailbox, elsewhere.inbox, ATTACHMENTS_KEPT);
    h.sync().await;
    let (id, raw) = h.server.drafts(mailbox).pop_first().unwrap();
    h.engine.body(mailbox, id, false).await.unwrap();
    let raw = support::sha256(raw.as_bytes());
    assert_eq!(h.names_in(BODIES_DIR), [format!("{raw}.shown")]);

    let opened = h.engine.open_draft(mailbox, id).await.unwrap();

    assert_eq!(opened.files[0].size, large(0).len() as u64);
    assert_eq!(h.names_in(BODIES_DIR), [raw]);
}

#[tokio::test(start_paused = true)]
async fn a_draft_written_here_gives_its_own_files() {
    let h = harness(ATTACHMENTS_KEPT);
    h.sync().await;
    h.server.set_offline(true);
    let holds = large(1);
    let id = h.draft_with(holds.clone()).await;
    let store = h.engine.store().unwrap();
    let state = store.draft_state(h.mailbox, id).unwrap().unwrap();
    let drafts = View {
        mailbox_id: h.mailbox,
        label_id: h.server.label(h.mailbox, LabelRole::Drafts),
    };
    assert!(store.rows(drafts, 0, 1).unwrap()[0].has_attachments);

    let message = store.thread_of(h.mailbox, state.message_id).unwrap();
    let message = store.thread(h.mailbox, message.unwrap()).unwrap().remove(0);
    let part = h.here(&message).pop().unwrap();
    let copied = h.copy(&message, &part).await;

    assert_eq!(copied.unwrap(), holds);
}

#[tokio::test(start_paused = true)]
async fn one_cut_off_goes_on_from_there_and_says_how_far_it_is() {
    let h = harness(ATTACHMENTS_KEPT);
    let holds = large(0);
    let message = h.deliver(&[("a.bin", &holds)]);
    h.sync().await;
    let path = leak(part_path(&message, "2"));
    h.server.cut_next(to(path), 500_000);
    h.server.cut_next(to(path), 300_000);

    assert_eq!(h.copy(&message, "2").await.unwrap(), holds);

    let asked = h.server.requests_to(path);
    let ranges: Vec<_> = asked.iter().map(|seen| seen.range.as_deref()).collect();
    assert_eq!(ranges, [None, Some("bytes=500000-"), Some("bytes=800000-")]);
    let heard = h.recorder.heard.lock().unwrap();
    let steps: Vec<_> = heard.iter().flatten().collect();
    assert!(
        steps
            .iter()
            .any(|step| step.is_waiting && step.received == 500_000)
    );
    assert!(steps.iter().all(|step| step.total == holds.len() as u64));
    assert!(heard.len() < 60, "told {} times", heard.len());
    assert!(heard.last().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn one_that_gets_no_further_gives_up_and_goes_on_when_asked_again_after_a_restart() {
    let h = harness(ATTACHMENTS_KEPT);
    let holds = large(0);
    let message = h.deliver(&[("a.bin", &holds)]);
    h.sync().await;
    let path = leak(part_path(&message, "2"));
    h.server.cut_next(to(path), 500_000);
    for _ in 0..20 {
        h.server.cut_next(to(path), 0);
    }

    assert_eq!(h.copy(&message, "2").await, Err(EngineError::Offline));
    // The first, and five more, each after a longer wait.
    assert_eq!(h.asks(&message, "2"), 6);
    assert_eq!(h.here(&message), Vec::<String>::new());

    let Harness {
        server,
        engine,
        dir,
        mailbox,
        inbox,
        ..
    } = h;
    engine.stop().await;
    drop(engine);
    server.recover();
    server.drop_cuts();
    let h = open(server, dir, mailbox, inbox, ATTACHMENTS_KEPT);
    assert_eq!(h.copy(&message, "2").await.unwrap(), holds);
    let asked = h.server.requests_to(path);
    let last = asked.last().unwrap();
    assert_eq!(last.range.as_deref(), Some("bytes=500000-"));
}

#[tokio::test(start_paused = true)]
async fn what_the_server_says_is_other_bytes_begins_again() {
    let h = harness(ATTACHMENTS_KEPT);
    let holds = large(0);
    let message = h.deliver(&[("a.bin", &holds)]);
    h.sync().await;
    let path = leak(part_path(&message, "2"));
    h.server.cut_next(to(path), 500_000);
    h.server.retag_parts();
    let retag = h.server.clone();
    let copying = h.copy(&message, "2");
    let retagging = async {
        while h.names_in(ATTACHMENTS_DIR).len() < 2 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        retag.retag_parts();
    };

    let (copied, ()) = tokio::join!(copying, retagging);

    assert_eq!(copied.unwrap(), holds);
}

#[tokio::test(start_paused = true)]
async fn each_failure_says_what_it_is() {
    let h = harness(ATTACHMENTS_KEPT);
    let holds = large(0);
    let message = h.deliver(&[("a.bin", &holds)]);
    h.sync().await;
    let path = leak(part_path(&message, "2"));

    h.server.set_offline(true);
    assert_eq!(h.copy(&message, "2").await, Err(EngineError::Offline));
    assert_eq!(h.asks(&message, "2"), 1, "it says so at once");
    h.server.set_offline(false);

    h.server
        .fail_next(to(path), Ok(problem(404, "not-found", None)));
    assert_eq!(h.copy(&message, "2").await, Err(EngineError::NotFound));
    h.server
        .fail_next(to(path), Ok(problem(403, "refused", None)));
    let refused = h.copy(&message, "2").await;
    assert!(
        matches!(refused, Err(EngineError::Bug { .. })),
        "{refused:?}"
    );
    h.server
        .fail_next(to(path), Ok(problem(503, "busy", Some(3600))));
    assert_eq!(h.copy(&message, "2").await, Err(EngineError::Offline));

    assert_eq!(h.copy(&message, "2").await.unwrap(), holds);
}

#[tokio::test(start_paused = true)]
async fn two_who_ask_for_one_share_its_download() {
    let h = harness(ATTACHMENTS_KEPT);
    let holds = large(0);
    let message = h.deliver(&[("a.bin", &holds)]);
    h.sync().await;

    let (one, two) = tokio::join!(h.copy(&message, "2"), h.copy(&message, "2"));

    assert_eq!((one.unwrap(), two.unwrap()), (holds.clone(), holds));
    assert_eq!(h.asks(&message, "2"), 1);
}

#[tokio::test(start_paused = true)]
async fn a_cancelled_download_stops_and_the_next_begins() {
    let h = harness(ATTACHMENTS_KEPT);
    let holds = large(0);
    let message = h.deliver(&[("a.bin", &holds)]);
    h.sync().await;
    let path = leak(part_path(&message, "2"));
    let (arrived, _release) = h.server.gate(to(path));

    let cancelling = async {
        arrived.await.unwrap();
        assert_eq!(h.engine.attachment_downloads().len(), 1);
        h.engine.cancel_attachment(&h.id(&message, "2"));
        assert_eq!(h.engine.attachment_downloads(), []);
        // Before the first has quite ended.
        h.copy(&message, "2").await
    };
    let (cancelled, again) = tokio::join!(h.copy(&message, "2"), cancelling);

    assert_eq!(cancelled, Err(EngineError::Cancelled));
    assert_eq!(again.unwrap(), holds);
}

/// Two Messages can have the same raw message, as in two Mailboxes.
#[tokio::test(start_paused = true)]
async fn cancelling_one_messages_leaves_anothers_going() {
    let h = harness(ATTACHMENTS_KEPT);
    let holds = large(0);
    let message = h.deliver(&[("a.bin", &holds)]);
    let twin = h.deliver(&[("a.bin", &holds)]);
    h.sync().await;
    let path = leak(part_path(&message, "2"));
    let (arrived, release) = h.server.gate(to(path));

    let cancelling = async {
        arrived.await.unwrap();
        while h.engine.attachment_downloads().len() < 2 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        h.engine.cancel_attachment(&h.id(&message, "2"));
        release.send(()).unwrap();
    };
    let (cancelled, other, ()) =
        tokio::join!(h.copy(&message, "2"), h.copy(&twin, "2"), cancelling);

    assert_eq!(cancelled, Err(EngineError::Cancelled));
    assert_eq!(other.unwrap(), holds);
    assert_eq!(h.asks(&message, "2"), 1);
}

#[tokio::test(start_paused = true)]
async fn what_was_used_longest_ago_goes_to_make_room() {
    let holds = [large(1), large(2), large(3)];
    let h = harness(2 * holds[0].len() as u64);
    let messages = [0, 1, 2].map(|n| h.deliver(&[("a.bin", &holds[n])]));
    h.sync().await;
    h.copy(&messages[0], "2").await.unwrap();
    std::thread::sleep(Duration::from_millis(5));
    h.copy(&messages[1], "2").await.unwrap();
    std::thread::sleep(Duration::from_millis(5));
    // Used again, so the second is now the oldest.
    h.copy(&messages[0], "2").await.unwrap();
    std::thread::sleep(Duration::from_millis(5));

    h.copy(&messages[2], "2").await.unwrap();

    let here = messages.each_ref().map(|m| h.here(m).len());
    assert_eq!(here, [1, 0, 1]);
}

#[tokio::test(start_paused = true)]
async fn it_goes_with_its_message_and_with_its_mailbox() {
    let h = harness(ATTACHMENTS_KEPT);
    let (first, second) = (large(1), large(2));
    let message = h.deliver(&[("a.bin", &first)]);
    let other = h.deliver(&[("b.bin", &second)]);
    h.sync().await;
    h.copy(&message, "2").await.unwrap();
    h.copy(&other, "2").await.unwrap();

    h.server.delete(h.mailbox, message.id);
    h.sync().await;
    assert_eq!(h.names_in(ATTACHMENTS_DIR), [format!("{}-2", other.raw)]);
    assert_eq!(h.copy(&message, "2").await, Err(EngineError::NotFound));

    h.server.remove_mailbox(h.mailbox);
    h.engine.refresh_mailboxes();
    h.sync().await;
    assert_eq!(h.names_in(ATTACHMENTS_DIR), Vec::<String>::new());
    assert!(h.folder().exists());
}

#[tokio::test(start_paused = true)]
async fn a_message_deleted_while_one_downloads_leaves_nothing() {
    let h = harness(ATTACHMENTS_KEPT);
    let holds = large(0);
    let message = h.deliver(&[("a.bin", &holds)]);
    h.sync().await;
    let (arrived, release) = h.server.gate(to(leak(part_path(&message, "2"))));

    let deleting = async {
        arrived.await.unwrap();
        h.server.delete(h.mailbox, message.id);
        h.sync().await;
        release.send(()).unwrap();
    };
    let (copied, ()) = tokio::join!(h.copy(&message, "2"), deleting);

    assert_eq!(copied, Err(EngineError::NotFound));
    assert_eq!(h.names_in(ATTACHMENTS_DIR), Vec::<String>::new());
}

#[tokio::test(start_paused = true)]
async fn a_revoke_that_a_download_hears_of_signs_out() {
    let h = harness(ATTACHMENTS_KEPT);
    let holds = large(0);
    let message = h.deliver(&[("a.bin", &holds)]);
    h.sync().await;

    h.server.revoke();

    assert_eq!(h.copy(&message, "2").await, Err(EngineError::SignedOut));
    assert_eq!(h.recorder.signed_out.lock().unwrap().len(), 1);
    assert!(!h.dir.path().join("engine").exists());
}

#[tokio::test(start_paused = true)]
async fn a_copy_never_replaces_a_file() {
    let h = harness(ATTACHMENTS_KEPT);
    let message = h.deliver(&[("a.bin", &large(0)), ("b.txt", b"small")]);
    let small = h.deliver(&[("b.txt", b"small")]);
    h.sync().await;
    h.engine.body(h.mailbox, small.id, false).await.unwrap();
    let to = h.dir.path().join("there");
    std::fs::write(&to, b"mine").unwrap();

    for message in [&message, &small] {
        let copied = h.engine.copy_attachment(h.id(message, "2"), to.clone());
        assert!(copied.await.is_err());
    }

    assert_eq!(std::fs::read(&to).unwrap(), b"mine");
}

// Refreshing the tokens

/// The server has taken the old refresh token by then, and revokes a Device that sends it again.
#[tokio::test(start_paused = true)]
async fn a_refresh_outlasts_the_download_it_was_for() {
    let h = harness(ATTACHMENTS_KEPT);
    let holds = large(0);
    let message = h.deliver(&[("a.bin", &holds)]);
    h.sync().await;
    h.engine.stop().await;
    h.server.expire_access_tokens();
    let (answered, release) = h.server.gate_answer(to("/auth/refresh"));

    let cancelling = async {
        answered.await.unwrap();
        h.engine.cancel_attachment(&h.id(&message, "2"));
        tokio::time::sleep(Duration::from_secs(1)).await;
        let _ = release.send(());
        tokio::time::sleep(Duration::from_secs(1)).await;
    };
    let (cancelled, ()) = tokio::join!(h.copy(&message, "2"), cancelling);

    assert_eq!(cancelled, Err(EngineError::Cancelled));
    assert_eq!(h.recorder.saved.lock().unwrap().len(), 1, "the new pair");
    assert_eq!(h.server.requests_to("/auth/refresh").len(), 1);
    assert_eq!(h.copy(&message, "2").await.unwrap(), holds);
    assert_eq!(h.server.requests_to("/auth/refresh").len(), 1);
}

/// Once the app has quit, nobody is there to keep the new pair.
#[tokio::test(start_paused = true)]
async fn stopping_waits_for_a_refresh_that_a_download_began() {
    let h = harness(ATTACHMENTS_KEPT);
    let message = h.deliver(&[("a.bin", &large(0))]);
    h.sync().await;
    h.engine.stop().await;
    h.server.expire_access_tokens();
    let (answered, release) = h.server.gate_answer(to("/auth/refresh"));

    let stopping = async {
        answered.await.unwrap();
        let mut stop = Box::pin(h.engine.stop());
        let waits = tokio::time::timeout(Duration::from_secs(1), &mut stop);
        assert!(waits.await.is_err(), "it didn't wait");
        release.send(()).unwrap();
        stop.await;
        assert_eq!(h.recorder.saved.lock().unwrap().len(), 1);
    };
    let (copied, ()) = tokio::join!(h.copy(&message, "2"), stopping);

    assert!(copied.is_ok());
}

// Opening a message with large attachments

#[tokio::test(start_paused = true)]
async fn a_large_message_whose_file_has_gone_opens_again() {
    let h = harness(ATTACHMENTS_KEPT);
    h.server.forget_bodies(true);
    let message = h.deliver(&[("a.bin", &large(0))]);
    h.sync().await;
    assert_eq!(h.names_in(BODIES_DIR), std::slice::from_ref(&message.raw));
    h.server.forget_bodies(false);
    let bodies = h.dir.path().join("engine").join(BODIES_DIR);
    std::fs::remove_file(bodies.join(&message.raw)).unwrap();

    for _ in 0..2 {
        let body = h.engine.body(h.mailbox, message.id, false).await;
        assert!(body.unwrap().html.contains("See attached."));
    }
}

/// A message whose text shows a large picture by this `cid:`, and its raw message without that.
fn with_picture(cid: &str, id: &str) -> [Vec<u8>; 2] {
    let picture = large(3);
    [&picture[..], b""].map(|holds| {
        let mut raw = format!(
            "From: Ann <ann@example.org>\r\nTo: joel@example.com\r\nSubject: Picture\r\n\
             Content-Type: multipart/related; boundary=b\r\n\r\n\
             --b\r\nContent-Type: text/html\r\n\r\n<img src=\"cid:{cid}\">\r\n\
             --b\r\nContent-Type: image/png; name=x.png\r\nContent-ID: <{id}>\r\n\
             Content-Transfer-Encoding: base64\r\n\r\n"
        )
        .into_bytes();
        posthouse_mime::encode_lines(holds, &mut raw);
        raw.extend_from_slice(b"\r\n--b--\r\n");
        raw
    })
}

/// The server lists it as an attachment, and the text shows it all the same: as it came, the server
/// read a `cid:` otherwise than the reader does.
#[tokio::test(start_paused = true)]
async fn a_picture_in_the_text_shows_though_it_is_listed_as_an_attachment() {
    for (cid, id, is_stored) in [
        ("image 1.png", "image 1.png", false),
        ("Shot (1).png", "Shot (1).png", false),
        ("a&amp;b@x", "a&b@x", false),
        ("logo%40x", "logo@x", true),
    ] {
        let h = harness(ATTACHMENTS_KEPT);
        let [raw, shown] = with_picture(cid, id);
        let received_at = SystemTime::now() - Duration::from_secs(60);
        let labels = [h.inbox];
        let message = h.server.deliver_raw(h.mailbox, &raw, received_at, &labels);
        if is_stored {
            // As one that came before `%` was read as the reader reads it.
            h.server.serve_shown(&message.raw, &shown);
            h.server.change(h.mailbox, message.id, |message| {
                message.attachments = vec![posthouse_protocol::Attachment {
                    part: "2".into(),
                    filename: Some("x.png".into()),
                    content_type: "image/png".into(),
                    size: large(3).len() as i64,
                }];
            });
        } else {
            assert_eq!(message.attachments.len(), 1, "{cid}");
        }
        h.sync().await;

        let body = h.engine.body(h.mailbox, message.id, false).await.unwrap();

        let url = format!("posthouse-part://{}/2", message.id);
        assert!(body.html.contains(&url), "{cid}: {}", body.html);
        let part = h.engine.part(h.mailbox, message.id, "2".into()).await;
        assert_eq!(part.unwrap().bytes, large(3), "{cid}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_picture_that_cant_be_had_offline_leaves_the_text_to_be_read() {
    let h = harness(ATTACHMENTS_KEPT);
    let [raw, _] = with_picture("image 1.png", "image 1.png");
    let received_at = SystemTime::now() - Duration::from_secs(60);
    let labels = [h.inbox];
    let message = h.server.deliver_raw(h.mailbox, &raw, received_at, &labels);
    h.sync().await;
    h.server.set_offline(true);

    assert!(h.engine.body(h.mailbox, message.id, false).await.is_ok());
}

/// The pass that brings the deletion leaves alone a file in use.
#[tokio::test(start_paused = true)]
async fn a_message_deleted_between_two_tries_leaves_no_part_of_it() {
    let h = harness(ATTACHMENTS_KEPT);
    let message = h.deliver(&[("a.bin", &large(0))]);
    h.sync().await;
    let path = leak(part_path(&message, "2"));
    h.server.cut_next(to(path), 500_000);
    let (first, go_on) = h.server.gate(to(path));

    let deleting = async {
        first.await.unwrap();
        let (second, release) = h.server.gate(to(path));
        go_on.send(()).unwrap();
        second.await.unwrap();
        h.server.delete(h.mailbox, message.id);
        h.sync().await;
        assert!(!h.names_in(ATTACHMENTS_DIR).is_empty());
        release.send(()).unwrap();
    };
    let (copied, ()) = tokio::join!(h.copy(&message, "2"), deleting);

    assert_eq!(copied, Err(EngineError::NotFound));
    assert_eq!(h.names_in(ATTACHMENTS_DIR), Vec::<String>::new());
}

/// Its parts are numbered anew each time it is saved.
#[tokio::test(start_paused = true)]
async fn a_file_of_a_draft_is_never_given_for_another() {
    let h = harness(ATTACHMENTS_KEPT);
    let drafts = h.server.label(h.mailbox, LabelRole::Drafts);
    let received_at = SystemTime::now() - Duration::from_secs(60);
    let (first, second) = (large(1), large(2));
    let raw = mail(&[("a.bin", &first), ("b.bin", &second)]);
    let draft = h
        .server
        .deliver_raw(h.mailbox, &raw, received_at, &[drafts]);
    h.sync().await;
    let now = mail(&[("b.bin", &second)]);
    h.server.save_elsewhere(h.mailbox, draft.id, &now);
    h.sync().await;

    assert_eq!(h.copy(&draft, "2").await, Err(EngineError::NotFound));
    assert_eq!(h.here(&draft), Vec::<String>::new());
}
