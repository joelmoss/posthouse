//! A Mac with one Mailbox, whose engine syncs with the fake server, for the tests of drafts and of
//! sending them.

use std::collections::HashSet;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use posthouse_engine::engine::{
    ATTACHMENTS_KEPT, Engine, EngineConfig, Observer, Seams, SignedOutReason, SyncStatus,
    TokenSaveError, TokenStore, UPLOAD_PIECE,
};
use posthouse_engine::log::{LogLevel, Logger};
use posthouse_engine::store::{
    DraftContent, DraftPlace, FileSource, LabelChange, OpenDraft, ReplyTo, Row, Store, View,
};
use posthouse_engine::sync::AppVersion;
use posthouse_engine::sync::transport::{Method, Request, TransportError};
use posthouse_mime::{Draft, FoundFile, Quote, build_draft, read_draft, read_draft_and_files};
use posthouse_protocol::{Change, LabelRole, Message, Platform, TokenPair};
use tempfile::TempDir;
use tokio::sync::Notify;
use uuid::Uuid;

use super::{FakeServer, WallClock, problem};

#[derive(Default)]
pub struct Recorder {
    pub statuses: Mutex<Vec<SyncStatus>>,
    pub dropped: Mutex<usize>,
    /// How many times it was told that an upload had got further.
    pub uploads: Mutex<usize>,
    /// Told each time that downloads have changed.
    pub downloads: Notify,
    pub signed_out: Mutex<Option<SignedOutReason>>,
    pub logs: Mutex<Vec<String>>,
    pub changed: Notify,
}

impl Recorder {
    pub async fn until(&self, done: impl Fn() -> bool) {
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
        assert!(waited.is_ok(), "heard {:?}", self.statuses.lock().unwrap());
    }

    pub fn count(&self, idle: bool) -> usize {
        let statuses = self.statuses.lock().unwrap();
        let settled = statuses.iter().filter(|s| **s != SyncStatus::Syncing);
        settled
            .filter(|s| (**s == SyncStatus::Idle) == idle)
            .count()
    }
}

impl Observer for Recorder {
    fn views_changed(&self, _views: Vec<View>) {
        self.changed.notify_waiters();
    }
    fn status(&self, status: SyncStatus) {
        self.statuses.lock().unwrap().push(status);
        self.changed.notify_waiters();
    }
    fn uploads_changed(&self) {
        *self.uploads.lock().unwrap() += 1;
    }
    fn downloads_changed(&self) {
        self.downloads.notify_one();
    }
    fn actions_dropped(&self) {
        *self.dropped.lock().unwrap() += 1;
    }
    fn signed_out(&self, reason: SignedOutReason) {
        *self.signed_out.lock().unwrap() = Some(reason);
        self.changed.notify_waiters();
    }
}

impl TokenStore for Recorder {
    fn save(&self, _tokens: TokenPair) -> Result<(), TokenSaveError> {
        Ok(())
    }
}

impl Logger for Recorder {
    fn log(&self, _level: LogLevel, message: String) {
        self.logs.lock().unwrap().push(message);
    }
}

/// A Mac with one Mailbox, signed in and synced.
pub struct Mac {
    pub server: FakeServer,
    pub engine: Engine,
    pub recorder: Arc<Recorder>,
    pub clock: WallClock,
    pub dir: TempDir,
    pub mailbox: Uuid,
}

pub fn open(server: &FakeServer, dir: &Path, clock: &WallClock) -> (Engine, Arc<Recorder>) {
    let recorder = Arc::new(Recorder::default());
    let config = EngineConfig {
        data_dir: dir.join("engine"),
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
        clock: clock.seam(),
        log_level: LogLevel::Trace,
        upload_piece: UPLOAD_PIECE,
        attachments_kept: ATTACHMENTS_KEPT,
    };
    let (saves, observes, logs) = (recorder.clone(), recorder.clone(), recorder.clone());
    let engine = Engine::open_with(config, server.sign_in(), saves, observes, logs, seams).unwrap();
    (engine, recorder)
}

/// A server with one Mailbox.
pub fn server() -> (FakeServer, Uuid) {
    let server = FakeServer::new();
    let mailbox = server.add_mailbox();
    server.add_drafts(mailbox);
    (server, mailbox)
}

