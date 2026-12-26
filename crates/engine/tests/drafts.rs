//! Drafts: what is typed is kept here at once, saved to the server after, and never lost
//! (docs/engine.md, "Drafts").

mod support;

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use posthouse_engine::engine::{
    Engine, EngineConfig, EngineError, Observer, Seams, SignedOutReason, SyncStatus,
    TokenSaveError, TokenStore,
};
use posthouse_engine::log::{LogLevel, Logger};
use posthouse_engine::store::{
    DraftContent, DraftPlace, DraftState, DropReason, LabelChange, OpenDraft, Row, Store, View,
};
use posthouse_engine::sync::AppVersion;
use posthouse_engine::sync::transport::{Method, Request, TransportError};
use posthouse_mime::{Draft, build_draft, read_draft};
use posthouse_protocol::{Change, Flag, LabelRole, Message, Platform, TokenPair};
use support::{FakeMailbox, FakeServer, WallClock, nth_to, problem, to};
use tempfile::TempDir;
use tokio::sync::Notify;
use uuid::Uuid;

#[derive(Default)]
struct Recorder {
    statuses: Mutex<Vec<SyncStatus>>,
    dropped: Mutex<usize>,
    signed_out: Mutex<Option<SignedOutReason>>,
    logs: Mutex<Vec<String>>,
    changed: Notify,
}

impl Recorder {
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
        assert!(waited.is_ok(), "heard {:?}", self.statuses.lock().unwrap());
    }

    fn count(&self, idle: bool) -> usize {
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
struct Mac {
    server: FakeServer,
    engine: Engine,
    recorder: Arc<Recorder>,
    clock: WallClock,
    dir: TempDir,
    mailbox: Uuid,
}

fn open(server: &FakeServer, dir: &Path, clock: &WallClock) -> (Engine, Arc<Recorder>) {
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
    };
    let (saves, observes, logs) = (recorder.clone(), recorder.clone(), recorder.clone());
    let engine = Engine::open_with(config, server.sign_in(), saves, observes, logs, seams).unwrap();
    (engine, recorder)
}

/// A server with one Mailbox.
fn server() -> (FakeServer, Uuid) {
    let server = FakeServer::new();
    let mailbox = server.add_mailbox();
    server.add_drafts(mailbox);
    (server, mailbox)
}

fn typed(text: &str) -> DraftContent {
    DraftContent {
        to: "Ada <ada@example.org>, bob".into(),
        bcc: "secret@example.org".into(),
        subject: format!("About {text}"),
        text: text.into(),
        ..DraftContent::default()
    }
}

fn is_put(request: &Request) -> bool {
    request.method == Method::Put
}

fn read(raw: &str) -> Draft {
    read_draft(raw.as_bytes()).unwrap()
}

