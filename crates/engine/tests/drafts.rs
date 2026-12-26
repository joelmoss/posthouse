//! Drafts: what is typed is kept here at once, saved to the server after, and never lost
//! (docs/engine.md, "Drafts").

mod support;

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use posthouse_engine::engine::{
    Engine, EngineConfig, EngineError, Observer, Seams, SignedOutReason, SyncStatus,
    TokenSaveError, TokenStore,
};
use posthouse_engine::log::{LogLevel, Logger};
use posthouse_engine::store::{DraftContent, DropReason, LabelChange, Row, Store, View};
use posthouse_engine::sync::AppVersion;
use posthouse_engine::sync::transport::Method;
use posthouse_mime::{Draft, build_draft, read_draft};
use posthouse_protocol::{Change, Flag, LabelRole, Message, Platform, TokenPair};
use support::{FakeServer, WallClock, problem, to};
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
        let dir = tempfile::tempdir().unwrap();
        let clock = WallClock::new();
        let (engine, recorder) = open(server, dir.path(), &clock);
        let mac = Mac {
            server: server.clone(),
            engine,
            recorder,
            clock,
            dir,
            mailbox,
        };
        mac.idle_after(|| mac.engine.start()).await;
        mac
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
    assert_eq!(mac.uploads(Method::Head), 2);
    assert_eq!(mac.uploads(Method::Put), 1);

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
}

#[tokio::test(start_paused = true)]
async fn after_a_conflict_later_saves_go_to_the_copy_the_server_kept() {
    let mac = Mac::new().await;
    let draft = Uuid::now_v7();
    mac.write_and_save(draft, "start").await;
    let original = mac.message(draft);
    mac.server
        .save_elsewhere(mac.mailbox, original, &elsewhere("theirs"));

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
    let drafts = mac.server.drafts(mac.mailbox);
    let headers: Vec<_> = drafts
        .values()
        .map(|raw| read_draft(raw.as_bytes()).unwrap().message_id)
        .collect();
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
    mac.server
        .save_elsewhere(mac.mailbox, original, &elsewhere("theirs"));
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
    mac.server
        .save_elsewhere(mac.mailbox, original, &elsewhere("theirs"));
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