pub fn typed(text: &str) -> DraftContent {
    DraftContent {
        to: "Ada <ada@example.org>, bob".into(),
        bcc: "secret@example.org".into(),
        subject: format!("About {text}"),
        text: text.into(),
        ..DraftContent::default()
    }
}

pub fn is_put(request: &Request) -> bool {
    request.method == Method::Put
}

pub fn read(raw: &str) -> Draft {
    read_draft_and_files(raw.as_bytes()).unwrap().0
}

/// A raw message another Mac saved.
pub fn elsewhere(text: &str) -> Vec<u8> {
    let content = typed(text);
    build_draft(&Draft {
        from: "joel@example.com".into(),
        to: content.to,
        bcc: content.bcc,
        subject: content.subject,
        text: content.text,
        message_id: "elsewhere@example.com".into(),
        ..Draft::default()
    })
}

impl Mac {
    pub async fn new() -> Mac {
        let (server, mailbox) = server();
        Mac::on(&server, mailbox).await
    }

    pub async fn on(server: &FakeServer, mailbox: Uuid) -> Mac {
        let mac = Mac::signed_in(server, mailbox);
        mac.idle_after(|| mac.engine.start()).await;
        mac
    }

    /// A Mac that has yet to sync.
    pub fn signed_in(server: &FakeServer, mailbox: Uuid) -> Mac {
        let dir = tempfile::tempdir().unwrap();
        let clock = WallClock::new();
        let (engine, recorder) = open(server, dir.path(), &clock);
        Mac {
            server: server.clone(),
            engine,
            recorder,
            clock,
            dir,
            mailbox,
        }
    }

    /// What the server holds now, for a backup.
    pub fn backup(&self) -> Vec<Message> {
        let mut backup = Vec::new();
        self.server
            .edit(self.mailbox, |mailbox| backup = mailbox.messages.clone());
        backup
    }

    pub async fn open(&self, message: Uuid) -> OpenDraft {
        let opened = self.engine.open_draft(self.mailbox, message).await;
        opened.unwrap()
    }

    /// Begins a reply to this Message as `id`.
    pub async fn reply(&self, id: Uuid, message: Uuid, to: ReplyTo) -> OpenDraft {
        let begun = self.engine.begin_reply(self.mailbox, id, message, to, 0);
        begun.await.unwrap()
    }

    /// Begins to forward this Message as `id`.
    pub async fn forward(&self, id: Uuid, message: Uuid) -> OpenDraft {
        let begun = self.engine.begin_forward(self.mailbox, id, message, 0);
        begun.await.unwrap()
    }

    pub async fn after(&self, idle: bool, act: impl FnOnce()) {
        let before = self.recorder.count(idle);
        act();
        let recorder = &self.recorder;
        recorder.until(|| recorder.count(idle) > before).await;
    }

    pub async fn idle_after(&self, act: impl FnOnce()) {
        self.after(true, act).await;
    }

    pub async fn go_offline(&self) {
        self.server.set_offline(true);
        self.after(false, || self.engine.sync_now()).await;
    }

    pub async fn go_online(&self) {
        self.server.set_offline(false);
        self.idle_after(|| self.engine.network_changed()).await;
    }

    /// The app is killed: nothing stops or finishes first. Then it is opened again, and not
    /// started.
    pub async fn killed(&mut self) {
        let elsewhere = tempfile::tempdir().unwrap();
        self.engine = open(&self.server, elsewhere.path(), &self.clock).0;
        (self.engine, self.recorder) = open(&self.server, self.dir.path(), &self.clock);
    }

    pub fn store(&self) -> Arc<Store> {
        self.engine.store().unwrap()
    }

    pub async fn write(&self, id: Uuid, text: &str) {
        let content = typed(text);
        self.engine
            .write_draft(self.mailbox, id, content)
            .await
            .unwrap();
    }

    pub async fn save(&self, id: Uuid) {
        self.engine.save_draft(self.mailbox, id).await.unwrap();
    }

    /// Types into the draft, and saves it once the server can be told.
    pub async fn write_and_save(&self, id: Uuid, text: &str) {
        self.write(id, text).await;
        let idles = self.recorder.count(true);
        self.save(id).await;
        let recorder = &self.recorder;
        recorder.until(|| recorder.count(true) > idles).await;
    }