/// A raw message another Mac saved.
fn elsewhere(text: &str) -> Vec<u8> {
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
    async fn new() -> Mac {
        let (server, mailbox) = server();
        Mac::on(&server, mailbox).await
    }

    async fn on(server: &FakeServer, mailbox: Uuid) -> Mac {
        let mac = Mac::signed_in(server, mailbox);
        mac.idle_after(|| mac.engine.start()).await;
        mac
    }

    /// A Mac that has yet to sync.
    fn signed_in(server: &FakeServer, mailbox: Uuid) -> Mac {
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
    fn backup(&self) -> Vec<Message> {
        let mut backup = Vec::new();
        self.server
            .edit(self.mailbox, |mailbox| backup = mailbox.messages.clone());
        backup
    }

    async fn open(&self, message: Uuid) -> OpenDraft {
        let opened = self.engine.open_draft(self.mailbox, message).await;
        opened.unwrap()
    }

    async fn after(&self, idle: bool, act: impl FnOnce()) {
        let before = self.recorder.count(idle);
        act();
        let recorder = &self.recorder;
        recorder.until(|| recorder.count(idle) > before).await;
    }

    async fn idle_after(&self, act: impl FnOnce()) {
        self.after(true, act).await;
    }

    async fn go_offline(&self) {
        self.server.set_offline(true);
        self.after(false, || self.engine.sync_now()).await;
    }

    async fn go_online(&self) {
        self.server.set_offline(false);
        self.idle_after(|| self.engine.network_changed()).await;
    }

    /// The app is killed: nothing stops or finishes first. Then it is opened again, and not started.
    async fn killed(&mut self) {
        let elsewhere = tempfile::tempdir().unwrap();
        self.engine = open(&self.server, elsewhere.path(), &self.clock).0;
        (self.engine, self.recorder) = open(&self.server, self.dir.path(), &self.clock);
    }

    fn store(&self) -> Arc<Store> {
        self.engine.store().unwrap()
    }

    async fn write(&self, id: Uuid, text: &str) {
        let content = typed(text);
        self.engine
            .write_draft(self.mailbox, id, content)
            .await
            .unwrap();
    }

    async fn save(&self, id: Uuid) {
        self.engine.save_draft(self.mailbox, id).await.unwrap();
    }

    /// Types into the draft, and saves it once the server can be told.
    async fn write_and_save(&self, id: Uuid, text: &str) {
        self.write(id, text).await;
        let idles = self.recorder.count(true);
        self.save(id).await;
        let recorder = &self.recorder;
        recorder.until(|| recorder.count(true) > idles).await;
    }

    /// Types into a new draft and saves it, with nobody to tell.
    async fn write_and_save_offline(&self, text: &str) {
        let draft = Uuid::now_v7();
        self.write(draft, text).await;
        self.save(draft).await;
    }

    fn view(&self, role: LabelRole) -> View {
        View {
            mailbox_id: self.mailbox,
            label_id: self.server.label(self.mailbox, role),
        }
    }

    /// The subjects a View lists.
    fn listed(&self, role: LabelRole) -> Vec<String> {
        let mut subjects: Vec<String> = self.rows(role).into_iter().map(|r| r.subject).collect();
        subjects.sort();
        subjects
    }

    fn rows(&self, role: LabelRole) -> Vec<Row> {
        self.store().rows(self.view(role), 0, 10).unwrap()
    }

    /// The Message the draft is now.
    fn message(&self, id: Uuid) -> Uuid {
        let state = self.store().draft_state(self.mailbox, id).unwrap();
        state.unwrap().message_id
    }

    fn shown(&self, message: Uuid) -> Message {
        let store = self.store();
        let thread = store.thread_of(self.mailbox, message).unwrap().unwrap();
        let mut messages = store.thread(self.mailbox, thread).unwrap().into_iter();
        messages.find(|m| m.id == message).unwrap()
    }

    /// The text of each draft on the server.
    fn on_server(&self) -> Vec<String> {
        let mut texts: Vec<String> = self
            .server
            .drafts(self.mailbox)
            .values()
            .map(|raw| read_draft(raw.as_bytes()).unwrap().text)
            .collect();
        texts.sort();
        texts
    }

    async fn label(&self, message: Uuid, add: LabelRole) {
        let change = LabelChange {
            message_ids: vec![message],
            add: vec![self.server.label(self.mailbox, add)],
            remove: vec![],
        };
        let done = self.engine.change_labels(self.mailbox, vec![change]).await;
        assert_eq!(done.unwrap().len(), 1);
    }

    /// The saves the server has answered, as (draft, base, raw).
    fn saves(&self) -> Vec<(Uuid, Option<String>, String)> {
        let acted = self.server.acted(self.mailbox).into_iter();
        acted
            .filter_map(|action| match action.change {
                Change::SaveDraft {
                    message_id,
                    base_raw,
                    raw,
                } => Some((message_id, base_raw, raw)),
                _ => None,
            })
            .collect()
    }

    /// Another Mac opens this draft and saves it, with the `Message-ID` it had.
    fn save_elsewhere(&self, message: Uuid, text: &str) {
        let held = read(&self.server.drafts(self.mailbox)[&message]);
        let theirs = Draft {
            message_id: held.message_id,
            ..read_draft(&elsewhere(text)).unwrap()
        };
        let raw = build_draft(&theirs);
        self.server.save_elsewhere(self.mailbox, message, &raw);
    }

    /// The `Message-ID` of each draft on the server.
    fn headers(&self) -> Vec<String> {
        let drafts = self.server.drafts(self.mailbox);
        let headers = drafts.values().map(|raw| read(raw).message_id);
        headers.collect()
    }

    /// The server is restored from a backup in which the Mailbox held these Messages.
    async fn restored_with(&self, messages: Vec<Message>) {
        self.server.restore();
        self.server.edit(self.mailbox, |mailbox| {
            mailbox.messages = messages;
            mailbox.acted.clear();
            mailbox.uploads.clear();
            mailbox.summary.version = 2;
            mailbox.oldest = 0;
        });
        self.idle_after(|| self.engine.refresh_mailboxes()).await;
    }

    fn place(&self, id: Uuid) -> (DraftPlace, bool) {
        let state = self.store().draft_state(self.mailbox, id).unwrap();
        let state = state.unwrap();
        (state.place, state.is_listed)
    }

    fn uploads(&self, method: Method) -> usize {
        let seen = self.server.requests().into_iter();
        seen.filter(|s| s.method == method && s.path.contains("/raw/"))
            .count()
    }

    fn unsent(&self) -> u32 {
        self.store().unsent_actions().unwrap()
    }
}

#[tokio::test(start_paused = true)]
async fn what_was_typed_outlives_the_app_being_killed_and_reaches_the_server() {
    let mut mac = Mac::new().await;
    let draft = Uuid::now_v7();
    mac.write(draft, "half a thought").await;
    assert_eq!(mac.on_server(), [""; 0], "not before it is saved");
    assert_eq!(mac.unsent(), 1);

    mac.killed().await;
    mac.idle_after(|| mac.engine.start()).await;

    assert_eq!(mac.on_server(), ["half a thought"]);
    assert_eq!(mac.listed(LabelRole::Drafts), ["About half a thought"]);
    assert_eq!(mac.unsent(), 0);
}

#[tokio::test(start_paused = true)]
async fn the_outbox_holds_only_the_last_save_of_each_draft() {
    let mac = Mac::new().await;
    mac.go_offline().await;
    let (one, two) = (Uuid::now_v7(), Uuid::now_v7());
    for text in ["o", "on", "one"] {
        mac.write(one, text).await;
        mac.save(one).await;
        mac.write(two, &format!("{text} two")).await;
        mac.save(two).await;
    }
    mac.save(one).await;
    assert_eq!(mac.unsent(), 2);
    assert_eq!(
        mac.listed(LabelRole::Drafts),
        ["About one", "About one two"]
    );

    mac.go_online().await;

    assert_eq!(mac.on_server(), ["one", "one two"]);
    assert_eq!(mac.saves().len(), 2);
    assert_eq!(mac.uploads(Method::Put), 2);
}

/// Nor is a conflict made, whatever the server has done with the first.
#[tokio::test(start_paused = true)]
async fn a_save_on_its_way_is_never_replaced() {
    let mac = Mac::new().await;
    let draft = Uuid::now_v7();
    let (arrived, release) = mac.server.gate(to("/actions"));
    mac.write(draft, "first").await;
    mac.save(draft).await;
    arrived.await.unwrap();
    // Two more while it is on its way: the last takes the place of the one between.
    for text in ["second", "third"] {
        mac.write(draft, text).await;
        mac.save(draft).await;
    }
    assert_eq!(mac.unsent(), 2);
    mac.idle_after(|| release.send(()).unwrap()).await;

    let saves = mac.saves();
    assert_eq!(saves.len(), 2);
    assert_eq!(saves[1].1.as_ref(), Some(&saves[0].2), "from the first");
    assert_eq!(mac.on_server(), ["third"]);
    assert_eq!(mac.message(draft), saves[0].0);
}

/// The answer to a save was lost, so nobody here knows whether the server has it.
#[tokio::test(start_paused = true)]
async fn a_save_whose_answer_was_lost_is_not_replaced_either() {
    let mut mac = Mac::new().await;
    let draft = Uuid::now_v7();
    mac.server.lose_next_results();
    mac.write(draft, "first").await;
    let failed = mac.recorder.count(false);
    mac.save(draft).await;
    let recorder = &mac.recorder;
    recorder.until(|| recorder.count(false) > failed).await;
    mac.write(draft, "second").await;
    mac.save(draft).await;
    assert_eq!(mac.unsent(), 2);

    mac.killed().await;
    mac.idle_after(|| mac.engine.start()).await;

    assert_eq!(mac.on_server(), ["second"]);
    assert_eq!(mac.saves().len(), 2);
}

#[tokio::test(start_paused = true)]
async fn an_upload_the_server_holds_is_skipped_and_one_it_lost_is_sent_again() {
    let mac = Mac::new().await;
    let draft = Uuid::now_v7();
    mac.server
        .fail_next(to("/actions"), Ok(problem(503, "unavailable", Some(1))));
    mac.write_and_save(draft, "first").await;
    // The server has it, so it isn't even asked again.
    assert_eq!(
        (mac.uploads(Method::Head), mac.uploads(Method::Put)),
        (1, 1)
    );

    // Gone between the upload and the Action.
    mac.server.reject_next("raw-not-uploaded");
    mac.write_and_save(draft, "second").await;
    let acted = mac.server.acted(mac.mailbox);
    let [_, refused, again] = &acted[..] else {
        panic!("{acted:?}");
    };
    assert_ne!(refused.id, again.id);
    assert_eq!(refused.change, again.change);
    assert_eq!(mac.on_server(), ["second"]);
    assert_eq!(*mac.recorder.dropped.lock().unwrap(), 0);
    assert_eq!(mac.uploads(Method::Put), 3, "the lost one twice");
}

#[tokio::test(start_paused = true)]
async fn after_a_conflict_later_saves_go_to_the_copy_the_server_kept() {
    let mac = Mac::new().await;
    let draft = Uuid::now_v7();
    mac.write_and_save(draft, "start").await;
    let original = mac.message(draft);
    mac.save_elsewhere(original, "theirs");

    mac.write_and_save(draft, "mine").await;

    let copy = mac.message(draft);
    assert_ne!(copy, original);
    assert_eq!(mac.on_server(), ["mine", "theirs"]);
    let both = ["About mine", "About theirs"];
    assert_eq!(mac.listed(LabelRole::Drafts), both);
    mac.write_and_save(draft, "mine, longer").await;
    assert_eq!(mac.on_server(), ["mine, longer", "theirs"]);
    // Opening the other one opens the other's text, in a draft of its own.
    let theirs = mac.engine.open_draft(mac.mailbox, original).await.unwrap();
    assert_eq!(theirs.content.text, "theirs");
    assert_ne!(theirs.id, draft);
    let mine = mac.engine.open_draft(mac.mailbox, copy).await.unwrap();
    assert_eq!(mine.id, draft);
    // The two are different messages, should both be sent.
    let headers = mac.headers();
    assert_ne!(headers[0], headers[1]);
}

/// Everything done to the draft while the save was on its way is for the copy it became.
#[tokio::test(start_paused = true)]
async fn what_waits_behind_a_conflict_follows_the_copy() {
    let mac = Mac::new().await;
    let draft = Uuid::now_v7();
    mac.write_and_save(draft, "start").await;
    let original = mac.message(draft);
    mac.go_offline().await;
    mac.save_elsewhere(original, "theirs");
    mac.write(draft, "mine").await;
    mac.save(draft).await;
    let ids = vec![original];
    let starred = mac.engine.set_flag(mac.mailbox, ids, Flag::Starred, true);
    starred.await.unwrap();
    mac.label(original, LabelRole::Trash).await;

    mac.go_online().await;

    let copy = mac.message(draft);
    let trash = mac.server.label(mac.mailbox, LabelRole::Trash);
    let labels = |id| mac.server.labels(mac.mailbox, id);
    assert!(labels(copy).contains(&trash));
    assert!(!labels(original).contains(&trash), "theirs isn't deleted");
    assert_eq!(
        mac.server.flags(mac.mailbox, copy),
        [Flag::Read, Flag::Starred]
    );
    assert_eq!(mac.listed(LabelRole::Drafts), ["About theirs"]);
}

#[tokio::test(start_paused = true)]
async fn deleting_a_draft_is_not_undone_by_a_save_on_its_way() {
    let mac = Mac::new().await;
    let draft = Uuid::now_v7();
    let (arrived, release) = mac.server.gate(to("/actions"));
    mac.write(draft, "first").await;
    mac.save(draft).await;
    arrived.await.unwrap();
    mac.write(draft, "second").await;
    mac.save(draft).await;
    mac.label(mac.message(draft), LabelRole::Trash).await;
    let gone = || {
        assert_eq!(mac.listed(LabelRole::Drafts), [""; 0]);
        assert_eq!(mac.listed(LabelRole::Trash), ["About second"]);
    };
    gone();

    mac.idle_after(|| release.send(()).unwrap()).await;

    gone();
    let trash = mac.server.label(mac.mailbox, LabelRole::Trash);
    let message = mac.message(draft);
    assert!(mac.server.labels(mac.mailbox, message).contains(&trash));
    assert_eq!(mac.on_server(), ["second"], "one draft, in Trash");
}

/// Archive isn't offered for one. The rest treat a draft as they do any Message, before the server
/// has heard of it and after, and it stays a draft.
#[tokio::test(start_paused = true)]
async fn a_draft_nobody_has_sent_yet_takes_flags_and_labels() {
    let mac = Mac::new().await;
    mac.go_offline().await;
    let work = mac.engine.create_label(mac.mailbox, "Work".into());
    let work = work.await.unwrap();
    let draft = Uuid::now_v7();
    mac.write(draft, "new").await;
    mac.save(draft).await;
    let message = mac.message(draft);
    let shown = mac.shown(message);
    assert_eq!(shown.flags, [Flag::Read]);
    assert_eq!(shown.snippet, "new");
    let ids = || vec![message];
    let starred = mac.engine.set_flag(mac.mailbox, ids(), Flag::Starred, true);
    assert_eq!(starred.await.unwrap(), [message]);
    let change = LabelChange {
        message_ids: ids(),
        add: vec![work],
        remove: vec![],
    };
    let labelled = mac.engine.change_labels(mac.mailbox, vec![change]);
    assert_eq!(labelled.await.unwrap().len(), 1);
    let check = || {
        let shown = mac.shown(message);
        assert_eq!(shown.flags, [Flag::Read, Flag::Starred]);
        let drafts = mac.server.label(mac.mailbox, LabelRole::Drafts);
        assert_eq!(shown.labels, [drafts, work]);
        let row = mac.rows(LabelRole::Drafts).remove(0);
        assert!(row.starred && !row.unread);
        let listed = mac
            .store()
            .listed_message(mac.view(LabelRole::Drafts), row.thread_id);
        assert_eq!(listed.unwrap(), Some(message));
    };
    check();
    let thread = mac.shown(message).thread_id;

    mac.go_online().await;

    check();
    assert_eq!(mac.shown(message).thread_id, thread, "the same Thread");
    assert!(mac.server.labels(mac.mailbox, message).contains(&work));
    // Saving again keeps them.
    mac.write_and_save(draft, "newer").await;
    check();
    assert_eq!(mac.saves().len(), 2, "and no conflict");
}

#[tokio::test(start_paused = true)]
async fn a_restore_that_loses_a_draft_brings_it_back() {
    let mac = Mac::new().await;
    let (kept, waiting) = (Uuid::now_v7(), Uuid::now_v7());
    let binned = Uuid::now_v7();
    mac.write_and_save(kept, "kept").await;
    mac.write_and_save(waiting, "was saved").await;
    mac.write_and_save(binned, "binned").await;
    let idles = mac.recorder.count(true);
    mac.label(mac.message(binned), LabelRole::Trash).await;
    let recorder = &mac.recorder;
    recorder.until(|| recorder.count(true) > idles).await;
    mac.go_offline().await;
    mac.write(waiting, "typed since").await;
    mac.save(waiting).await;

    mac.server.restore();
    mac.server.edit(mac.mailbox, |mailbox| {
        mailbox.messages.clear();
        mailbox.acted.clear();
        mailbox.uploads.clear();
        mailbox.summary.version = 2;
    });
    mac.go_online().await;

    assert_eq!(mac.on_server(), ["kept", "typed since"]);
    let listed = ["About kept", "About typed since"];
    assert_eq!(mac.listed(LabelRole::Drafts), listed);
    assert_eq!(mac.unsent(), 0);
}

#[tokio::test(start_paused = true)]
async fn a_save_that_waited_over_90_days_is_sent_as_a_new_action() {
    let mac = Mac::new().await;
    let draft = Uuid::now_v7();
    mac.go_offline().await;
    mac.write(draft, "patient").await;
    mac.save(draft).await;
    let before = mac.store().next_batch(mac.mailbox).unwrap().remove(0);

    mac.clock.sleep_through(Duration::from_secs(100 * 86_400));
    mac.go_online().await;

    assert_eq!(mac.on_server(), ["patient"]);
    let sent = mac.server.acted(mac.mailbox).remove(0);
    assert_ne!(sent.id, before.id);
    assert_eq!(sent.change, before.change);
    assert_eq!(*mac.recorder.dropped.lock().unwrap(), 0);
}

#[tokio::test(start_paused = true)]
async fn a_save_the_server_rejects_is_told_of_and_its_text_kept() {
    let mut mac = Mac::new().await;
    let draft = Uuid::now_v7();
    mac.server.reject_next("too-large");
    mac.write_and_save(draft, "refused").await;

    let dropped = mac.store().dropped_actions().unwrap();
    assert!(matches!(dropped[0].reason, DropReason::Rejected(_)));
    assert_eq!(dropped[0].subject.as_deref(), Some("About refused"));
    assert_eq!(mac.unsent(), 1, "still to be saved");
    mac.killed().await;
    mac.idle_after(|| mac.engine.start()).await;
    assert_eq!(mac.on_server(), ["refused"]);
}

#[tokio::test(start_paused = true)]
async fn a_draft_too_large_for_the_server_stays_here() {
    let mut mac = Mac::new().await;
    let draft = Uuid::now_v7();
    let huge = "x".repeat(25 * 1024 * 1024);
    mac.write(draft, &huge).await;
    let refused = mac.engine.save_draft(mac.mailbox, draft).await;
    assert_eq!(refused, Err(EngineError::DraftTooLarge));

    mac.killed().await;
    mac.idle_after(|| mac.engine.start()).await;

    assert_eq!(mac.unsent(), 1);
    mac.write_and_save(draft, "shorter").await;
    assert_eq!(mac.on_server(), ["shorter"]);
}

#[tokio::test(start_paused = true)]
async fn drafts_count_among_what_a_sign_in_that_ends_loses() {
    let mac = Mac::new().await;
    mac.go_offline().await;
    let (typed, saved) = (Uuid::now_v7(), Uuid::now_v7());
    mac.write(typed, "only typed").await;
    mac.write(saved, "saved").await;
    mac.save(saved).await;
    mac.write(saved, "saved and typed").await;
    assert_eq!(mac.unsent(), 2, "each once");

    mac.server.revoke();
    mac.server.set_offline(false);
    mac.engine.network_changed();
    let ended = || *mac.recorder.signed_out.lock().unwrap();
    mac.recorder.until(|| ended().is_some()).await;

    let reason = SignedOutReason::DeviceRevoked { lost: Some(2) };
    assert_eq!(ended(), Some(reason));
}

/// A Device chooses a draft's ID, so nothing may take it for the Message of that ID elsewhere.
#[tokio::test(start_paused = true)]
async fn two_mailboxes_can_hold_a_draft_with_the_same_id() {
    let (server, _) = server();
    let second = server.add_mailbox();
    server.add_drafts(second);
    let mailboxes: Vec<Uuid> = {
        let mac = Mac::on(&server, second).await;
        let store = mac.store();
        store.mailboxes().unwrap().iter().map(|m| m.id).collect()
    };
    let [first, second] = mailboxes[..] else {
        panic!("{mailboxes:?}");
    };
    let id = Uuid::now_v7();
    let raw = |text: &str| {
        let mut draft = read_draft(&elsewhere(text)).unwrap();
        draft.bcc = format!("{text}@example.org");
        build_draft(&draft)
    };
    for (mailbox, text) in [(first, "one"), (second, "two")] {
        let drafts = server.label(mailbox, LabelRole::Drafts);
        let now = std::time::SystemTime::now();
        server.deliver_raw(mailbox, &raw(text), now, &[drafts]);
        server.edit(mailbox, |mailbox| {
            let message = mailbox.messages.last_mut().unwrap();
            (message.id, message.thread_id) = (id, id);
        });
    }
    let mac = Mac::on(&server, second).await;

    let mut opened = Vec::new();
    for (mailbox, text) in [(first, "one"), (second, "two")] {
        let body = mac.engine.body(mailbox, id, false).await.unwrap();
        assert!(body.html.contains(text), "{}", body.html);
        let part = mac.engine.part(mailbox, id, "1".into()).await.unwrap();
        assert!(part.bytes.starts_with(text.as_bytes()));
        let draft = mac.engine.open_draft(mailbox, id).await.unwrap();
        assert_eq!(draft.content.text, text);
        assert_eq!(draft.content.bcc, format!("{text}@example.org"));
        opened.push(draft);
    }
    assert_ne!(opened[0].id, opened[1].id);
    for (mailbox, draft) in [(first, &opened[0]), (second, &opened[1])] {
        let found = mac.store().draft_of(mailbox, id).unwrap();
        assert_eq!(found, Some(draft.id), "each its own window");
    }

    mac.write_and_save(opened[1].id, "two, edited").await;

    let text = |mailbox| {
        let drafts = server.drafts(mailbox);
        read_draft(drafts[&id].as_bytes()).unwrap().text
    };
    assert_eq!(
        (text(first).as_str(), text(second).as_str()),
        ("one", "two, edited")
    );
    assert!(server.acted(first).is_empty());
    mac.label(id, LabelRole::Trash).await;
    let trash = server.label(first, LabelRole::Trash);
    let other = mac.store().thread(first, id).unwrap().remove(0);
    assert!(!other.labels.contains(&trash));
}

#[tokio::test(start_paused = true)]
async fn a_draft_opens_on_another_mac_with_its_bcc() {
    let mac = Mac::new().await;
    let draft = Uuid::now_v7();
    mac.write_and_save(draft, "日本語と café").await;
    let message = mac.message(draft);

    let other = Mac::on(&mac.server, mac.mailbox).await;
    let opened = other.engine.open_draft(mac.mailbox, message).await.unwrap();
    assert_eq!(opened.content, typed("日本語と café"));
    other.write_and_save(opened.id, "edited there").await;
    assert_eq!(mac.on_server(), ["edited there"]);

    // Back here, the text of the last save is what opens.
    mac.idle_after(|| mac.engine.sync_now()).await;
    let again = mac.engine.open_draft(mac.mailbox, message).await.unwrap();
    assert_eq!(again.content.text, "edited there");
}

/// The draft open here isn't written over by what comes, and what is typed next is kept beside it.
#[tokio::test(start_paused = true)]
async fn a_draft_being_written_is_not_changed_by_a_sync() {
    let mac = Mac::new().await;
    let draft = Uuid::now_v7();
    mac.write_and_save(draft, "start").await;
    let original = mac.message(draft);
    mac.write(draft, "start, and more").await;
    mac.save_elsewhere(original, "theirs");
    mac.idle_after(|| mac.engine.sync_now()).await;

    let open = mac.engine.open_draft(mac.mailbox, original).await.unwrap();
    assert_eq!((open.id, &*open.content.text), (draft, "start, and more"));
    mac.go_offline().await;
    mac.save(draft).await;
    mac.go_online().await;
    assert_eq!(mac.on_server(), ["start, and more", "theirs"]);
}

#[tokio::test(start_paused = true)]
async fn a_draft_written_here_reads_with_no_network() {
    let mac = Mac::new().await;
    let draft = Uuid::now_v7();
    mac.write_and_save(draft, "saved").await;
    mac.go_offline().await;
    let message = mac.message(draft);
    let read = async || {
        let body = mac.engine.body(mac.mailbox, message, false).await;
        body.unwrap().html
    };
    assert!(read().await.contains("saved"));
    mac.write(draft, "not sent").await;
    mac.save(draft).await;
    assert!(read().await.contains("not sent"));
    assert_eq!(mac.shown(message).snippet, "not sent");
}

#[tokio::test(start_paused = true)]
async fn an_empty_draft_is_not_begun_and_one_that_did_not_change_is_not_saved() {
    let mac = Mac::new().await;
    let (empty, draft) = (Uuid::now_v7(), Uuid::now_v7());
    let nothing = DraftContent::default();
    let write = mac.engine.write_draft(mac.mailbox, empty, nothing);
    write.await.unwrap();
    mac.save(empty).await;
    assert_eq!(mac.store().draft_state(mac.mailbox, empty).unwrap(), None);
    mac.write_and_save(draft, "same").await;
    mac.clock.sleep_through(Duration::from_secs(60));
    mac.write(draft, "same").await;
    mac.save(draft).await;
    assert_eq!(mac.unsent(), 0);
    assert_eq!(mac.saves().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_draft_with_more_than_plain_text_is_not_opened_to_be_written() {
    let mac = Mac::new().await;
    let drafts = mac.server.label(mac.mailbox, LabelRole::Drafts);
    let raw = b"From: a@example.org\r\nContent-Type: text/html\r\n\r\n<b>Hi</b>\r\n";
    let now = std::time::SystemTime::now();
    let message = mac.server.deliver_raw(mac.mailbox, raw, now, &[drafts]);
    mac.idle_after(|| mac.engine.sync_now()).await;
    let opened = mac.engine.open_draft(mac.mailbox, message.id).await;
    assert_eq!(opened, Err(EngineError::DraftNotPlain));
}

#[tokio::test(start_paused = true)]
async fn what_was_typed_outlasts_losing_its_mailbox() {
    let mac = Mac::new().await;
    let draft = Uuid::now_v7();
    mac.go_offline().await;
    mac.write(draft, "stay").await;
    mac.save(draft).await;
    mac.server.set_offline(false);
    let other = mac.server.add_mailbox();
    mac.server.remove_mailbox(mac.mailbox);
    mac.idle_after(|| mac.engine.refresh_mailboxes()).await;
    assert_ne!(other, mac.mailbox);
    assert_eq!(mac.unsent(), 1);
    assert_eq!(*mac.recorder.dropped.lock().unwrap(), 1, "and it is told");
    mac.write(draft, "stay, and more").await;
}

#[tokio::test(start_paused = true)]
async fn nothing_of_a_draft_is_logged() {
    let mac = Mac::new().await;
    let draft = Uuid::now_v7();
    mac.write_and_save(draft, "Xylophone").await;
    mac.server.reject_next("too-large");
    mac.write_and_save(draft, "Xylophone again").await;
    let logs = mac.recorder.logs.lock().unwrap().join("\n");
    for text in ["Xylophone", "ada@", "secret@"] {
        assert!(!logs.contains(text), "{logs}");
    }
}

/// The restored server lists the draft as it was before this Mac's last save.
#[tokio::test(start_paused = true)]
async fn a_restore_to_an_older_text_keeps_the_newer_beside_it() {
    let mac = Mac::new().await;
    let draft = Uuid::now_v7();
    mac.write_and_save(draft, "first").await;
    let mut backup = Vec::new();
    mac.server
        .edit(mac.mailbox, |mailbox| backup = mailbox.messages.clone());
    mac.write_and_save(draft, "second").await;

    mac.restored_with(backup).await;

    assert_eq!(mac.on_server(), ["first", "second"]);
    let message = mac.message(draft);
    let opened = mac.engine.open_draft(mac.mailbox, message).await.unwrap();
    assert_eq!((opened.id, &*opened.content.text), (draft, "second"));
}

/// What this Mac last saved was replaced from another, so that is the draft now.
#[tokio::test(start_paused = true)]
async fn an_outdated_copy_never_takes_a_drafts_id_after_a_restore() {
    let mac = Mac::new().await;
    let (lost, listed) = (Uuid::now_v7(), Uuid::now_v7());
    for draft in [lost, listed] {
        mac.write_and_save(draft, "mine").await;
        mac.save_elsewhere(mac.message(draft), "theirs");
        mac.idle_after(|| mac.engine.sync_now()).await;
    }
    let (original, other) = (mac.message(lost), mac.message(listed));
    let mut backup = Vec::new();
    mac.server
        .edit(mac.mailbox, |mailbox| backup = mailbox.messages.clone());
    backup.retain(|message| message.id == other);

    mac.restored_with(backup).await;

    let drafts = mac.server.drafts(mac.mailbox);
    assert!(!drafts.contains_key(&original), "left for the other Mac");
    assert_eq!(read(&drafts[&other]).text, "theirs");
    assert_eq!(mac.on_server(), ["theirs"], "which typed over this one");
    assert!(mac.saves().is_empty());
}

/// The save after the one that conflicts was built before anyone knew of the copy.
#[tokio::test(start_paused = true)]
async fn a_save_waiting_behind_a_conflict_gets_a_message_id_of_its_own() {
    let mac = Mac::new().await;
    let draft = Uuid::now_v7();
    mac.write_and_save(draft, "start").await;
    mac.save_elsewhere(mac.message(draft), "theirs");
    let (arrived, release) = mac.server.gate(to("/actions"));
    mac.write(draft, "mine").await;
    mac.save(draft).await;
    arrived.await.unwrap();
    mac.write(draft, "mine, longer").await;
    mac.save(draft).await;
    mac.idle_after(|| release.send(()).unwrap()).await;

    assert_eq!(mac.on_server(), ["mine, longer", "theirs"]);
    let headers = mac.headers();
    assert_ne!(headers[0], headers[1]);
    let drafts = mac.server.drafts(mac.mailbox);
    let hidden = drafts.values().map(|raw| read(raw).bcc);
    assert!(hidden.into_iter().all(|bcc| bcc == "secret@example.org"));
    // And it is the one held here, so nothing more is to be saved.
    mac.save(draft).await;
    assert_eq!((mac.unsent(), mac.saves().len()), (0, 3));
}

#[tokio::test(start_paused = true)]
async fn no_later_save_takes_the_place_of_one_that_is_uploading() {
    let mac = Mac::new().await;
    let draft = Uuid::now_v7();
    let (arrived, release) = mac.server.gate(is_put);
    mac.write(draft, "first").await;
    mac.save(draft).await;
    arrived.await.unwrap();
    mac.write(draft, "second").await;
    mac.save(draft).await;
    mac.idle_after(|| release.send(()).unwrap()).await;

    assert_eq!(mac.on_server(), ["second"]);
    assert_eq!(mac.saves().len(), 2);
    assert_eq!(mac.uploads(Method::Put), 2);
}

#[tokio::test(start_paused = true)]
async fn a_draft_that_cant_be_saved_holds_up_no_other_at_launch() {
    let mut mac = Mac::new().await;
    let (huge, small) = (Uuid::now_v7(), Uuid::now_v7());
    mac.write(huge, &"x".repeat(25 * 1024 * 1024)).await;
    mac.write(small, "small").await;

    mac.killed().await;
    mac.idle_after(|| mac.engine.start()).await;

    assert_eq!(mac.on_server(), ["small"]);
}

#[tokio::test(start_paused = true)]
async fn an_edit_the_server_rejects_is_written_from_what_it_holds() {
    let mac = Mac::new().await;
    let draft = Uuid::now_v7();
    mac.write_and_save(draft, "first").await;
    mac.server.reject_next("too-large");
    mac.write_and_save(draft, "refused").await;
    assert_eq!(mac.place(draft), (DraftPlace::Here, true));

    mac.write_and_save(draft, "third").await;

    let saves = mac.saves();
    assert_eq!(saves[2].1.as_ref(), Some(&saves[0].2), "from the first");
    assert_eq!(mac.on_server(), ["third"], "and no copy");
}

/// Whether it is on its way or going nowhere, and whether it can be found again.
#[tokio::test(start_paused = true)]
async fn a_draft_says_where_its_text_is() {
    let mac = Mac::new().await;
    let (draft, huge) = (Uuid::now_v7(), Uuid::now_v7());
    mac.write(draft, "new").await;
    assert_eq!(mac.place(draft), (DraftPlace::Here, false));
    mac.go_offline().await;
    mac.save(draft).await;
    assert_eq!(mac.place(draft), (DraftPlace::Waiting, true));
    mac.go_online().await;
    assert_eq!(mac.place(draft), (DraftPlace::Server, true));
    // One the server has, and can't take any more.
    for (id, listed) in [(draft, true), (huge, false)] {
        mac.write(id, &"x".repeat(25 * 1024 * 1024)).await;
        assert!(mac.engine.save_draft(mac.mailbox, id).await.is_err());
        assert_eq!(mac.place(id), (DraftPlace::Here, listed));
    }

    // What nobody can find again can be let go, and then loses nothing at a sign-out.
    let discarded = mac.engine.discard_draft(mac.mailbox, huge).await;
    discarded.unwrap();
    assert_eq!(mac.store().draft_state(mac.mailbox, huge).unwrap(), None);
    assert_eq!(mac.unsent(), 1);

    let lost = mac.server.add_mailbox();
    mac.server.remove_mailbox(mac.mailbox);
    mac.idle_after(|| mac.engine.refresh_mailboxes()).await;
    assert_ne!(lost, mac.mailbox);
    assert_eq!(mac.place(draft), (DraftPlace::Here, false));
}

#[tokio::test(start_paused = true)]
async fn stopping_cuts_an_upload_off() {
    let mut mac = Mac::new().await;
    let draft = Uuid::now_v7();
    let (arrived, _release) = mac.server.gate(is_put);
    mac.write(draft, "slow").await;
    mac.save(draft).await;
    arrived.await.unwrap();

    let stopped = tokio::time::timeout(Duration::from_secs(1), mac.engine.stop()).await;

    assert!(stopped.is_ok(), "it waited for the upload");
    mac.killed().await;
    mac.idle_after(|| mac.engine.start()).await;
    assert_eq!(mac.on_server(), ["slow"]);
}

#[tokio::test(start_paused = true)]
async fn an_upload_that_fails_holds_back_nothing_queued_before_it() {
    let mac = Mac::new().await;
    let inbox = mac.server.label(mac.mailbox, LabelRole::Inbox);
    let mail = mac
        .server
        .deliver(mac.mailbox, "Hello", "ann@example.org", &[inbox]);
    mac.idle_after(|| mac.engine.sync_now()).await;
    mac.go_offline().await;
    let starred = mac
        .engine
        .set_flag(mac.mailbox, vec![mail.id], Flag::Starred, true);
    starred.await.unwrap();
    mac.write_and_save_offline("text").await;
    mac.server
        .fail_next(is_put, Ok(problem(503, "unavailable", Some(3600))));
    mac.server.set_offline(false);
    mac.after(false, || mac.engine.network_changed()).await;

    let flags = mac.server.flags(mac.mailbox, mail.id);
    assert_eq!(flags, [Flag::Starred]);
    assert_eq!(mac.on_server(), [""; 0]);
}

#[tokio::test(start_paused = true)]
async fn new_mail_comes_though_an_upload_is_refused() {
    let mac = Mac::new().await;
    let inbox = mac.server.label(mac.mailbox, LabelRole::Inbox);
    mac.server
        .deliver(mac.mailbox, "News", "ann@example.org", &[inbox]);
    mac.server
        .fail_next(is_put, Ok(problem(422, "hash-mismatch", None)));
    let draft = Uuid::now_v7();
    mac.write(draft, "text").await;
    let failed = mac.recorder.count(false);
    mac.save(draft).await;
    let recorder = &mac.recorder;
    recorder.until(|| recorder.count(false) > failed).await;

    assert_eq!(mac.listed(LabelRole::Inbox), ["News"]);
}

/// As when the app quits.
#[tokio::test(start_paused = true)]
async fn the_last_save_goes_before_the_engine_stops_if_that_is_quick() {
    let mac = Mac::new().await;
    let draft = Uuid::now_v7();
    mac.write(draft, "last words").await;
    mac.save(draft).await;
    mac.engine.finish_saves().await;
    assert_eq!(mac.on_server(), ["last words"]);

    // One that is slow is left for the next launch.
    let (arrived, _release) = mac.server.gate(is_put);
    mac.write(draft, "slower").await;
    mac.save(draft).await;
    arrived.await.unwrap();
    let began = tokio::time::Instant::now();
    mac.engine.finish_saves().await;
    assert_eq!(began.elapsed().as_secs(), 3);
    mac.engine.stop().await;

    // And nothing waits for a server that can't be reached.
    let mac = Mac::new().await;
    mac.go_offline().await;
    mac.write_and_save_offline("offline").await;
    let began = tokio::time::Instant::now();
    mac.engine.finish_saves().await;
    assert_eq!(began.elapsed().as_secs(), 0);
}

#[tokio::test(start_paused = true)]
async fn a_draft_deleted_while_it_downloads_is_not_opened() {
    let mac = Mac::new().await;
    let drafts = mac.server.label(mac.mailbox, LabelRole::Drafts);
    let raw = elsewhere("theirs");
    let now = std::time::SystemTime::now();
    let message = mac.server.deliver_raw(mac.mailbox, &raw, now, &[drafts]);
    // Too far down for the prefetch to have it by now.
    let (arrived, release) = mac
        .server
        .gate(|r| r.method == Method::Get && r.path.contains("/raw/"));
    mac.idle_after(|| mac.engine.sync_now()).await;
    arrived.await.unwrap();
    let open = mac.engine.open_draft(mac.mailbox, message.id);
    let delete = async {
        mac.label(message.id, LabelRole::Trash).await;
        release.send(()).unwrap();
    };
    let (opened, ()) = tokio::join!(open, delete);
    assert_eq!(opened, Err(EngineError::NotFound));
}

/// What is typed after the draft was sent from another Mac is kept as another, and what was sent
/// isn't touched.
#[tokio::test(start_paused = true)]
async fn a_draft_sent_elsewhere_is_gone_on_with_as_another() {
    let mac = Mac::new().await;
    let draft = Uuid::now_v7();
    mac.write_and_save(draft, "sent").await;
    let original = mac.message(draft);
    let sent = mac.server.add_label(mac.mailbox, "Sent mail");
    mac.server.edit(mac.mailbox, |mailbox| {
        mailbox.sent.insert(original);
    });
    mac.server
        .change(mac.mailbox, original, |message| message.labels = vec![sent]);

    mac.write_and_save(draft, "typed since").await;

    assert_ne!(mac.message(draft), original);
    assert_eq!(mac.on_server(), ["typed since"]);
    assert_eq!(mac.listed(LabelRole::Drafts), ["About typed since"]);
}

/// A restore the Mac learns of in two pages, with this draft on the first or on neither, and the
/// second held.
struct HalfRestored {
    mac: Mac,
    draft: Uuid,
    original: Uuid,
    release: tokio::sync::oneshot::Sender<()>,
}

impl HalfRestored {
    async fn new(is_listed: bool) -> HalfRestored {
        let mac = Mac::new().await;
        let inbox = mac.server.label(mac.mailbox, LabelRole::Inbox);
        for subject in ["Older", "Oldest"] {
            mac.server
                .deliver(mac.mailbox, subject, "ann@example.org", &[inbox]);
        }
        let draft = Uuid::now_v7();
        mac.write_and_save(draft, "first").await;
        let original = mac.message(draft);
        let mut backup = Vec::new();
        mac.server
            .edit(mac.mailbox, |mailbox| backup = mailbox.messages.clone());
        backup.retain(|message| is_listed || message.id != original);
        for message in &mut backup {
            // The draft is the newest, so it comes first.
            if message.id != original {
                message.received_at = "2020-01-01T00:00:00Z".into();
            }
        }
        mac.write_and_save(draft, "second").await;
        mac.server.page_size(1);
        let (arrived, release) = mac.hold_page_two();
        mac.server.restore();
        mac.server.edit(mac.mailbox, |mailbox| {
            mailbox.messages = backup;
            mailbox.acted.clear();
            mailbox.uploads.clear();
            mailbox.summary.version = 2;
        });
        mac.engine.refresh_mailboxes();
        arrived.await.unwrap();
        HalfRestored {
            mac,
            draft,
            original,
            release,
        }
    }

    async fn assert_opens_the_newer(&self) {
        // Its Message is the copy's once the server has that.
        let message = self.mac.message(self.draft);
        let opened = self.mac.engine.open_draft(self.mac.mailbox, message).await;
        let opened = opened.unwrap();
        assert_eq!((opened.id, &*opened.content.text), (self.draft, "second"));
    }
}

impl Mac {
    fn hold_page_two(
        &self,
    ) -> (
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        self.server.gate(|request| {
            request.path.ends_with("/messages") && request.query.iter().any(|(k, _)| k == "cursor")
        })
    }
}

#[tokio::test(start_paused = true)]
async fn a_draft_opened_part_way_through_a_restore_keeps_its_newer_text() {
    for (is_listed, texts) in [(true, vec!["first", "second"]), (false, vec!["second"])] {
        let half = HalfRestored::new(is_listed).await;
        half.assert_opens_the_newer().await;
        let HalfRestored { mac, release, .. } = half;
        mac.idle_after(|| release.send(()).unwrap()).await;

        assert_eq!(mac.on_server(), texts);
        assert_eq!(mac.unsent(), 0);
    }
}

/// The Resync starts again from its first page, and what that found is kept once.
#[tokio::test(start_paused = true)]
async fn a_restore_cut_off_by_a_quit_keeps_a_drafts_newer_text_once() {
    for (is_listed, texts) in [(true, vec!["first", "second"]), (false, vec!["second"])] {
        for opens_between in [true, false] {
            let mut half = HalfRestored::new(is_listed).await;
            half.mac.killed().await;
            let (arrived, release) = half.mac.hold_page_two();
            half.mac.engine.start();
            arrived.await.unwrap();
            if opens_between {
                half.assert_opens_the_newer().await;
            }
            half.mac.idle_after(|| release.send(()).unwrap()).await;

            half.assert_opens_the_newer().await;
            assert_eq!(half.mac.on_server(), texts);
            assert_eq!(half.mac.unsent(), 0);
            let drafts = half.mac.server.drafts(half.mac.mailbox);
            let first = drafts.get(&half.original).map(|raw| read(raw).text);
            assert_eq!(
                first.as_deref(),
                Some(texts[0]),
                "the one there keeps its ID"
            );
        }
    }
}

/// The save that keeps the newer text beside the older is itself given up.
#[tokio::test(start_paused = true)]
async fn a_text_a_restore_lost_is_kept_though_its_save_is_rejected() {
    let mac = Mac::new().await;
    let draft = Uuid::now_v7();
    mac.write_and_save(draft, "first").await;
    let (original, backup) = (mac.message(draft), mac.backup());
    mac.write_and_save(draft, "second").await;
    mac.server.reject_next("too-large");

    mac.restored_with(backup).await;

    assert_eq!(mac.place(draft).0, DraftPlace::Here);
    let opened = mac.open(original).await;
    assert_eq!((opened.id, &*opened.content.text), (draft, "second"));
    let idles = mac.recorder.count(true);
    mac.save(draft).await;
    let recorder = &mac.recorder;
    recorder.until(|| recorder.count(true) > idles).await;
    assert_eq!(mac.on_server(), ["first", "second"]);
}

#[tokio::test(start_paused = true)]
async fn a_draft_opened_in_a_first_sync_that_is_cut_off_is_not_copied() {
    let mac = Mac::new().await;
    let draft = Uuid::now_v7();
    let inbox = mac.server.label(mac.mailbox, LabelRole::Inbox);
    let old = mac
        .server
        .deliver(mac.mailbox, "Old", "ann@example.org", &[inbox]);
    mac.server.change(mac.mailbox, old.id, |message| {
        message.received_at = "2020-01-01T00:00:00Z".into();
    });
    mac.write_and_save(draft, "first").await;
    let original = mac.message(draft);
    mac.server.page_size(1);
    let new = Mac::signed_in(&mac.server, mac.mailbox);
    let (arrived, release) = new.hold_page_two();
    new.engine.start();
    arrived.await.unwrap();
    assert_eq!(new.open(original).await.content.text, "first");
    new.after(false, || {
        new.server.set_offline(true);
        release.send(()).unwrap();
    })
    .await;
    mac.save_elsewhere(original, "theirs");

    new.go_online().await;

    assert_eq!(new.on_server(), ["theirs"]);
    assert_eq!(new.unsent(), 0);
}

/// This Mac's text was replaced from another, until a restore made it the draft's again.
#[tokio::test(start_paused = true)]
async fn a_second_restore_loses_nothing_the_first_brought_back() {
    let mac = Mac::new().await;
    let draft = Uuid::now_v7();
    let before = mac.backup();
    mac.write_and_save(draft, "mine").await;
    let (original, backup) = (mac.message(draft), mac.backup());
    mac.save_elsewhere(original, "theirs");
    mac.idle_after(|| mac.engine.sync_now()).await;
    mac.restored_with(backup).await;
    assert_eq!(mac.place(draft), (DraftPlace::Server, true));

    mac.restored_with(before).await;

    assert_eq!(mac.on_server(), ["mine"]);
    assert!(mac.server.drafts(mac.mailbox).contains_key(&original));
}

/// The first page of changes says that another Mac has saved it, and the second never comes.
#[tokio::test(start_paused = true)]
async fn what_another_mac_replaced_is_known_from_the_page_that_says_so() {
    let mac = Mac::new().await;
    let draft = Uuid::now_v7();
    mac.write_and_save(draft, "older").await;
    let (original, backup) = (mac.message(draft), mac.backup());
    mac.write_and_save(draft, "mine").await;
    mac.save_elsewhere(original, "theirs");
    let inbox = mac.server.label(mac.mailbox, LabelRole::Inbox);
    mac.server
        .deliver(mac.mailbox, "News", "ann@example.org", &[inbox]);
    mac.server.page_size(1);
    let (arrived, release) = mac.server.gate(|request| {
        request.path.ends_with("/changes") && request.query.iter().any(|(k, _)| k == "cursor")
    });
    mac.engine.sync_now();
    arrived.await.unwrap();
    mac.after(false, || {
        mac.server.set_offline(true);
        release.send(()).unwrap();
    })
    .await;
    mac.server.set_offline(false);

    mac.restored_with(backup).await;

    // The other Mac brings back what it typed over this.
    assert_eq!(mac.on_server(), ["older"]);
    assert_eq!(mac.place(draft).0, DraftPlace::Replaced);
}

/// Its text was read, then a restore put an older one in its place.
#[tokio::test(start_paused = true)]
async fn a_draft_replaced_as_it_opens_opens_as_it_is_now() {
    let mac = Mac::new().await;
    let draft = Uuid::now_v7();
    mac.write_and_save(draft, "first").await;
    let (original, backup) = (mac.message(draft), mac.backup());
    mac.save_elsewhere(original, "theirs");
    // The prefetch asks for it too, and the two share one download.
    let (arrived, release) = mac
        .server
        .gate(|r| r.method == Method::Get && r.path.contains("/raw/"));
    mac.idle_after(|| mac.engine.sync_now()).await;
    arrived.await.unwrap();
    let open = mac.engine.open_draft(mac.mailbox, original);
    let restore = async {
        mac.restored_with(backup).await;
        release.send(()).unwrap();
    };
    let (opened, ()) = tokio::join!(open, restore);

    assert_eq!(opened.unwrap().content.text, "first");
    assert_eq!(mac.on_server(), ["first"]);
}

/// Nobody could find it in the Mailbox again, so the app shows it.
#[tokio::test(start_paused = true)]
async fn a_draft_that_shows_nowhere_is_named_until_it_is_let_go() {
    let mut mac = Mac::new().await;
    let (deleted, new) = (Uuid::now_v7(), Uuid::now_v7());
    mac.write_and_save(deleted, "small").await;
    let huge = "x".repeat(25 * 1024 * 1024);
    for id in [deleted, new] {
        mac.write(id, &huge).await;
        assert!(mac.engine.save_draft(mac.mailbox, id).await.is_err());
    }
    let stranded = |mac: &Mac| {
        let mut ids: Vec<Uuid> = mac
            .store()
            .stranded_drafts()
            .unwrap()
            .iter()
            .map(|(_, d)| d.id)
            .collect();
        ids.sort();
        ids
    };
    assert_eq!(stranded(&mac), [new]);
    mac.server.delete(mac.mailbox, mac.message(deleted));
    mac.idle_after(|| mac.engine.sync_now()).await;
    mac.killed().await;
    mac.idle_after(|| mac.engine.start()).await;

    assert_eq!(stranded(&mac), [deleted, new]);
    assert_eq!(mac.unsent(), 2);
    for id in [deleted, new] {
        mac.engine.discard_draft(mac.mailbox, id).await.unwrap();
    }
    assert_eq!((stranded(&mac).len(), mac.unsent()), (0, 0));
}

/// A draft a person has open on one of the Macs, or had.
struct Desk {
    mac: usize,
    id: Uuid,
    /// What it says there. Each `text` is typed once.
    content: DraftContent,
    is_typed: bool,
    is_open: bool,
}

/// Each with other recipients, and some with no subject.
fn typed_at_random(random: &mut fastrand::Rng, text: String) -> DraftContent {
    let mut people = |most: usize| {
        let some = (0..random.usize(..=most)).map(|_| format!("p{}@example.org", random.u8(..)));
        some.collect::<Vec<_>>().join(", ")
    };
    let (to, cc, bcc) = (people(2), people(1), people(1));
    let subject = if random.bool() {
        format!("About {text}")
    } else {
        String::new()
    };
    DraftContent {
        to,
        cc,
        bcc,
        subject,
        text,
    }
}

fn content(raw: &[u8]) -> DraftContent {
    let Draft {
        to,
        cc,
        bcc,
        subject,
        text,
        ..
    } = read_draft(raw).unwrap();
    DraftContent {
        to,
        cc,
        bcc,
        subject,
        text,
    }
}

/// Says which run failed, to be run again.
struct Seed(u64);

impl Drop for Seed {
    fn drop(&mut self) {
        if std::thread::panicking() {
            eprintln!(
                "failed with POSTHOUSE_DRAFT_SEEDS={}..{}",
                self.0,
                self.0 + 1
            );
        }
    }
}

/// People write on two or three Macs while syncs are cut off, answers are lost, apps are killed and
/// the server is restored. Once all have synced, no text is lost.
#[tokio::test(start_paused = true)]
async fn no_text_is_lost_whatever_happens() {
    let seeds = std::env::var("POSTHOUSE_DRAFT_SEEDS").unwrap_or("0..40".into());
    let (from, to) = seeds.split_once("..").unwrap();
    for seed in from.parse().unwrap()..to.parse().unwrap() {
        let _seed = Seed(seed);
        write_at_random(fastrand::Rng::with_seed(seed)).await;
    }
}

/// What the people of one run did.
struct Office {
    server: FakeServer,
    mailbox: Uuid,
    macs: Vec<Mac>,
    desks: Vec<Desk>,
    /// Each text that was typed over. Whoever did knew what it said, so it asks for no copy.
    superseded: HashSet<String>,
    /// Those that were in Trash on some Mac or the server, or were deleted for good, from where
    /// nothing is brought back.
    excused: HashSet<String>,
    /// What each raw message the server ever had says.
    raws: HashMap<String, DraftContent>,
}

fn copy_of(server: &FakeServer, mailbox: Uuid) -> FakeMailbox {
    let mut copy: Option<FakeMailbox> = None;
    server.edit(mailbox, |mailbox| copy = Some(mailbox.clone()));
    copy.unwrap()
}

impl Office {
    /// What each draft on the server says.
    fn held(&self) -> Vec<DraftContent> {
        let drafts = self.server.drafts(self.mailbox);
        drafts.values().map(|raw| content(raw.as_bytes())).collect()
    }

    fn state(&self, desk: &Desk) -> Option<DraftState> {
        let store = self.macs[desk.mac].store();
        store.draft_state(self.mailbox, desk.id).unwrap()
    }

    /// Whether the text must be somewhere.
    fn is_wanted(&self, desk: &Desk) -> bool {
        let text = &desk.content.text;
        desk.is_typed && !self.excused.contains(text) && !self.superseded.contains(text)
    }

    /// No Mac says that a text is safe, or that another Device replaced it, when that isn't so.
    fn check_places(&mut self) {
        let past = self.server.past();
        for (_, raw) in &past.held {
            if !self.raws.contains_key(raw) {
                let said = content(&self.server.raw(raw));
                self.raws.insert(raw.clone(), said);
            }
        }
        for raw in &past.trashed {
            self.excused.insert(self.raws[raw].text.clone());
        }
        for desk in &self.desks {
            // A write may be under way on a thread of its own, so all are read as of one moment.
            let store = self.macs[desk.mac].store();
            let (last, state, unsent) = loop {
                let last = store.last_me().unwrap().unwrap();
                let state = self.state(desk);
                let unsent = store.unsent_actions().unwrap();
                if store.last_me().unwrap() == Some(last) && self.state(desk) == state {
                    break (last, state, unsent);
                }
            };
            let Some(state) = state else {
                continue;
            };
            let text = &desk.content.text;
            if state.in_trash {
                self.excused.insert(text.clone());
            }
            let says = |raw: &String| self.raws[raw] == desk.content;
            match state.place {
                DraftPlace::Server => {
                    let mut held = past.held.iter();
                    let had = held.any(|(history, raw)| *history == last.history && says(raw));
                    assert!(had, "Mac {} says the server has {text}", desk.mac);
                }
                DraftPlace::Replaced => {
                    let is_gone = past.gone.iter().any(says) || self.excused.contains(text);
                    assert!(is_gone, "Mac {} says {text} was replaced", desk.mac);
                }
                DraftPlace::Here | DraftPlace::Waiting => {
                    assert!(unsent > 0, "{text} is counted");
                }
            }
        }
    }

    /// Each text is on the server once, or known to be here alone.
    fn check_texts(&self, is_over: bool) {
        let held = self.held();
        for desk in self.desks.iter().filter(|desk| self.is_wanted(desk)) {
            let Desk { mac, content, .. } = desk;
            let copies = held.iter().filter(|held| *held == content).count();
            let place = self.state(desk).map(|state| state.place);
            let is_here = matches!(place, Some(DraftPlace::Here | DraftPlace::Waiting));
            assert!(
                copies == 1 || (copies == 0 && is_here && !is_over),
                "{content:?} of Mac {mac}, {place:?}: {held:?}"
            );
        }
    }
}

async fn write_at_random(mut random: fastrand::Rng) {
    let (server, mailbox) = server();
    server.page_size(random.usize(1..4));
    let mut macs = Vec::new();
    for _ in 0..random.usize(2..4) {
        macs.push(Mac::on(&server, mailbox).await);
    }
    let mut office = Office {
        server: server.clone(),
        mailbox,
        macs,
        desks: Vec::new(),
        superseded: HashSet::new(),
        excused: HashSet::new(),
        raws: HashMap::new(),
    };
    let mut backups = vec![copy_of(&server, mailbox)];
    let (mut texts, mut is_hidden) = (0, false);
    // Whether a restore, or losing the Mailbox, may have left a text beside what was typed over it.
    let mut is_disturbed = false;
    for _ in 0..random.usize(10..45) {
        let at = random.usize(..office.macs.len());
        let mut open: Vec<usize> = (0..office.desks.len())
            .filter(|&n| office.desks[n].mac == at && office.desks[n].is_open)
            .collect();
        random.shuffle(&mut open);
        let what = (random.u8(..26), open.first().copied());
        let held = office.held();
        // Shown only if the run fails.
        println!(
            "Mac {at}: {what:?}, text {:?}, drafts {:?}",
            what.1.map(|n| &office.desks[n].content.text),
            held.iter().map(|held| &held.text).collect::<Vec<_>>()
        );
        let Office {
            macs,
            desks,
            superseded,
            excused,
            ..
        } = &mut office;
        let mac = &macs[at];
        let has_mailbox = !mac.store().mailboxes().unwrap().is_empty();
        match what {
            (0..=1, _) => {
                texts += 1;
                let id = Uuid::now_v7();
                let content = typed_at_random(&mut random, format!("text {texts}"));
                let writing = mac.engine.write_draft(mailbox, id, content.clone());
                writing.await.unwrap();
                desks.push(Desk {
                    mac: at,
                    id,
                    content,
                    is_typed: true,
                    is_open: true,
                });
            }
            (2..=5, Some(n)) => {
                texts += 1;
                let content = typed_at_random(&mut random, format!("text {texts}"));
                let desk = &mut desks[n];
                let writing = mac.engine.write_draft(mailbox, desk.id, content.clone());
                writing.await.unwrap();
                let before = std::mem::replace(&mut desk.content, content);
                superseded.insert(before.text);
                desk.is_typed = true;
            }
            (6..=9, Some(n)) => {
                let saved = mac.engine.save_draft(mailbox, desks[n].id).await;
                // The Mailbox may have gone while that was asked.
                let is_gone = || mac.store().mailboxes().unwrap().is_empty();
                assert!(saved.is_ok() || !has_mailbox || is_gone(), "{saved:?}");
                desks[n].is_open = what.0 != 9;
            }
            (2..=6, None) | (10..=12, _) if has_mailbox => {
                let view = mac.view(LabelRole::Drafts);
                // Nothing is listed between the Mailbox and its Labels.
                let rows = mac.store().rows(view, 0, 10).unwrap_or_default();
                let Some(row) = random.choice(&rows) else {
                    continue;
                };
                let message = mac.store().listed_message(view, row.thread_id);
                // A sync may have changed the list since.
                let Ok(Some(message)) = message else { continue };
                if what.0 == 12 {
                    let change = LabelChange {
                        message_ids: vec![message],
                        add: vec![server.label(mailbox, LabelRole::Trash)],
                        remove: vec![],
                    };
                    let _ = mac.engine.change_labels(mailbox, vec![change]).await;
                } else if let Ok(opened) = mac.engine.open_draft(mailbox, message).await {
                    let desk = desks.iter_mut().find(|d| d.mac == at && d.id == opened.id);
                    if let Some(desk) = desk {
                        assert_eq!(opened.content, desk.content, "as it was left");
                        desk.is_open = true;
                    } else {
                        desks.push(Desk {
                            mac: at,
                            id: opened.id,
                            content: opened.content,
                            is_typed: false,
                            is_open: true,
                        });
                    }
                }
            }
            (13, _) => server.cut_off_after(random.usize(..8)),
            (14, _) => server.lose_next_results(),
            (15, _) => server.reject_next("too-large"),
            (16, _) => {
                if random.bool() {
                    macs[at].engine.stop().await;
                }
                macs[at].killed().await;
                macs[at].engine.start();
                // Its windows went with it.
                for desk in desks.iter_mut().filter(|desk| desk.mac == at) {
                    desk.is_open = false;
                }
            }
            (17, _) => backups.push(copy_of(&server, mailbox)),
            (18, _) if random.bool() && !server.is_restoring() => {
                let point = random.usize(..backups.len());
                backups.truncate(point + 1);
                server.restore_to(mailbox, backups[point].clone());
                is_disturbed = true;
            }
            // A Resync, some with a restore part way through.
            (19, _) if !server.is_restoring() => {
                server.expire_changes(mailbox);
                server.edit(mailbox, |mailbox| {
                    mailbox.oldest = mailbox.bump();
                });
                if random.bool() {
                    let point = random.usize(..backups.len());
                    backups.truncate(point + 1);
                    server.restore_after(random.usize(..8), mailbox, backups[point].clone());
                    is_disturbed = true;
                }
                server.set_offline(false);
                mac.engine.sync_now();
            }
            (20..=21, _) => {
                if is_hidden {
                    server.return_mailbox(mailbox);
                } else {
                    server.hide_mailbox(mailbox);
                }
                is_hidden = !is_hidden;
                is_disturbed = true;
                if random.bool() {
                    server.set_offline(false);
                    mac.engine.refresh_mailboxes();
                }
            }
            (22, _) if !is_hidden => {
                let drafts = server.drafts(mailbox);
                let ids: Vec<&Uuid> = drafts.keys().collect();
                if let Some(id) = random.choice(ids) {
                    excused.insert(content(drafts[id].as_bytes()).text);
                    server.delete(mailbox, *id);
                }
            }
            (23, _) => {
                server.set_offline(false);
                mac.engine.refresh_mailboxes();
            }
            _ => {
                server.set_offline(false);
                mac.engine.sync_now();
            }
        }
        office.check_places();
        // Often part-way through what that began.
        let wait = [0, 0, 3, 200, 30_000][random.usize(..5)];
        tokio::time::sleep(Duration::from_millis(wait)).await;
        office.check_places();
    }

    if is_hidden {
        server.return_mailbox(mailbox);
    }
    // First with no relaunch, which alone tries a save again that was rejected. Short of an hour in
    // all, since the server signs in only one of the Macs again.
    for launches in 0..3 {
        // What a test asked for may have been left over.
        server.set_offline(false);
        if launches > 0 {
            for mac in &mut office.macs {
                mac.killed().await;
                mac.engine.start();
                tokio::time::sleep(Duration::from_secs(20)).await;
            }
        }
        for _ in 0..2 {
            for mac in &office.macs {
                mac.engine.refresh_mailboxes();
                tokio::time::sleep(Duration::from_secs(20)).await;
                server.set_offline(false);
            }
        }
        office.check_places();
        office.check_texts(launches == 2);
    }

    let drafts = server.drafts(mailbox);
    for desk in &office.desks {
        let Some(state) = office.state(desk) else {
            continue;
        };
        let said = drafts
            .get(&state.message_id)
            .map(|raw| content(raw.as_bytes()));
        match state.place {
            DraftPlace::Server => assert_eq!(said.as_ref(), Some(&desk.content)),
            DraftPlace::Replaced => assert_ne!(said.as_ref(), Some(&desk.content)),
            place => panic!("{:?} is still {place:?}", desk.content),
        }
    }
    let listed = |mac: &Mac| {
        let rows = mac.rows(LabelRole::Drafts).into_iter();
        rows.map(|row| row.thread_id).collect::<HashSet<_>>()
    };
    for mac in &office.macs {
        assert_eq!(mac.unsent(), 0);
        assert_eq!(listed(mac), listed(&office.macs[0]));
    }
    if !is_disturbed {
        // Nor does one stay beside what was typed over it.
        let held = office.held();
        for said in &held {
            let copies = held.iter().filter(|held| *held == said).count();
            let is_left = office.superseded.contains(&said.text);
            assert!(copies == 1 && !is_left, "{said:?}: {held:?}");
        }
    }
}

/// Not a conflict: the second Mac typed over what it had read.
#[tokio::test(start_paused = true)]
async fn a_draft_gone_on_with_on_another_mac_stays_one() {
    let mac = Mac::new().await;
    let draft = Uuid::now_v7();
    mac.write_and_save(draft, "begun here").await;
    let message = mac.message(draft);
    let other = Mac::on(&mac.server, mac.mailbox).await;
    let opened = other.open(message).await;
    other.write_and_save(opened.id, "finished there").await;
    mac.idle_after(|| mac.engine.sync_now()).await;

    assert_eq!(mac.on_server(), ["finished there"]);
    assert!(mac.server.drafts(mac.mailbox).contains_key(&message));
    for mac in [&mac, &other] {
        assert_eq!(mac.listed(LabelRole::Drafts), ["About finished there"]);
        assert_eq!(mac.unsent(), 0);
    }
    assert_eq!(mac.place(draft), (DraftPlace::Replaced, true));
    assert_eq!(mac.open(message).await.content.text, "finished there");
}

/// Each upload stalls or meets a gateway's error, though everything else works.
#[tokio::test(start_paused = true)]
async fn new_mail_comes_though_every_upload_fails() {
    let gateway = || Ok(problem(502, "bad-gateway", None));
    let stalled = || Err(TransportError("the upload stopped moving".into()));
    for failure in [gateway(), stalled()] {
        let mac = Mac::new().await;
        let inbox = mac.server.label(mac.mailbox, LabelRole::Inbox);
        mac.server
            .deliver(mac.mailbox, "News", "ann@example.org", &[inbox]);
        mac.server.fail_next(is_put, failure);
        let draft = Uuid::now_v7();
        mac.write(draft, "text").await;
        let failed = mac.recorder.count(false);
        mac.save(draft).await;
        let recorder = &mac.recorder;
        recorder.until(|| recorder.count(false) > failed).await;

        assert_eq!(mac.listed(LabelRole::Inbox), ["News"]);
        assert_eq!(mac.on_server(), [""; 0]);
    }
}

/// The rest of the pass, such as pulling what else is new, is no reason to hold up a quit.
#[tokio::test(start_paused = true)]
async fn a_quit_waits_only_until_the_last_save_has_gone() {
    let mac = Mac::new().await;
    // The first pull runs beside the upload. This is the one after the save has gone.
    let (_arrived, _release) = mac.server.gate(nth_to(2, "/changes"));
    mac.write_and_save_offline("last words").await;
    let began = tokio::time::Instant::now();
    mac.engine.finish_saves().await;
    assert_eq!(began.elapsed().as_secs(), 0);
    assert_eq!(mac.on_server(), ["last words"]);
}

/// The last pass failed for a reason that waiting doesn't help, so the next save goes at once.
#[tokio::test(start_paused = true)]
async fn a_quit_waits_for_a_save_that_is_about_to_go() {
    let mac = Mac::new().await;
    let gone = || Ok(problem(400, "bad-request", None));
    mac.server.fail_next(to("/changes"), gone());
    mac.after(false, || mac.engine.sync_now()).await;
    mac.write_and_save_offline("last words").await;
    mac.engine.finish_saves().await;
    assert_eq!(mac.on_server(), ["last words"]);
}

/// The save after the rejected one was already waiting, written from it.
#[tokio::test(start_paused = true)]
async fn a_save_behind_one_the_server_rejects_is_no_conflict() {
    let mac = Mac::new().await;
    let draft = Uuid::now_v7();
    mac.write_and_save(draft, "first").await;
    let (arrived, release) = mac.server.gate(to("/actions"));
    mac.server.reject_next("too-large");
    for text in ["second", "third"] {
        mac.write(draft, text).await;
        mac.save(draft).await;
        if text == "second" {
            // On its way, so the next doesn't take its place.
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }
    arrived.await.unwrap();
    mac.idle_after(|| release.send(()).unwrap()).await;

    assert_eq!(mac.on_server(), ["third"]);
}

impl Mac {
    /// The server says which Mailboxes there are.
    async fn hear(&self) {
        self.idle_after(|| self.engine.refresh_mailboxes()).await;
    }

    fn stranded(&self) -> Vec<Uuid> {
        let stranded = self.store().stranded_drafts().unwrap();
        stranded.into_iter().map(|(_, draft)| draft.id).collect()
    }
}

/// The backup is from before the Mailbox was made, so this Mac has the only copy.
#[tokio::test(start_paused = true)]
async fn a_restore_that_loses_the_mailbox_strands_its_drafts() {
    let mut mac = Mac::new().await;
    let draft = Uuid::now_v7();
    mac.write_and_save(draft, "only here").await;
    mac.server.restore();
    mac.server.hide_mailbox(mac.mailbox);
    mac.hear().await;

    for _ in 0..2 {
        assert_eq!(mac.place(draft), (DraftPlace::Here, false));
        assert_eq!(mac.unsent(), 1);
        assert_eq!(mac.stranded(), [draft]);
        mac.killed().await;
        mac.idle_after(|| mac.engine.start()).await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_mailbox_that_returns_after_a_restore_gets_its_drafts_back() {
    for (relaunches, is_listed) in [(false, false), (true, false), (false, true), (true, true)] {
        let mut mac = Mac::new().await;
        let draft = Uuid::now_v7();
        let mut backup = mac.backup();
        if is_listed {
            mac.write_and_save(draft, "first").await;
            backup = mac.backup();
        }
        mac.write_and_save(draft, "second").await;
        mac.server.hide_mailbox(mac.mailbox);
        mac.hear().await;
        if relaunches {
            mac.killed().await;
            mac.idle_after(|| mac.engine.start()).await;
        }
        mac.server.return_mailbox(mac.mailbox);

        mac.restored_with(backup).await;

        let texts: &[&str] = if is_listed {
            &["first", "second"]
        } else {
            &["second"]
        };
        assert_eq!(mac.on_server(), texts);
        assert_eq!(mac.place(draft), (DraftPlace::Server, true));
        assert_eq!(mac.unsent(), 0);
    }
}

/// With no restore between, what is missing was deleted.
#[tokio::test(start_paused = true)]
async fn a_mailbox_that_returns_as_it_was_is_told_nothing() {
    let mut mac = Mac::new().await;
    let (kept, deleted) = (Uuid::now_v7(), Uuid::now_v7());
    mac.write_and_save(kept, "kept").await;
    mac.write_and_save(deleted, "deleted").await;
    let message = mac.message(deleted);
    mac.server.hide_mailbox(mac.mailbox);
    mac.hear().await;
    assert_eq!((mac.unsent(), mac.stranded().len()), (0, 0));
    mac.killed().await;
    mac.idle_after(|| mac.engine.start()).await;
    mac.server.return_mailbox(mac.mailbox);
    mac.server.delete(mac.mailbox, message);

    mac.hear().await;

    assert_eq!(mac.on_server(), ["kept"]);
    assert_eq!(mac.saves().len(), 2);
    assert_eq!(mac.place(kept).0, DraftPlace::Server);
    assert_eq!(mac.place(deleted), (DraftPlace::Replaced, false));
    assert_eq!((mac.unsent(), mac.stranded().len()), (0, 0));
}

/// The Labels are of one History and the Messages of the next.
#[tokio::test(start_paused = true)]
async fn a_restore_between_two_pages_loses_no_draft() {
    let mac = Mac::new().await;
    let draft = Uuid::now_v7();
    mac.write_and_save(draft, "first").await;
    let backup = mac.backup();
    mac.write_and_save(draft, "second").await;
    mac.server.expire_changes(mac.mailbox);
    mac.server.edit(mac.mailbox, |mailbox| {
        mailbox.oldest += 1;
        mailbox.summary.version += 1;
    });
    let (arrived, release) = mac.server.gate(to("/messages"));
    mac.engine.sync_now();
    arrived.await.unwrap();
    let release = async { release.send(()).unwrap() };
    tokio::join!(mac.restored_with(backup), release);

    assert_eq!(mac.on_server(), ["first", "second"]);
    assert_eq!(mac.place(draft).0, DraftPlace::Server);
}

/// Two windows came to write the same draft, since the server kept the first one's text as it.
#[tokio::test(start_paused = true)]
async fn two_windows_on_one_draft_each_keep_what_they_say() {
    let mac = Mac::new().await;
    let draft = Uuid::now_v7();
    mac.write_and_save(draft, "start").await;
    let original = mac.message(draft);
    mac.save_elsewhere(original, "theirs");
    mac.server.lose_next_results();
    // The answer is lost, and the save doesn't go again until a pull has brought the copy.
    let asked = AtomicUsize::new(0);
    let second =
        move |r: &Request| r.method == Method::Head && asked.fetch_add(1, Ordering::SeqCst) == 1;
    mac.server
        .fail_next(second, Ok(problem(502, "bad-gateway", None)));
    mac.write(draft, "mine").await;
    mac.save(draft).await;
    let copy = || {
        let drafts = mac.server.drafts(mac.mailbox);
        let mut copies = drafts.iter().filter(|(_, raw)| read(raw).text == "mine");
        copies.next().map(|(id, _)| *id)
    };
    let shows = || copy().is_some_and(|id| mac.store().thread(mac.mailbox, id).unwrap().len() == 1);
    mac.recorder.until(shows).await;
    let copy = copy().unwrap();
    let second = mac.open(copy).await.id;
    assert_ne!(second, draft);
    mac.recorder.until(|| mac.message(draft) == copy).await;
    mac.go_offline().await;

    mac.write(second, "in the second window").await;
    mac.save(second).await;
    mac.write(draft, "in the first window").await;
    mac.save(draft).await;
    mac.go_online().await;

    let texts = ["in the first window", "in the second window", "theirs"];
    assert_eq!(mac.on_server(), texts);
}

/// Both saves are given up with the Mailbox. The first never reached the server.
#[tokio::test(start_paused = true)]
async fn a_draft_whose_saves_went_with_the_mailbox_is_written_from_what_the_server_has() {
    let mut mac = Mac::new().await;
    let draft = Uuid::now_v7();
    mac.write_and_save(draft, "first").await;
    let lost = Err(TransportError("lost".into()));
    mac.server.fail_next(to("/actions"), lost);
    mac.write(draft, "second").await;
    let failed = mac.recorder.count(false);
    mac.save(draft).await;
    let recorder = &mac.recorder;
    recorder.until(|| recorder.count(false) > failed).await;
    mac.server.set_offline(true);
    mac.write(draft, "third").await;
    mac.save(draft).await;
    assert_eq!(mac.unsent(), 2);
    mac.server.hide_mailbox(mac.mailbox);
    mac.server.set_offline(false);
    mac.hear().await;
    mac.server.return_mailbox(mac.mailbox);
    mac.hear().await;

    mac.killed().await;
    mac.idle_after(|| mac.engine.start()).await;

    assert_eq!(mac.on_server(), ["third"]);
}

/// An upload that never ends, in one of two Mailboxes.
#[tokio::test(start_paused = true)]
async fn nothing_but_the_draft_waits_for_an_upload() {
    let (server, mailbox) = server();
    let other = server.add_mailbox();
    let mac = Mac::on(&server, mailbox).await;
    let deliver = |mailbox, subject| {
        let inbox = server.label(mailbox, LabelRole::Inbox);
        server.deliver(mailbox, subject, "ann@example.org", &[inbox])
    };
    let mail = deliver(mailbox, "Old");
    mac.idle_after(|| mac.engine.sync_now()).await;
    let (arrived, release) = server.gate(is_put);
    let draft = Uuid::now_v7();
    mac.write(draft, "slow").await;
    mac.save(draft).await;
    arrived.await.unwrap();

    for mailbox in [mailbox, other] {
        deliver(mailbox, "News");
    }
    mac.engine.sync_now();
    let message = mac.message(draft);
    for id in [mail.id, message] {
        let starred = mac.engine.set_flag(mailbox, vec![id], Flag::Starred, true);
        starred.await.unwrap();
    }
    tokio::time::sleep(Duration::from_secs(5)).await;

    assert_eq!(mac.listed(LabelRole::Inbox), ["News", "Old"]);
    let inbox = View {
        mailbox_id: other,
        label_id: server.label(other, LabelRole::Inbox),
    };
    assert_eq!(mac.store().row_count(inbox).unwrap(), 1);
    assert_eq!(server.flags(mailbox, mail.id), [Flag::Starred]);
    mac.idle_after(|| release.send(()).unwrap()).await;
    assert_eq!(server.flags(mailbox, message), [Flag::Read, Flag::Starred]);
}

/// Each upload takes over a minute, and the person never stops for so long.
#[tokio::test(start_paused = true)]
async fn typing_on_during_a_slow_upload_still_gets_some_of_it_through() {
    let mac = Mac::new().await;
    let draft = Uuid::now_v7();
    mac.server.slow_uploads(Duration::from_secs(65));
    for n in 0..60 {
        mac.write(draft, &format!("text {n}")).await;
        mac.save(draft).await;
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
    assert!(mac.saves().len() >= 3, "{:?}", mac.saves().len());
    tokio::time::sleep(Duration::from_secs(300)).await;
    assert_eq!(mac.on_server(), ["text 59"]);
}

#[tokio::test(start_paused = true)]
async fn an_upload_that_keeps_failing_holds_back_only_its_draft() {
    let mac = Mac::new().await;
    let inbox = mac.server.label(mac.mailbox, LabelRole::Inbox);
    let mail = mac
        .server
        .deliver(mac.mailbox, "Old", "ann@example.org", &[inbox]);
    mac.idle_after(|| mac.engine.sync_now()).await;
    mac.server.refuse_uploads(Some(503));
    let draft = Uuid::now_v7();
    mac.write(draft, "stuck").await;
    mac.save(draft).await;
    tokio::time::sleep(Duration::from_secs(40)).await;
    let message = mac.message(draft);
    let set = |ids, set| mac.engine.set_flag(mac.mailbox, ids, Flag::Starred, set);
    set(vec![mail.id], true).await.unwrap();
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert_eq!(mac.server.flags(mac.mailbox, mail.id), [Flag::Starred]);

    // What shares an Action with the draft keeps its place behind that.
    mac.go_offline().await;
    set(vec![mail.id, message], false).await.unwrap();
    set(vec![message, mail.id], true).await.unwrap();
    set(vec![mail.id], false).await.unwrap();
    mac.server.set_offline(false);
    mac.engine.network_changed();
    tokio::time::sleep(Duration::from_secs(5)).await;
    mac.server.refuse_uploads(None);
    mac.idle_after(|| mac.engine.network_changed()).await;

    assert_eq!(mac.server.flags(mac.mailbox, mail.id), [] as [Flag; 0]);
    let flags = mac.server.flags(mac.mailbox, message);
    assert_eq!(flags, [Flag::Read, Flag::Starred]);
}

/// The link stops passing packets without going down.
#[tokio::test(start_paused = true)]
async fn quitting_ends_in_time_whatever_hangs() {
    let hangs: [fn(&Request) -> bool; 4] = [
        |r| r.method == Method::Head,
        is_put,
        |r| r.path.ends_with("/actions"),
        |r| r.path.ends_with("/changes"),
    ];
    for (n, hangs) in hangs.into_iter().enumerate() {
        let mut mac = Mac::new().await;
        let (arrived, _release) = mac.server.gate(hangs);
        let draft = Uuid::now_v7();
        mac.write(draft, "last words").await;
        mac.save(draft).await;
        let began = tokio::time::Instant::now();
        let quit = async {
            arrived.await.unwrap();
            mac.engine.finish_saves().await;
            mac.engine.stop().await;
        };
        let quit = tokio::time::timeout(Duration::from_secs(600), quit).await;
        assert!(quit.is_ok(), "{n} never ends");
        assert!(
            began.elapsed() < Duration::from_secs(4),
            "{n}: {:?}",
            began.elapsed()
        );
        mac.killed().await;
        mac.idle_after(|| mac.engine.start()).await;
        assert_eq!(mac.on_server(), ["last words"]);
    }
}

#[tokio::test(start_paused = true)]
async fn new_mail_comes_though_a_save_is_never_answered() {
    let mac = Mac::new().await;
    let inbox = mac.server.label(mac.mailbox, LabelRole::Inbox);
    mac.server
        .deliver(mac.mailbox, "News", "ann@example.org", &[inbox]);
    let silence = Err(TransportError("timed out".into()));
    mac.server.fail_next(to("/actions"), silence);
    let draft = Uuid::now_v7();
    mac.write(draft, "text").await;
    let failed = mac.recorder.count(false);
    mac.save(draft).await;
    let recorder = &mac.recorder;
    recorder.until(|| recorder.count(false) > failed).await;
    assert_eq!(mac.listed(LabelRole::Inbox), ["News"]);
}