    /// Types into the draft and saves it, and waits for nothing.
    pub async fn write_and_save_as(&self, id: Uuid, text: &str) {
        self.write(id, text).await;
        self.save(id).await;
    }

    /// Types into a new draft and saves it, with nobody to tell.
    pub async fn write_and_save_offline(&self, text: &str) {
        self.write_and_save_as(Uuid::now_v7(), text).await;
    }

    pub fn view(&self, role: LabelRole) -> View {
        View {
            mailbox_id: self.mailbox,
            label_id: self.server.label(self.mailbox, role),
        }
    }

    /// The subjects a View lists.
    pub fn listed(&self, role: LabelRole) -> Vec<String> {
        let mut subjects: Vec<String> = self.rows(role).into_iter().map(|r| r.subject).collect();
        subjects.sort();
        subjects
    }

    pub fn rows(&self, role: LabelRole) -> Vec<Row> {
        self.store().rows(self.view(role), 0, 10).unwrap()
    }

    /// The Message the draft is now.
    pub fn message(&self, id: Uuid) -> Uuid {
        let state = self.store().draft_state(self.mailbox, id).unwrap();
        state.unwrap().message_id
    }

    pub fn shown(&self, message: Uuid) -> Message {
        let store = self.store();
        let thread = store.thread_of(self.mailbox, message).unwrap().unwrap();
        let mut messages = store.thread(self.mailbox, thread).unwrap().into_iter();
        messages.find(|m| m.id == message).unwrap()
    }

    /// The text of each draft on the server.
    pub fn on_server(&self) -> Vec<String> {
        let mut texts: Vec<String> = self
            .server
            .drafts(self.mailbox)
            .values()
            .map(|raw| read_draft_and_files(raw.as_bytes()).unwrap().0.text)
            .collect();
        texts.sort();
        texts
    }

    pub async fn label(&self, message: Uuid, add: LabelRole) {
        let change = LabelChange {
            message_ids: vec![message],
            add: vec![self.server.label(self.mailbox, add)],
            remove: vec![],
        };
        let done = self
            .engine
            .change_labels(self.mailbox, vec![change], None)
            .await;
        assert_eq!(done.unwrap().changes.len(), 1);
    }

    /// The saves the server has answered, as (draft, base, raw).
    pub fn saves(&self) -> Vec<(Uuid, Option<String>, String)> {
        let acted = self.server.acted(self.mailbox).into_iter();
        acted
            .filter_map(|action| match action.change {
                Change::SaveDraft {
                    message_id,
                    base_raw,
                    raw,
                    ..
                } => Some((message_id, base_raw, raw)),
                _ => None,
            })
            .collect()
    }

    /// Another Mac opens this draft and saves it, with the `Message-ID` it had.
    pub fn save_elsewhere(&self, message: Uuid, text: &str) {
        let held = read(&self.server.drafts(self.mailbox)[&message]);
        let theirs = Draft {
            message_id: held.message_id,
            ..read_draft(&elsewhere(text)).unwrap()
        };
        let raw = build_draft(&theirs);
        self.server.save_elsewhere(self.mailbox, message, &raw);
    }

    /// The `Message-ID` of each draft on the server.
    pub fn headers(&self) -> Vec<String> {
        let drafts = self.server.drafts(self.mailbox);
        let headers = drafts.values().map(|raw| read(raw).message_id);
        headers.collect()
    }

    /// The server is restored from a backup in which the Mailbox held these Messages, and the Mac
    /// hears of it.
    pub async fn restored_with(&self, messages: Vec<Message>) {
        self.restore_server(messages);
        self.idle_after(|| self.engine.refresh_mailboxes()).await;
    }

    /// The same, with nobody told.
    pub fn restore_server(&self, messages: Vec<Message>) {
        self.server.restore();
        self.server.edit(self.mailbox, |mailbox| {
            mailbox.messages = messages;
            for message in &mut mailbox.messages {
                message.version = 1;
            }
            mailbox.acted.clear();
            mailbox.uploads.clear();
            mailbox.summary.version = 2;
            mailbox.oldest = 0;
        });
    }

    pub fn place(&self, id: Uuid) -> (DraftPlace, bool) {
        let state = self.store().draft_state(self.mailbox, id).unwrap();
        let state = state.unwrap();
        (state.place, state.is_listed)
    }

    pub fn uploads(&self, method: Method) -> usize {
        let seen = self.server.requests().into_iter();
        seen.filter(|s| s.method == method && s.path.contains("/raw/"))
            .count()
    }

    pub fn unsent(&self) -> u32 {
        self.store().unsent_actions().unwrap()
    }
}

/// A message to answer, with a picture of its own.
pub fn original() -> Vec<u8> {
    "Date: Mon, 28 Dec 2026 10:04:00 +0000\r\n\
     From: Grace Hopper <grace@example.org>\r\n\
     To: joel@example.com\r\n\
     Subject: Lunch\r\n\
     Message-ID: <lunch@example.org>\r\n\
     References: <first@example.org>\r\n\
     Content-Type: multipart/related; boundary=b\r\n\r\n\
     --b\r\nContent-Type: text/html\r\n\r\n\
     <style>p{color:red}</style><p>On Friday?</p><img src=\"cid:logo\">\r\n\
     --b\r\nContent-Type: image/png\r\nContent-ID: <logo>\r\n\
     Content-Transfer-Encoding: base64\r\n\r\nYSBsb2dv\r\n--b--\r\n"
        .into()
}

/// [`original`] with these files, each a type and what it holds. The first is called `0.bin`.
pub fn with_files(files: &[(&str, &[u8])]) -> Vec<u8> {
    let raw = String::from_utf8(original()).unwrap();
    let (head, body) = raw.split_once("Content-Type: multipart/related").unwrap();
    let mut raw = format!(
        "{head}Content-Type: multipart/mixed; boundary=m\r\n\r\n\
         --m\r\nContent-Type: multipart/related{body}"
    )
    .into_bytes();
    for (at, (kind, holds)) in files.iter().enumerate() {
        let head = format!(
            "\r\n--m\r\nContent-Type: {kind}\r\n\
             Content-Disposition: attachment; filename={at}.bin\r\n\
             Content-Transfer-Encoding: base64\r\n\r\n"
        );
        raw.extend_from_slice(head.as_bytes());
        posthouse_mime::encode_lines(holds, &mut raw);
    }
    raw.extend_from_slice(b"\r\n--m--\r\n");
    raw
}

/// [`original`] as the forwards of the tests that do things at random have it, with a file, which is
/// downloaded as each begins.
pub fn original_with_file() -> Vec<u8> {
    with_files(&[("application/zip", &[7; 5000])])
}

/// What the picture in it holds.
pub const LOGO: &[u8] = b"a logo";

/// The raw message is a reply to [`original`], with all of its quote. Returns its files.
pub fn assert_quotes(raw: &[u8]) -> Vec<FoundFile> {
    let (draft, mut found) = read_draft_and_files(raw).unwrap();
    assert_eq!(draft.in_reply_to, "lunch@example.org");
    assert_eq!(draft.references, ["first@example.org", "lunch@example.org"]);
    let quote = draft.quote.unwrap();
    let line = "On 28 Dec 2026 at 10:04, Grace Hopper <grace@example.org> wrote:";
    assert!(!quote.is_forward);
    assert_eq!(quote.attribution, line);
    assert_original(&quote, &found.remove(0).decode(raw));
    found
}

/// The lines above [`original`] once it is forwarded.
pub fn forwarded_header() -> &'static str {
    "---------- Forwarded message ----------\n\
     From: Grace Hopper <grace@example.org>\n\
     Date: 28 Dec 2026 at 10:04\n\
     Subject: Lunch\n\
     To: joel@example.com"
}

/// The raw message forwards [`original`], with all of its quote, and answers nothing. Returns its
/// files.
pub fn assert_forwards(raw: &[u8]) -> Vec<FoundFile> {
    let (draft, mut found) = read_draft_and_files(raw).unwrap();
    assert_eq!((&*draft.in_reply_to, draft.references.len()), ("", 0));
    let quote = draft.quote.unwrap();
    assert!(quote.is_forward);
    assert_eq!(quote.attribution, forwarded_header());
    assert_original(&quote, &found.remove(0).decode(raw));
    found
}

fn assert_original(quote: &Quote, picture: &[u8]) {
    assert_eq!(quote.text, "On Friday?");
    let [named] = &quote.pictures[..] else {
        panic!("{:?}", quote.pictures);
    };
    let html = format!(
        "<p style=\"color:red\">On Friday?</p><img src=\"cid:{}\">",
        named.content_id
    );
    assert_eq!(quote.html, html);
    assert_eq!(picture, LOGO);
}

/// How the texts of replies begin, in the tests that do things at random.
pub const ANSWER: &str = "answer ";
/// The same, for forwards.
pub const FORWARD: &str = "forward ";

/// What a letter with this text is about. Some replies keep the subject of what they answer, and some
/// forwards that of what they forward, which threading takes for the same.
pub fn subject_of(text: &str) -> String {
    let is_kept = text.ends_with(['0', '2', '4', '6', '8']);
    if is_kept && text.starts_with(ANSWER) {
        "Re: Lunch".into()
    } else if is_kept && text.starts_with(FORWARD) {
        "Fwd: Lunch".into()
    } else {
        format!("About {text}")
    }
}

/// Every Thread that Drafts lists has a draft to show, none shows in two of them, and none of these
/// Messages is a draft that it doesn't list.
pub fn check_listed(store: &Store, drafts: View, trash: Uuid, messages: &[Uuid]) {
    let is_draft = |m: &Message| m.labels.contains(&drafts.label_id) && !m.labels.contains(&trash);
    let wrong = || -> Option<String> {
        // Nothing is listed while its Mailbox is gone.
        let rows = store.rows(drafts, 0, 1000).ok()?;
        let mut found = HashSet::new();
        for row in &rows {
            let shown = store.listed_message(drafts, row.thread_id).ok()?;
            let thread = store.thread(drafts.mailbox_id, row.thread_id).ok()?;
            if !thread.iter().any(|m| Some(m.id) == shown && is_draft(m)) {
                return Some(format!("nothing to show in {}: {shown:?}", row.thread_id));
            }
            if let Some(twice) = thread.iter().find(|m| !found.insert(m.id)) {
                return Some(format!("{} is in two Threads", twice.id));
            }
        }
        for message in messages {
            let Some(id) = store.thread_of(drafts.mailbox_id, *message).ok()? else {
                continue;
            };
            let thread = store.thread(drafts.mailbox_id, id).ok()?;
            let mut held = thread.iter().filter(|m| m.id == *message);
            if held.any(is_draft) && !rows.iter().any(|row| row.thread_id == id) {
                return Some(format!("{message} isn't listed in {id}"));
            }
        }
        None
    };
    // A write may be under way on a thread of its own, but what it gets wrong stays so.
    for _ in 0..50 {
        if wrong().is_none() {
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(wrong(), None);
}

/// The files that a draft with this text has in the tests that do things at random, in order: the
/// same for the same text, so that whatever is found with the text can be told to be all of it and
/// no other's. A few are too large for the server to take in one part.
pub fn files_for(text: &str) -> Vec<(String, Vec<u8>)> {
    let seed = text.bytes().fold(7, |seed: u64, byte| {
        seed.wrapping_mul(31).wrapping_add(u64::from(byte))
    });
    let mut random = fastrand::Rng::with_seed(seed);
    let count = [0, 0, 1, 1, 2, 3][random.usize(..6)];
    let file = |n| {
        let len = [0, 10, 300, 300, 5000, 5000, 5000, 90_000][random.usize(..8)];
        // Some are attached to more than one draft.
        let mut holds = fastrand::Rng::with_seed(random.u64(..40) + len);
        let holds = (0..len).map(|_| holds.u8(..)).collect();
        (format!("{n} of {text}.pdf"), holds)
    };
    (0..count).map(file).collect()
}

/// What a raw message of a draft says, once it has been seen to have the files that go with that
/// text, and its quote if it is a reply or a forward.
pub fn read_with_files(raw: &[u8]) -> Draft {
    let (draft, mut found) = read_draft_and_files(raw).unwrap();
    if draft.text.starts_with(ANSWER) {
        found = assert_quotes(raw);
    } else if draft.text.starts_with(FORWARD) {
        found = assert_forwards(raw);
    } else {
        assert_eq!(draft.quote, None);
    }
    let expected = files_for(&draft.text);
    let names: Vec<&str> = found.iter().map(|found| &*found.file.name).collect();
    let expected_names: Vec<&str> = expected.iter().map(|(name, _)| &**name).collect();
    assert_eq!(names, expected_names);
    for (found, (name, holds)) in found.iter().zip(&expected) {
        assert!(found.decode(raw) == *holds, "{name} is as it was");
    }
    draft
}

impl Mac {
    /// Gives a draft that has just been typed in the files that go with its text, and takes out any
    /// others.
    pub async fn attach_files_for(&self, mailbox: Uuid, id: Uuid, text: &str) {
        let before = self.store().draft_files(mailbox, id).unwrap();
        for file in &before {
            self.engine.remove_file(mailbox, id, file.id).await.unwrap();
        }
        for (name, holds) in files_for(text) {
            let kind = "application/pdf".to_owned();
            let source = FileSource::Bytes(holds);
            let attaching = self.engine.attach_file(mailbox, id, name, kind, source);
            attaching.await.unwrap();
        }
        if let Some(file) = before.first() {
            // Put back by mistake, and taken out again. It isn't here if the draft had been sent.
            if self.engine.restore_file(mailbox, id, file.id).await.is_ok() {
                self.engine.remove_file(mailbox, id, file.id).await.unwrap();
            }
        }
        if text.len().is_multiple_of(2) {
            self.engine.forget_removed_files(id).await.unwrap();
        }
    }

    /// Every file that a draft has here is there, as it was attached. A sync can let the draft go
    /// as this looks, once the server has it.
    pub fn check_files(&self, mailbox: Uuid, id: Uuid, text: &str) {
        let store = self.store();
        let files = store.draft_files(mailbox, id).unwrap().into_iter();
        let found = files.map(|file| {
            let path = store.file_path(mailbox, id, file.id).unwrap();
            (file.name, path.and_then(|path| std::fs::read(path).ok()))
        });
        let found: Vec<_> = found.collect();
        if store.draft_state(mailbox, id).unwrap().is_none() {
            return;
        }
        let expected = files_for(text).into_iter();
        let expected: Vec<_> = expected.map(|(name, holds)| (name, Some(holds))).collect();
        assert!(found == expected, "the files of {text} are as they were");
    }

    /// How many files are kept here for drafts.
    pub fn kept_files(&self) -> usize {
        let dir = self.dir.path().join("engine/attachments");
        std::fs::read_dir(dir).map_or(0, |files| files.count())
    }
}

/// The connection goes before an answer comes.
pub fn cut() -> TransportError {
    TransportError("cut".into())
}

impl Mac {
    /// Two windows that came to write the same draft, since the server kept the first one's text as
    /// it and the second was opened from that. Returns both, and that Message. The Mac is offline.
    pub async fn two_windows(&self) -> (Uuid, Uuid, Uuid) {
        self.two_windows_on(typed("mine")).await
    }

    /// The same, with this in both.
    pub async fn two_windows_on(&self, content: DraftContent) -> (Uuid, Uuid, Uuid) {
        let text = content.text.clone();
        let draft = Uuid::now_v7();
        self.write_and_save(draft, "start").await;
        let original = self.message(draft);
        self.save_elsewhere(original, "theirs");
        self.server.lose_next_results();
        // The answer is lost, and the save doesn't go again until a pull has brought the copy.
        let asked = AtomicUsize::new(0);
        let second = move |r: &Request| {
            r.method == Method::Head && asked.fetch_add(1, Ordering::SeqCst) == 1
        };
        self.server
            .fail_next(second, Ok(problem(502, "bad-gateway", None)));
        let writing = self.engine.write_draft(self.mailbox, draft, content);
        writing.await.unwrap();
        let failed = self.recorder.count(false);
        self.save(draft).await;
        let recorder = &self.recorder;
        recorder.until(|| recorder.count(false) > failed).await;
        self.engine.sync_now();
        let copy = || {
            let drafts = self.server.drafts(self.mailbox);
            let mut copies = drafts.iter().filter(|(_, raw)| read(raw).text == text);
            copies.next().map(|(id, _)| *id)
        };
        let shows =
            || copy().is_some_and(|id| self.store().thread(self.mailbox, id).unwrap().len() == 1);
        self.recorder.until(shows).await;
        let copy = copy().unwrap();
        let second = self.open(copy).await.id;
        assert_ne!(second, draft);
        self.recorder.until(|| self.message(draft) == copy).await;
        self.go_offline().await;
        (draft, second, copy)
    }
}
