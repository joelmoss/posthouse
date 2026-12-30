//! An in-memory server for the engine's tests, built on the protocol types.
//! It answers the calls the sync client makes as the sync spec says, and
//! lets a test script failures, hold requests and see what was sent.

#![allow(dead_code)]

pub mod mac;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use posthouse_engine::sync::transport::{
    BoxFuture, LiveAnswer, LiveEvent, LiveSocket, Method, Request, Response, Streamed, Transport,
    TransportError,
};
use posthouse_protocol::{
    Action, ActionOutcome, ActionResult, ActionResults, Actions, Addresses, Change, Changes,
    Deleted, DeletedKind, Flag, Label, LabelNameRefusal, LabelRole, Labels, MailboxRoles,
    MailboxSummary, Me, Message, Messages, NewName, Nudge, PasskeyOptions, PasswordSignIn, Person,
    Problem, PublicKeyOptions, Refresh, SavedAs, SavedBecause, TokenPair, UserSummary,
    WorkspaceSummary, change_labels_of, free_label_name, is_meant_for, is_to_be_deleted,
    rename_labels,
};
use serde::Serialize;
use tokio::sync::{Barrier, Notify, mpsc, oneshot};
use tokio::time::Instant;
use uuid::Uuid;

pub const APP: &str = "mac 1.4.0 (212)";
pub const PASSWORD: &str = "correct horse battery staple";
pub const SIGN_IN_ADDRESS: &str = "joel@example.com";
pub const WORKSPACE: Uuid = Uuid::from_u128(0xa1);

/// A wall clock for `Seams::clock` that follows tokio's paused clock, and
/// that a test can move on, as a sleep does, or set back, as NTP may.
#[derive(Clone)]
pub struct WallClock {
    wall: SystemTime,
    tokio_start: Instant,
    /// How far it has run ahead of tokio's clock, as in a sleep.
    slept: Arc<Mutex<Duration>>,
    /// How far it has been set back.
    set_back: Arc<Mutex<Duration>>,
}

impl WallClock {
    /// Call inside the test's runtime, where tokio's clock is.
    pub fn new() -> WallClock {
        WallClock {
            wall: SystemTime::now(),
            tokio_start: Instant::now(),
            slept: Arc::default(),
            set_back: Arc::default(),
        }
    }

    pub fn now(&self) -> SystemTime {
        self.wall + self.tokio_start.elapsed() + *self.slept.lock().unwrap()
            - *self.set_back.lock().unwrap()
    }

    /// For `Seams::clock`.
    pub fn seam(&self) -> posthouse_engine::engine::Clock {
        let clock = self.clone();
        Arc::new(move || clock.now())
    }

    /// The Mac sleeps for `long`: the wall clock moves on, tokio's doesn't.
    pub fn sleep_through(&self, long: Duration) {
        *self.slept.lock().unwrap() += long;
    }

    /// The wall clock is corrected backwards by `by`.
    pub fn set_back(&self, by: Duration) {
        *self.set_back.lock().unwrap() += by;
    }
}

/// One request the server saw.
#[derive(Clone, Debug)]
pub struct Seen {
    pub method: Method,
    pub path: String,
    pub query: Vec<(String, String)>,
    pub app: Option<String>,
    pub bearer: Option<String>,
    /// The request's own timeout, if it has one.
    pub timeout: Option<Duration>,
    /// Its `Range` header, if it has one.
    pub range: Option<String>,
    /// The `Content-Range` of an upload.
    pub content_range: Option<String>,
    pub at: Instant,
}

impl Seen {
    pub fn query(&self, name: &str) -> Option<&str> {
        self.query
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
    }
}

/// A log shared by the server and the test's callbacks, to check order.
pub type Events = Arc<Mutex<Vec<String>>>;

#[derive(Clone)]
pub struct FakeMailbox {
    pub summary: MailboxSummary,
    pub labels: Vec<Label>,
    pub messages: Vec<Message>,
    pub deleted: Vec<Deleted>,
    /// Changes since a version below this have expired.
    pub oldest: i64,
    /// The Actions applied or rejected, in order, with their results.
    pub acted: Vec<(Action, ActionResult)>,
    /// The Thread each Message in Junk left for its own, which it goes back to.
    pub left: BTreeMap<Uuid, Uuid>,
    /// The hashes of the raw messages uploaded.
    pub uploads: BTreeSet<String>,
    /// The Messages that have been sent, each with its raw message.
    pub sent: BTreeMap<Uuid, String>,
    /// The Messages deleted for good that were drafts whose message had gone already.
    pub deleted_marked: BTreeSet<Uuid>,
    /// Whether it is on a server from before drafts were marked so.
    pub knows_no_marks: bool,
    /// What Actions have done to its Messages, which a restore doesn't undo here, or a test could
    /// never see what was done just before one.
    pub done: Done,
}

/// The raw messages, by hash, of the Messages that Actions have moved to Trash, deleted for good or
/// sent.
#[derive(Clone, Default)]
pub struct Done {
    pub binned: BTreeSet<String>,
    pub destroyed: BTreeSet<String>,
    /// The raw message of each Delivery made, in order: those that go out, and those that a person
    /// must look into, since they may have gone before a restore.
    pub delivered: Vec<String>,
    pub uncertain: Vec<String>,
    /// The Messages deleted for good, by an Action or by a test.
    pub deleted: BTreeSet<Uuid>,
    /// The raw message of each save that was kept as another draft since its own had been deleted.
    pub saved_too_late: Vec<String>,
}

impl FakeMailbox {
    pub fn bump(&mut self) -> i64 {
        self.summary.version += 1;
        self.summary.version
    }

    /// The Messages as the server gives them.
    fn given(&self) -> Vec<Message> {
        let mut messages = self.messages.clone();
        if self.knows_no_marks {
            for message in &mut messages {
                message.was_sent = None;
            }
        }
        messages
    }

    /// Whether the Message is a draft whose message went already.
    pub fn is_marked(&self, id: Uuid) -> bool {
        let mut messages = self.messages.iter();
        messages.any(|m| m.id == id && m.was_sent == Some(true))
    }

    /// Deletes a Label at the version the Mailbox has reached, as the server does.
    fn remove_label(&mut self, id: Uuid) {
        let version = self.summary.version;
        let mut labels = self.labels.iter();
        let inbox = labels.find(|label| label.role == Some(LabelRole::Inbox));
        let inbox = inbox.map(|label| label.id);
        for message in &mut self.messages {
            if message.labels.contains(&id) {
                change_labels_of(&mut message.labels, &[], &[id], inbox);
                message.version = version;
            }
        }
        self.labels.retain(|label| label.id != id);
        self.deleted.push(Deleted {
            kind: DeletedKind::Label,
            id,
            version,
        });
    }
}

struct Scripted {
    matches: Box<dyn Fn(&Request) -> bool + Send>,
    answer: Result<Response, TransportError>,
}

struct Cut {
    matches: Box<dyn Fn(&Request) -> bool + Send>,
    after: usize,
}

struct Gate {
    matches: Box<dyn Fn(&Request) -> bool + Send>,
    arrived: Option<oneshot::Sender<()>>,
    release: Option<oneshot::Receiver<()>>,
}

struct State {
    user: Uuid,
    /// The history the Mailboxes' versions belong to.
    history: Uuid,
    mailboxes: BTreeMap<Uuid, FakeMailbox>,
    access: Vec<String>,
    refresh: Option<String>,
    issued: u32,
    page_size: usize,
    scripted: Vec<Scripted>,
    gates: Vec<Gate>,
    /// Signed-in requests to hold at the barrier, and the barrier.
    barrier: Option<(usize, Arc<Barrier>)>,
    /// Answers to hold on their way back.
    late: Vec<Gate>,
    seen: Vec<Seen>,
    clock: u32,
    /// Raw messages, by the hash they are served under.
    raws: BTreeMap<String, Vec<u8>>,
    /// It is from before a message could be had without what its attachments hold.
    without_bodies: bool,
    /// What to give for a message without what its attachments hold, by hash, if not as parsed.
    shown: BTreeMap<String, Vec<u8>>,
    /// Ends the tag of each part, so that another says it holds something else.
    part_tag: u32,
    cuts: Vec<Cut>,
    /// Every request goes unanswered.
    offline: bool,
    /// The Mailboxes the User can't open for now.
    hidden: BTreeMap<Uuid, FakeMailbox>,
    upload_time: Duration,
    refuse_uploads: Option<u16>,
    /// The unfinished uploads, by Mailbox and hash: how long each is to be, and what is here of it.
    partials: BTreeMap<(Uuid, String), (u64, Vec<u8>)>,
    /// How many more bytes of uploads arrive before the connection is lost, if a test asked.
    upload_left: Option<usize>,
    /// Whether every part of an upload is forgotten as soon as it is taken.
    forgets_parts: bool,
    trouble: Vec<Trouble>,
    past: Past,
    /// The restore to make once this many more requests have come.
    restoring: Option<(usize, Backup)>,
    /// How many requests are answered before it goes offline, if a test asked.
    answers_left: Option<usize>,
    lose_results: bool,
    reject: Option<&'static str>,
    /// How many Actions of the next batch are applied before the server fails.
    fail_after: Option<usize>,
    live: LiveState,
}

/// What goes wrong with every request that matches, until it is over.
struct Trouble {
    matches: Box<dyn Fn(&Request) -> bool + Send>,
    /// How long the request goes unanswered first.
    after: Duration,
    /// A problem's status and its `Retry-After`, or none if no answer comes.
    answer: Option<(u16, Option<u64>)>,
}

/// What some Mailboxes held.
pub type Backup = Vec<(Uuid, FakeMailbox)>;

/// Which raw messages the Mailboxes have held, by hash.
#[derive(Clone, Default)]
pub struct Past {
    /// Each with a History it was held in.
    pub held: BTreeSet<(Uuid, String)>,
    /// Those another took the place of, or that were deleted. A restore is neither.
    pub gone: BTreeSet<String>,
    /// Those that were in Trash.
    pub trashed: BTreeSet<String>,
    /// Those held now, in this History.
    pub now: BTreeSet<String>,
    pub history: Uuid,
}

impl State {
    fn mailbox(&mut self, id: Uuid) -> &mut FakeMailbox {
        let mailbox = self.mailboxes.get_mut(&id).or(self.hidden.get_mut(&id));
        mailbox.unwrap()
    }

    fn note_past(&mut self) {
        let mut now = BTreeSet::new();
        for mailbox in self.mailboxes.values().chain(self.hidden.values()) {
            let trash = |l: &&Label| l.role == Some(LabelRole::Trash);
            let trash = mailbox.labels.iter().find(trash).map(|l| l.id);
            for message in &mailbox.messages {
                now.insert(message.raw.clone());
                if trash.is_some_and(|trash| message.labels.contains(&trash)) {
                    self.past.trashed.insert(message.raw.clone());
                }
            }
        }
        let past = &mut self.past;
        if past.history == self.history {
            past.gone.extend(past.now.difference(&now).cloned());
        }
        past.history = self.history;
        past.held
            .extend(now.iter().map(|raw| (self.history, raw.clone())));
        past.now = now;
    }

    fn restore_to(&mut self, backup: Backup) {
        self.history = Uuid::now_v7();
        for (id, held) in backup {
            for message in &held.messages {
                self.past.gone.remove(&message.raw);
                self.past.trashed.remove(&message.raw);
            }
            let mailbox = self.mailbox(id);
            let done = std::mem::take(&mut mailbox.done);
            *mailbox = held;
            mailbox.done = done;
        }
        self.note_past();
    }
}

/// The fake live endpoint. Off until a test calls `accept_live`: until then
/// a live connection never opens, as with a transport that has none.
#[derive(Default)]
struct LiveState {
    accepting: bool,
    /// The open socket's end, as the server writes to it.
    socket: Option<mpsc::UnboundedSender<LiveEvent>>,
    /// Each socket opened: when, and with which access token.
    opened: Vec<(Instant, String)>,
    changed: Arc<Notify>,
    /// How long opening a socket takes.
    delay: Duration,
    /// How many sockets the engine closed with a Close.
    closes: usize,
    /// How long the server takes to answer a Close.
    close_delay: Duration,
    /// How many pings the engine sent.
    pings: usize,
    /// The payload of the engine's last ping.
    last_ping: Vec<u8>,
    /// Sockets the server dropped without a word: still open to the
    /// engine, which hears nothing more on them.
    silent: Vec<mpsc::UnboundedSender<LiveEvent>>,
}

#[derive(Clone)]
pub struct FakeServer {
    state: Arc<Mutex<State>>,
    pub events: Events,
}

impl FakeServer {
    pub fn new() -> FakeServer {
        FakeServer {
            state: Arc::new(Mutex::new(State {
                user: Uuid::now_v7(),
                history: Uuid::now_v7(),
                mailboxes: BTreeMap::new(),
                access: Vec::new(),
                refresh: None,
                issued: 0,
                page_size: 500,
                scripted: Vec::new(),
                gates: Vec::new(),
                barrier: None,
                late: Vec::new(),
                seen: Vec::new(),
                clock: 0,
                raws: BTreeMap::new(),
                without_bodies: false,
                shown: BTreeMap::new(),
                part_tag: 0,
                cuts: Vec::new(),
                offline: false,
                hidden: BTreeMap::new(),
                upload_time: Duration::ZERO,
                refuse_uploads: None,
                partials: BTreeMap::new(),
                upload_left: None,
                forgets_parts: false,
                trouble: Vec::new(),
                past: Past::default(),
                restoring: None,
                answers_left: None,
                lose_results: false,
                reject: None,
                fail_after: None,
                live: LiveState::default(),
            })),
            events: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    /// A token pair, as a sign-in would give.
    pub fn sign_in(&self) -> TokenPair {
        issue(&mut self.state())
    }

    pub fn page_size(&self, size: usize) {
        self.state().page_size = size;
    }

    /// Begins a new history, as a restore from a backup does. The test
    /// changes what the Mailboxes hold.
    pub fn restore(&self) {
        self.state().history = Uuid::now_v7();
    }

    /// `restore`, from a backup made before the Device's tokens were issued.
    pub fn restore_without_tokens(&self) {
        self.restore();
        self.revoke();
    }

    /// Everyone who signs in from now on is this User.
    pub fn set_user(&self, user: Uuid) {
        self.state().user = user;
    }

    pub fn user(&self) -> Uuid {
        self.state().user
    }

    pub fn history(&self) -> Uuid {
        self.state().history
    }

    /// Names the Mailbox, as the website does: everybody who can open it is nudged `me`, and its
    /// version stays. With none, the server is one from before Mailboxes had names.
    pub fn name_mailbox(&self, mailbox: Uuid, name: Option<&str>) {
        self.edit(mailbox, |held| held.summary.name = name.map(str::to_owned));
        if self.live_is_open() {
            self.nudge(&Nudge::Me);
        }
    }

    /// A new Mailbox with every System label but Drafts.
    pub fn add_mailbox(&self) -> Uuid {
        let id = Uuid::now_v7();
        let mut mailbox = FakeMailbox {
            summary: MailboxSummary {
                id,
                workspace_id: WORKSPACE,
                primary_address: Some(format!("box-{}@example.com", &id.to_string()[..8])),
                name: None,
                addresses: Vec::new(),
                version: 1,
            },
            labels: Vec::new(),
            messages: Vec::new(),
            deleted: Vec::new(),
            oldest: 0,
            acted: Vec::new(),
            left: BTreeMap::new(),
            uploads: BTreeSet::new(),
            sent: BTreeMap::new(),
            deleted_marked: BTreeSet::new(),
            knows_no_marks: false,
            done: Done::default(),
        };
        for (name, role) in [
            ("Inbox", LabelRole::Inbox),
            ("Archive", LabelRole::Archive),
            ("Sent", LabelRole::Sent),
            ("Junk", LabelRole::Junk),
            ("Trash", LabelRole::Trash),
        ] {
            mailbox.labels.push(Label {
                id: Uuid::now_v7(),
                version: 1,
                name: name.into(),
                role: Some(role),
            });
        }
        self.state().mailboxes.insert(id, mailbox);
        id
    }

    /// Takes the Mailbox from the User, until `return_mailbox`. Nothing in it changes.
    pub fn hide_mailbox(&self, id: Uuid) {
        let mut state = self.state();
        let hidden = state.mailboxes.remove(&id).unwrap();
        state.hidden.insert(id, hidden);
    }

    pub fn return_mailbox(&self, id: Uuid) {
        let mut state = self.state();
        let hidden = state.hidden.remove(&id).unwrap();
        state.mailboxes.insert(id, hidden);
    }

    /// Each upload takes this long, from now on.
    pub fn slow_uploads(&self, long: Duration) {
        self.state().upload_time = long;
    }

    /// Every request that matches fails, from now on: with this status and `Retry-After`, or with
    /// no answer at all.
    pub fn fail_always(
        &self,
        matches: impl Fn(&Request) -> bool + Send + 'static,
        after: Duration,
        answer: Option<(u16, Option<u64>)>,
    ) {
        self.state().trouble.push(Trouble {
            matches: Box::new(matches),
            after,
            answer,
        });
    }

    /// Ends what `fail_always` began.
    pub fn recover(&self) {
        self.state().trouble.clear();
    }

    /// Every upload is refused with this status, from now on, or none is.
    pub fn refuse_uploads(&self, status: Option<u16>) {
        self.state().refuse_uploads = status;
    }

    /// The connection is lost once this many more bytes of uploads have arrived.
    pub fn cut_uploads_after(&self, bytes: usize) {
        self.state().upload_left = Some(bytes);
    }

    /// The unfinished uploads go, as they do after 24 hours or when the server starts again.
    pub fn lose_partials(&self) {
        self.state().partials.clear();
    }

    /// From now on it keeps no part of an upload, or does again.
    pub fn forget_parts(&self, forgets: bool) {
        self.state().forgets_parts = forgets;
    }

    /// How many bytes it holds of each unfinished upload.
    pub fn partials(&self) -> Vec<usize> {
        let state = self.state();
        state
            .partials
            .values()
            .map(|(_, held)| held.len())
            .collect()
    }

    pub fn remove_mailbox(&self, id: Uuid) {
        self.state().mailboxes.remove(&id);
    }

    /// The ID of the Mailbox's Label with this role.
    pub fn label(&self, mailbox: Uuid, role: LabelRole) -> Uuid {
        self.state()
            .mailbox(mailbox)
            .labels
            .iter()
            .find(|l| l.role == Some(role))
            .unwrap()
            .id
    }

    /// The Mailbox gets its Drafts.
    pub fn add_drafts(&self, mailbox: Uuid) -> Uuid {
        let id = self.add_label(mailbox, "Drafts");
        self.edit(mailbox, |mailbox| {
            let label = mailbox.labels.last_mut().unwrap();
            label.role = Some(LabelRole::Drafts);
        });
        id
    }

    /// The raw messages of the Mailbox's drafts, by ID.
    pub fn drafts(&self, mailbox: Uuid) -> BTreeMap<Uuid, String> {
        let drafts = self.label(mailbox, LabelRole::Drafts);
        let mut state = self.state();
        let messages = state.mailbox(mailbox).messages.clone();
        messages
            .iter()
            .filter(|m| m.labels.contains(&drafts))
            .map(|m| (m.id, String::from_utf8(state.raws[&m.raw].clone()).unwrap()))
            .collect()
    }

    /// Another Device saves the draft as `raw`.
    pub fn save_elsewhere(&self, mailbox: Uuid, id: Uuid, raw: &[u8]) {
        let hash = sha256(raw);
        self.serve_raw(&hash, raw);
        self.change(mailbox, id, |message| {
            message.subject = posthouse_mime::parse(raw).subject;
            message.raw = hash;
        });
    }

    /// Adds a Label with no role.
    pub fn add_label(&self, mailbox: Uuid, name: &str) -> Uuid {
        let mut state = self.state();
        let mailbox = state.mailboxes.get_mut(&mailbox).unwrap();
        let version = mailbox.bump();
        let id = Uuid::now_v7();
        mailbox.labels.push(Label {
            id,
            version,
            name: name.into(),
            role: None,
        });
        id
    }

    /// Another Device renames the Label.
    pub fn rename_label(&self, mailbox: Uuid, id: Uuid, name: &str) {
        self.edit(mailbox, |mailbox| {
            let version = mailbox.bump();
            let mut labels = mailbox.labels.iter_mut();
            let label = labels.find(|label| label.id == id).unwrap();
            (label.version, label.name) = (version, name.into());
        });
    }

    /// Another Device deletes the Label.
    pub fn delete_label(&self, mailbox: Uuid, id: Uuid) {
        self.edit(mailbox, |mailbox| {
            mailbox.bump();
            mailbox.remove_label(id);
        });
    }

    /// New mail, each later than the last, carrying `labels`.
    pub fn deliver(&self, mailbox: Uuid, subject: &str, from: &str, labels: &[Uuid]) -> Message {
        let mut state = self.state();
        state.clock += 1;
        let minute = state.clock;
        let mailbox = state.mailboxes.get_mut(&mailbox).unwrap();
        let version = mailbox.bump();
        let message = Message {
            id: Uuid::now_v7(),
            thread_id: Uuid::now_v7(),
            version,
            raw: format!("{:064x}", u128::from(minute)),
            size: 1000,
            // A minute apart, from a week ago: inside prefetch's window on
            // any date.
            received_at: humantime::format_rfc3339_seconds(
                SystemTime::now() - Duration::from_secs(7 * 24 * 60 * 60)
                    + Duration::from_secs(60 * u64::from(minute)),
            )
            .to_string(),
            date: None,
            from: vec![Person {
                name: Some(format!("Name of {from}")),
                address: from.into(),
            }],
            to: vec![Person {
                name: None,
                address: mailbox.summary.primary_address.clone().unwrap(),
            }],
            cc: vec![],
            reply_to: vec![],
            subject: subject.into(),
            message_id: None,
            snippet: format!("About {subject}"),
            attachments: vec![],
            labels: labels.to_vec(),
            flags: vec![],
            was_sent: Some(false),
        };
        mailbox.messages.push(message.clone());
        message
    }

    /// New mail whose raw message is `raw`, received at `received_at`.
    pub fn deliver_raw(
        &self,
        mailbox: Uuid,
        raw: &[u8],
        received_at: SystemTime,
        labels: &[Uuid],
    ) -> Message {
        let hash = sha256(raw);
        let message = self.deliver(mailbox, "Raw", "ann@example.org", labels);
        let received_at = humantime::format_rfc3339_seconds(received_at).to_string();
        let mut state = self.state();
        state.raws.insert(hash.clone(), raw.to_vec());
        let stored = state
            .mailboxes
            .get_mut(&mailbox)
            .unwrap()
            .messages
            .iter_mut()
            .find(|m| m.id == message.id)
            .unwrap();
        stored.raw = hash;
        stored.size = raw.len() as i64;
        stored.attachments = posthouse_mime::parse(raw).attachments;
        stored.received_at = received_at;
        stored.clone()
    }

    /// New mail that says all that `raw` does.
    pub fn deliver_parsed(&self, mailbox: Uuid, raw: &[u8], role: LabelRole) -> Message {
        let labels = [self.label(mailbox, role)];
        let message = self.deliver_raw(mailbox, raw, SystemTime::now(), &labels);
        let parsed = posthouse_mime::parse(raw);
        self.change(mailbox, message.id, |message| {
            message.date = parsed.date;
            message.from = parsed.from;
            message.to = parsed.to;
            message.cc = parsed.cc;
            message.reply_to = parsed.reply_to;
            message.subject = parsed.subject;
            message.message_id = parsed.message_id;
            message.snippet = parsed.snippet;
        });
        message
    }

    /// Serves `raw` under `hash`, whether or not it matches.
    pub fn serve_raw(&self, hash: &str, raw: &[u8]) {
        self.state().raws.insert(hash.to_owned(), raw.to_vec());
    }

    /// It answers `404` for a message without what its attachments hold, as an older one does.
    pub fn forget_bodies(&self, forgets: bool) {
        self.state().without_bodies = forgets;
    }

    /// Gives this for the message with this hash without what its attachments hold, as a server
    /// does that listed them otherwise as it came.
    pub fn serve_shown(&self, hash: &str, shown: &[u8]) {
        self.state().shown.insert(hash.to_owned(), shown.to_vec());
    }

    /// Says of every part that it holds something else than it did.
    pub fn retag_parts(&self) {
        self.state().part_tag += 1;
    }

    /// Every request from now on goes unanswered, or answered again.
    pub fn set_offline(&self, offline: bool) {
        let mut state = self.state();
        state.offline = offline;
        state.answers_left = None;
    }

    /// Cuts the next matching download off after `after` bytes of its body.
    pub fn cut_next(&self, matches: impl Fn(&Request) -> bool + Send + 'static, after: usize) {
        self.state().cuts.push(Cut {
            matches: Box::new(matches),
            after,
        });
    }

    /// Cuts nothing more off.
    pub fn drop_cuts(&self) {
        self.state().cuts.clear();
    }

    /// Changes a Message at a new version.
    pub fn change(&self, mailbox: Uuid, id: Uuid, f: impl FnOnce(&mut Message)) {
        let mut state = self.state();
        let mailbox = state.mailboxes.get_mut(&mailbox).unwrap();
        let version = mailbox.bump();
        let message = mailbox.messages.iter_mut().find(|m| m.id == id).unwrap();
        f(message);
        message.version = version;
    }

    pub fn mark_read(&self, mailbox: Uuid, id: Uuid) {
        self.change(mailbox, id, |m| m.flags = vec![Flag::Read]);
    }

    /// Deletes a Message, leaving a deletion marker.
    pub fn delete(&self, mailbox: Uuid, id: Uuid) {
        let mut state = self.state();
        let mailbox = state.mailboxes.get_mut(&mailbox).unwrap();
        let version = mailbox.bump();
        if mailbox.is_marked(id) {
            mailbox.deleted_marked.insert(id);
        }
        mailbox.messages.retain(|m| m.id != id);
        mailbox.done.deleted.insert(id);
        mailbox.deleted.push(Deleted {
            kind: DeletedKind::Message,
            id,
            version,
        });
        state.note_past();
    }

    /// The server is restored from this backup. What that brings back is neither gone nor in Trash,
    /// unless it was then.
    pub fn restore_to(&self, backup: Backup) {
        self.state().restore_to(backup);
    }

    /// The same, once `requests` more have come.
    pub fn restore_after(&self, requests: usize, backup: Backup) {
        self.state().restoring = Some((requests, backup));
    }

    pub fn is_restoring(&self) -> bool {
        self.state().restoring.is_some()
    }

    /// Nothing goes wrong from now on, whatever a test asked for.
    pub fn calm(&self) {
        let mut state = self.state();
        state.offline = false;
        state.answers_left = None;
        state.lose_results = false;
        state.reject = None;
        state.restoring = None;
        state.trouble.clear();
        state.refuse_uploads = None;
        state.upload_time = Duration::ZERO;
        state.upload_left = None;
        state.forgets_parts = false;
    }

    pub fn past(&self) -> Past {
        self.state().past.clone()
    }

    pub fn raw(&self, hash: &str) -> Vec<u8> {
        self.state().raws[hash].clone()
    }

    /// Drops every deletion marker, so changes since an older version answer
    /// `410 changes-expired`.
    pub fn expire_changes(&self, mailbox: Uuid) {
        let mut state = self.state();
        let mailbox = state.mailbox(mailbox);
        mailbox.deleted.clear();
        mailbox.oldest = mailbox.summary.version;
    }

    /// Changes the Mailbox as the test likes, such as a server restore that
    /// takes its versions back.
    pub fn edit(&self, mailbox: Uuid, f: impl FnOnce(&mut FakeMailbox)) {
        f(self.state().mailbox(mailbox));
    }

    /// The Actions the server applied or rejected, in order.
    pub fn acted(&self, mailbox: Uuid) -> Vec<Action> {
        let state = self.state();
        let acted = state.mailboxes[&mailbox].acted.iter();
        acted.map(|(action, _)| action.clone()).collect()
    }

    /// The Message's Flags, as the server has them.
    pub fn flags(&self, mailbox: Uuid, id: Uuid) -> Vec<Flag> {
        let state = self.state();
        let mut messages = state.mailboxes[&mailbox].messages.iter();
        messages.find(|m| m.id == id).unwrap().flags.clone()
    }

    /// The Message's Labels, as the server has them.
    pub fn labels(&self, mailbox: Uuid, id: Uuid) -> Vec<Uuid> {
        let state = self.state();
        let mut messages = state.mailboxes[&mailbox].messages.iter();
        messages.find(|m| m.id == id).unwrap().labels.clone()
    }

    /// Answers this many requests more, then none until `set_offline(false)`.
    pub fn cut_off_after(&self, requests: usize) {
        self.state().answers_left = Some(requests);
    }

    /// The next Actions sent are applied, but their answer is lost.
    pub fn lose_next_results(&self) {
        self.state().lose_results = true;
    }

    /// The server fails once it has applied this many Actions of the next batch.
    pub fn fail_after(&self, actions: usize) {
        self.state().fail_after = Some(actions);
    }

    /// The next Action the Device sends is rejected.
    pub fn reject_next(&self, name: &'static str) {
        self.state().reject = Some(name);
    }

    pub fn version(&self, mailbox: Uuid) -> i64 {
        self.state().mailboxes[&mailbox].summary.version
    }

    /// Access tokens stop working, as an hour after they were issued.
    pub fn expire_access_tokens(&self) {
        self.state().access.clear();
    }

    /// Revokes the Device: its tokens stop working, and a refresh answers
    /// `device-revoked`.
    pub fn revoke(&self) {
        let mut state = self.state();
        state.access.clear();
        state.refresh = None;
    }

    /// The next request that matches gets this answer instead.
    pub fn fail_next(
        &self,
        matches: impl Fn(&Request) -> bool + Send + 'static,
        answer: Result<Response, TransportError>,
    ) {
        self.state().scripted.push(Scripted {
            matches: Box::new(matches),
            answer,
        });
    }

    /// As `gate`, but holds the answer, once the server has done what was asked.
    pub fn gate_answer(
        &self,
        matches: impl Fn(&Request) -> bool + Send + 'static,
    ) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (answered, release) = self.gate(matches);
        let mut state = self.state();
        let gate = state.gates.pop().unwrap();
        state.late.push(gate);
        (answered, release)
    }

    /// Holds the next `n` signed-in requests until all `n` have arrived.
    pub fn hold_together(&self, n: usize) {
        self.state().barrier = Some((n, Arc::new(Barrier::new(n))));
    }

    /// Holds the next matching request until the test lets it go. The first
    /// receiver hears it arrive; sending on the second lets it go.
    pub fn gate(
        &self,
        matches: impl Fn(&Request) -> bool + Send + 'static,
    ) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (arrived_tx, arrived_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        self.state().gates.push(Gate {
            matches: Box::new(matches),
            arrived: Some(arrived_tx),
            release: Some(release_rx),
        });
        (arrived_rx, release_tx)
    }

    pub fn requests(&self) -> Vec<Seen> {
        self.state().seen.clone()
    }

    /// The requests whose path ends with `suffix`.
    pub fn requests_to(&self, suffix: &str) -> Vec<Seen> {
        self.requests()
            .into_iter()
            .filter(|s| s.path.ends_with(suffix))
            .collect()
    }

    /// Opens live connections from now on.
    pub fn accept_live(&self) {
        self.state().live.accepting = true;
    }

    /// Opening a socket takes this long from now on.
    pub fn delay_live(&self, delay: Duration) {
        self.state().live.delay = delay;
    }

    /// The server takes this long to answer a Close from now on.
    pub fn delay_live_close(&self, delay: Duration) {
        self.state().live.close_delay = delay;
    }

    /// Each live connection opened: when, and with which access token.
    pub fn live_opened(&self) -> Vec<(Instant, String)> {
        self.state().live.opened.clone()
    }

    /// Waits until `n` live connections have opened.
    pub async fn live_opens(&self, n: usize) {
        loop {
            let changed = Arc::clone(&self.state().live.changed);
            let notified = changed.notified();
            if self.state().live.opened.len() >= n {
                return;
            }
            notified.await;
        }
    }

    /// Says this on the open live connection.
    pub fn say_live(&self, event: LiveEvent) {
        let state = self.state();
        let socket = state.live.socket.as_ref().expect("a live connection");
        let _ = socket.send(event);
    }

    pub fn nudge(&self, nudge: &Nudge) {
        self.say_live(LiveEvent::Text(serde_json::to_string(nudge).unwrap()));
    }

    /// Nudges the Mailbox at its current version.
    pub fn nudge_mailbox(&self, mailbox: Uuid) {
        let version = self.version(mailbox);
        self.nudge(&Nudge::Mailbox {
            mailbox_id: mailbox,
            version,
        });
    }

    /// Closes the live connection with this code.
    pub fn close_live(&self, code: u16) {
        self.say_live(LiveEvent::Closed(Some(code)));
        self.state().live.socket = None;
    }

    /// Breaks the live connection, as a network failure would.
    pub fn lose_live(&self) {
        self.state().live.socket = None;
    }

    /// Drops the live connection without a word, as a server does while
    /// the Mac sleeps: the engine hears nothing more on it, not even an
    /// answer to a ping, and nothing tells it the socket is gone.
    pub fn drop_live_silently(&self) {
        let mut state = self.state();
        if let Some(socket) = state.live.socket.take() {
            state.live.silent.push(socket);
        }
    }

    /// Answers the engine's last ping again on the open socket: a pong
    /// from an earlier wake, still unread.
    pub fn pong_again(&self) {
        let last_ping = self.state().live.last_ping.clone();
        self.say_live(LiveEvent::Pong(last_ping));
    }

    /// How many pings the engine has sent on the live connection.
    pub fn live_pings(&self) -> usize {
        self.state().live.pings
    }

    /// How many sockets the engine has closed with a Close.
    pub fn live_closes(&self) -> usize {
        self.state().live.closes
    }

    /// Whether the engine still holds the live connection open.
    pub fn live_is_open(&self) -> bool {
        self.state()
            .live
            .socket
            .as_ref()
            .is_some_and(|socket| !socket.is_closed())
    }

    fn event(&self, event: String) {
        self.events.lock().unwrap().push(event);
    }
}

/// A hash as the sync API writes it.
pub fn sha256(raw: &[u8]) -> String {
    use sha2::Digest;
    sha2::Sha256::digest(raw)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// A request to this path.
pub fn to(suffix: &'static str) -> impl Fn(&Request) -> bool + Send + 'static {
    move |request: &Request| request.path.ends_with(suffix)
}

/// Matches the `n`th request, from 1, whose path ends so, as when the `n`th page is asked for.
pub fn nth_to(n: usize, suffix: &'static str) -> impl Fn(&Request) -> bool + Send + 'static {
    let asked = std::sync::atomic::AtomicUsize::new(0);
    move |request| {
        request.path.ends_with(suffix)
            && asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1 == n
    }
}

/// Whether the request has the server send a draft.
pub fn sends(request: &Request) -> bool {
    let body = request.body.as_deref().unwrap_or_default();
    to("/actions")(request) && String::from_utf8_lossy(body).contains("first_tried_in")
}

/// Whether the request has the server save a draft.
pub fn saves(request: &Request) -> bool {
    let body = request.body.as_deref().unwrap_or_default();
    to("/actions")(request) && String::from_utf8_lossy(body).contains("save_draft")
}

/// An answer with a problem document.
pub fn problem(status: u16, name: &str, retry_after: Option<u64>) -> Response {
    let body = Problem {
        kind: format!("https://posthouse.email/problems/{name}"),
        title: name.into(),
        status,
        detail: None,
        label_id: None,
        addresses: Addresses::NONE,
        retry_at: None,
        version: None,
    };
    let mut headers = vec![(
        "content-type".to_owned(),
        "application/problem+json".to_owned(),
    )];
    if let Some(seconds) = retry_after {
        headers.push(("retry-after".into(), seconds.to_string()));
    }
    Response {
        status,
        headers,
        body: serde_json::to_vec(&body).unwrap(),
    }
}

pub fn json(value: &impl Serialize) -> Response {
    Response {
        status: 200,
        headers: vec![("content-type".into(), "application/json".into())],
        body: serde_json::to_vec(value).unwrap(),
    }
}

fn issue(state: &mut State) -> TokenPair {
    state.issued += 1;
    let n = state.issued;
    let at = |d: Duration| humantime::format_rfc3339_seconds(SystemTime::now() + d).to_string();
    let pair = TokenPair {
        device_id: Uuid::from_u128(0xd),
        access_token: format!("pha_{n}"),
        access_expires_at: at(Duration::from_secs(3600)),
        refresh_token: format!("phr_{n}"),
        refresh_expires_at: at(Duration::from_secs(90 * 86400)),
    };
    state.access.push(pair.access_token.clone());
    state.refresh = Some(pair.refresh_token.clone());
    pair
}

impl Transport for FakeServer {
    /// The answer in chunks of up to 64 bytes, cut off where a test asks.
    fn download(&self, request: Request) -> BoxFuture<Result<Streamed, TransportError>> {
        let cut = {
            let mut state = self.state();
            state
                .cuts
                .iter()
                .position(|c| (c.matches)(&request))
                .map(|i| state.cuts.remove(i).after)
        };
        let answer = self.send(request);
        Box::pin(async move {
            let response = answer.await?;
            let mut body = response.body;
            let cut_off = cut.is_some_and(|after| after < body.len());
            if let Some(after) = cut {
                body.truncate(after);
            }
            let mut chunks: Vec<Result<Vec<u8>, TransportError>> =
                body.chunks(64).map(|c| Ok(c.to_vec())).collect();
            if cut_off {
                chunks.push(Err(TransportError("cut off".into())));
            }
            Ok(Streamed {
                status: response.status,
                headers: response.headers,
                body: Box::pin(futures::stream::iter(chunks)),
            })
        })
    }

    fn send(&self, request: Request) -> BoxFuture<Result<Response, TransportError>> {
        let server = self.clone();
        Box::pin(async move {
            let bearer = request
                .header("authorization")
                .and_then(|v| v.strip_prefix("Bearer "))
                .map(str::to_owned);
            server.event(format!(
                "request {} {}",
                request.path,
                bearer.as_deref().unwrap_or("-")
            ));
            let (gate, barrier) = {
                let mut state = server.state();
                state.seen.push(Seen {
                    method: request.method,
                    path: request.path.clone(),
                    query: request.query.clone(),
                    app: request.header("posthouse-app").map(str::to_owned),
                    bearer: bearer.clone(),
                    timeout: request.timeout,
                    range: request.header("range").map(str::to_owned),
                    content_range: request.header("content-range").map(str::to_owned),
                    at: Instant::now(),
                });
                let gate = state
                    .gates
                    .iter()
                    .position(|g| (g.matches)(&request))
                    .map(|i| state.gates.remove(i));
                let barrier = match &mut state.barrier {
                    Some((left, barrier)) if bearer.is_some() => {
                        *left -= 1;
                        let barrier = Arc::clone(barrier);
                        if *left == 0 {
                            state.barrier = None;
                        }
                        Some(barrier)
                    }
                    _ => None,
                };
                (gate, barrier)
            };
            if let Some(barrier) = barrier {
                barrier.wait().await;
            }
            if let Some(mut gate) = gate {
                let _ = gate.arrived.take().unwrap().send(());
                let _ = gate.release.take().unwrap().await;
            }
            let trouble = {
                let state = server.state();
                let mut trouble = state.trouble.iter();
                let trouble = trouble.find(|trouble| (trouble.matches)(&request));
                trouble.map(|trouble| (trouble.after, trouble.answer))
            };
            if let Some((after, answer)) = trouble {
                tokio::time::sleep(after).await;
                let silence = || TransportError("no answer".into());
                let (status, retry_after) = answer.ok_or_else(silence)?;
                return Ok(problem(status, "unavailable", retry_after));
            }
            if request.method == Method::Put {
                let long = server.state().upload_time;
                tokio::time::sleep(long).await;
            }
            // Let other requests in before answering, as a network would.
            tokio::task::yield_now().await;
            let (answer, late) = {
                let mut state = server.state();
                match &mut state.answers_left {
                    Some(0) => state.offline = true,
                    Some(left) => *left -= 1,
                    None => {}
                }
                if state.offline {
                    return Err(TransportError("offline".into()));
                }
                if let Some(i) = state.scripted.iter().position(|s| (s.matches)(&request)) {
                    return state.scripted.remove(i).answer;
                }
                match state.restoring.take() {
                    Some((0, backup)) => state.restore_to(backup),
                    Some((left, backup)) => state.restoring = Some((left - 1, backup)),
                    None => {}
                }
                if request.method == Method::Put && lose_connection(&mut state, &request) {
                    return Err(TransportError("the upload was cut off".into()));
                }
                let answer = answer(&mut state, &request, bearer.as_deref());
                if to("/actions")(&request) {
                    state.note_past();
                }
                if to("/actions")(&request) && std::mem::take(&mut state.lose_results) {
                    return Err(TransportError("the answer was lost".into()));
                }
                let late = state.late.iter().position(|g| (g.matches)(&request));
                let late = late.map(|i| state.late.remove(i));
                (answer, late)
            };
            if let Some(mut late) = late {
                let _ = late.arrived.take().unwrap().send(());
                let _ = late.release.take().unwrap().await;
            }
            if request.path == "/v1/auth/refresh" && answer.status == 200 {
                let pair: TokenPair = serde_json::from_slice(&answer.body).unwrap();
                server.event(format!("refreshed {}", pair.access_token));
            }
            Ok(answer)
        })
    }

    fn live(&self, request: Request) -> BoxFuture<Result<LiveAnswer, TransportError>> {
        let server = self.clone();
        Box::pin(async move { server.open_live(request).await })
    }
}

impl FakeServer {
    /// `GET /v1/live`: refused without a current access token, as the real
    /// server does before the socket opens. A new socket closes the
    /// Device's older one with `1000`.
    async fn open_live(&self, request: Request) -> Result<LiveAnswer, TransportError> {
        let bearer = request
            .header("authorization")
            .and_then(|v| v.strip_prefix("Bearer "))
            .map(str::to_owned);
        if !self.state().live.accepting {
            return Ok(LiveAnswer::Unavailable);
        }
        self.event(format!("live {}", bearer.as_deref().unwrap_or("-")));
        let delay = self.state().live.delay;
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
        let changed = {
            let mut state = self.state();
            state.seen.push(Seen {
                method: request.method,
                path: request.path.clone(),
                query: request.query.clone(),
                app: request.header("posthouse-app").map(str::to_owned),
                bearer: bearer.clone(),
                timeout: request.timeout,
                range: None,
                content_range: None,
                at: Instant::now(),
            });
            if let Some(i) = state.scripted.iter().position(|s| (s.matches)(&request)) {
                return state.scripted.remove(i).answer.map(LiveAnswer::Refused);
            }
            if state.offline {
                return Err(TransportError("offline".into()));
            }
            if !valid_app(request.header("posthouse-app")) {
                return Ok(LiveAnswer::Refused(problem(400, "bad-request", None)));
            }
            let Some(bearer) = bearer.filter(|b| state.access.contains(b)) else {
                return Ok(LiveAnswer::Refused(problem(401, "unauthorized", None)));
            };
            let (socket, events) = mpsc::unbounded_channel();
            // Weak, so a socket the server has let go of can still end.
            let this_socket = socket.downgrade();
            if let Some(older) = state.live.socket.replace(socket) {
                let _ = older.send(LiveEvent::Closed(Some(1000)));
            }
            state.live.opened.push((Instant::now(), bearer));
            let changed = Arc::clone(&state.live.changed);
            let stream = futures::stream::unfold(events, |mut events| async move {
                let event = events.recv().await?;
                Some((event, events))
            });
            (changed, stream, this_socket)
        };
        let (changed, stream, this_socket) = changed;
        changed.notify_waiters();
        let server = self.clone();
        let pinged = self.clone();
        let ping = move |payload: Vec<u8>| -> BoxFuture<bool> {
            let (server, this_socket) = (pinged.clone(), this_socket.clone());
            Box::pin(async move {
                let mut state = server.state();
                state.live.pings += 1;
                state.live.last_ping = payload.clone();
                // Answered only while this is the server's open socket;
                // one the server let go of can't be sent to.
                match (this_socket.upgrade(), state.live.socket.as_ref()) {
                    (Some(socket), Some(current)) if socket.same_channel(current) => {
                        let _ = socket.send(LiveEvent::Pong(payload));
                        true
                    }
                    _ => false,
                }
            })
        };
        Ok(LiveAnswer::Open(LiveSocket::new(stream, ping, move || {
            Box::pin(async move {
                let delay = {
                    let mut state = server.state();
                    state.live.closes += 1;
                    state.live.close_delay
                };
                if !delay.is_zero() {
                    tokio::time::sleep(delay).await;
                }
            })
        })))
    }
}

fn valid_app(value: Option<&str>) -> bool {
    value == Some(APP)
}

fn answer(state: &mut State, request: &Request, bearer: Option<&str>) -> Response {
    if !valid_app(request.header("posthouse-app")) {
        return problem(400, "bad-request", None);
    }
    let body = request.body.as_deref().unwrap_or_default();
    match (request.method, request.path.as_str()) {
        (Method::Post, "/v1/auth/refresh") => {
            let refresh: Refresh = serde_json::from_slice(body).unwrap();
            if state.refresh.as_deref() != Some(refresh.refresh_token.as_str()) {
                let restored = refresh.history.is_some_and(|h| h != state.history);
                let name = if restored {
                    "sign-in-again"
                } else {
                    "device-revoked"
                };
                return problem(401, name, None);
            }
            return json(&issue(state));
        }
        (Method::Post, "/v1/auth/password") => {
            let sign_in: PasswordSignIn = serde_json::from_slice(body).unwrap();
            if sign_in.sign_in_address != SIGN_IN_ADDRESS || sign_in.password != PASSWORD {
                return problem(401, "sign-in-failed", None);
            }
            return json(&issue(state));
        }
        (Method::Post, "/v1/auth/passkey/begin") => {
            return json(&PasskeyOptions {
                challenge_id: Uuid::from_u128(0xc),
                public_key: PublicKeyOptions {
                    challenge: "q83vEjRWeJA".into(),
                    rp_id: "posthouse.email".into(),
                    timeout_ms: 120000,
                    user_verification: "required".into(),
                },
            });
        }
        (Method::Post, "/v1/auth/passkey/finish") => {
            let finish: posthouse_protocol::PasskeySignIn = serde_json::from_slice(body).unwrap();
            if finish.challenge_id != Uuid::from_u128(0xc) {
                return problem(401, "sign-in-failed", None);
            }
            return json(&issue(state));
        }
        _ => {}
    }
    if !bearer.is_some_and(|b| state.access.iter().any(|a| a == b)) {
        return problem(401, "unauthorized", None);
    }
    let path: Vec<&str> = request.path.trim_start_matches('/').split('/').collect();
    let query = |name: &str| {
        request
            .query
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.clone())
    };
    match (request.method, path.as_slice()) {
        (Method::Post, ["v1", "auth", "sign-out"]) => {
            state.access.clear();
            state.refresh = None;
            Response {
                status: 204,
                ..Response::default()
            }
        }
        (Method::Get, ["v1", "me"]) => json(&Me {
            user: UserSummary { id: state.user },
            history: state.history,
            workspaces: vec![WorkspaceSummary {
                id: WORKSPACE,
                name: "Home".into(),
            }],
            mailboxes: state
                .mailboxes
                .values()
                .map(|m| m.summary.clone())
                .collect(),
        }),
        (Method::Post, ["v1", "mailboxes", id, "actions"]) => {
            let mailbox = id.parse::<Uuid>().ok();
            let Some(mailbox) = mailbox.and_then(|id| state.mailboxes.get_mut(&id)) else {
                return problem(404, "not-found", None);
            };
            let Actions {
                history,
                actions,
                some_results,
            } = serde_json::from_slice(body).unwrap();
            if history != state.history {
                return problem(410, "changes-expired", None);
            }
            assert!(actions.len() <= 100, "too many Actions in one batch");
            assert!(body.len() <= 64 * 1024, "too large a batch");
            assert!(some_results);
            // Each batch a second later than the last, so a save moves its draft up the pages.
            state.clock += 1;
            let now = SystemTime::now() + Duration::from_secs(state.clock.into());
            let reject = &mut state.reject;
            let results = actions
                .iter()
                .take(state.fail_after.take().unwrap_or(actions.len()))
                .map(|action| act(mailbox, &state.raws, history, action, reject.take(), now))
                .collect();
            json(&ActionResults { results })
        }
        (Method::Get, ["v1", "mailboxes", id, what]) => {
            let page_size = state.page_size;
            let Some(mailbox) = id
                .parse::<Uuid>()
                .ok()
                .and_then(|id| state.mailboxes.get(&id))
            else {
                return problem(404, "not-found", None);
            };
            match *what {
                "labels" => json(&Labels {
                    labels: mailbox.labels.clone(),
                    version: mailbox.summary.version,
                    history: state.history,
                }),
                "messages" => {
                    let mut messages = mailbox.given();
                    // The cursor names the last one listed, as the server's does.
                    let place = |m: &Message| format!("{} {}", m.received_at, m.id);
                    messages.sort_by_key(|m| std::cmp::Reverse(place(m)));
                    if let Some(last) = query("cursor") {
                        messages.retain(|m| place(m) < last);
                    }
                    let more = messages.len() > page_size;
                    messages.truncate(page_size);
                    let next_cursor = messages.last().filter(|_| more).map(place);
                    json(&Messages {
                        messages,
                        next_cursor,
                        history: state.history,
                    })
                }
                "changes" if query("history") != Some(state.history.to_string()) => {
                    problem(410, "changes-expired", None)
                }
                "changes" => changes(mailbox, query("since"), query("cursor"), page_size),
                _ => problem(404, "not-found", None),
            }
        }
        (Method::Head, ["v1", "mailboxes", id, "raw", hash]) => {
            let Some(mailbox) = id
                .parse::<Uuid>()
                .ok()
                .and_then(|id| state.mailboxes.get(&id))
            else {
                return problem(404, "not-found", None);
            };
            if mailbox.uploads.contains(*hash) {
                return Response {
                    status: 200,
                    ..Response::default()
                };
            }
            let key = (id.parse().unwrap(), (*hash).to_owned());
            let held = state.partials.get(&key).map_or(0, |(_, held)| held.len());
            upload_offset(404, held)
        }
        (Method::Put, ["v1", "mailboxes", _, "raw", _]) if state.refuse_uploads.is_some() => {
            problem(state.refuse_uploads.unwrap(), "unavailable", None)
        }
        (Method::Put, ["v1", "mailboxes", id, "raw", hash]) => {
            assert_eq!(request.header("content-type"), Some("message/rfc822"));
            let mailbox_id: Uuid = id.parse().unwrap();
            if !state.mailboxes.contains_key(&mailbox_id) {
                return problem(404, "not-found", None);
            }
            let Some(raw) = take_part(state, mailbox_id, hash, request) else {
                let key = (mailbox_id, (*hash).to_owned());
                let held = state.partials.get(&key).map_or(0, |(_, held)| held.len());
                return upload_offset(202, held);
            };
            if sha256(&raw) != **hash {
                return problem(422, "hash-mismatch", None);
            }
            let mailbox = state.mailboxes.get_mut(&mailbox_id).unwrap();
            mailbox.uploads.insert((*hash).to_owned());
            state.raws.insert((*hash).to_owned(), raw);
            Response {
                status: 204,
                ..Response::default()
            }
        }
        (Method::Get, ["v1", "mailboxes", id, "raw", hash, rest @ ..]) => {
            let held = id
                .parse::<Uuid>()
                .ok()
                .and_then(|id| state.mailboxes.get(&id))
                .is_some_and(|m| m.messages.iter().any(|m| m.raw == *hash));
            let Some(raw) = state.raws.get(*hash).filter(|_| held) else {
                return problem(404, "not-found", None);
            };
            match rest {
                [] => raw_answer(raw, hash, request),
                ["body"] if !state.without_bodies => {
                    let given = state.shown.get(*hash).cloned();
                    let given = given.unwrap_or_else(|| shown(raw));
                    raw_answer(&given, &format!("{hash}/body"), request)
                }
                ["parts", part] => match posthouse_mime::decode_part(raw, part) {
                    Some(part) => {
                        let tag = format!("{hash}/{}{}", sha256(&part.body), state.part_tag);
                        raw_answer(&part.body, &tag, request)
                    }
                    None => problem(404, "not-found", None),
                },
                _ => problem(404, "not-found", None),
            }
        }
        _ => problem(404, "not-found", None),
    }
}

fn upload_offset(status: u16, held: usize) -> Response {
    Response {
        status,
        headers: vec![("upload-offset".into(), held.to_string())],
        body: Vec::new(),
    }
}

/// How much of an unfinished upload the server keeps at a time.
pub const CHUNK: usize = 64 * 1024;

/// Takes a part of an upload, by the spec's rules, and returns all of it once that is here.
fn take_part(state: &mut State, mailbox: Uuid, hash: &str, request: &Request) -> Option<Vec<u8>> {
    let part = request.body.as_deref().unwrap();
    let range = request.header("content-range").unwrap();
    let (range, total) = range
        .strip_prefix("bytes ")
        .unwrap()
        .split_once('/')
        .unwrap();
    let (first, last) = range.split_once('-').unwrap();
    let (first, last): (usize, usize) = (first.parse().unwrap(), last.parse().unwrap());
    let total: u64 = total.parse().unwrap();
    assert_eq!(part.len(), last + 1 - first, "it is as long as it says");
    assert!(last < total as usize);
    assert!(total <= posthouse_protocol::MAX_RAW_BYTES as u64);
    let forgets = state.forgets_parts;
    let key = (mailbox, hash.to_owned());
    let (of, mut held) = state.partials.remove(&key).unwrap_or((total, Vec::new()));
    if of != total {
        held.clear();
    }
    if first == held.len() {
        held.extend_from_slice(part);
        if held.len() as u64 == total {
            return Some(held);
        }
        held.truncate(held.len() / CHUNK * CHUNK);
    }
    if !held.is_empty() && !forgets {
        state.partials.insert(key, (total, held));
    }
    None
}

/// Whether the connection is lost part-way through this upload. The server keeps what came.
fn lose_connection(state: &mut State, request: &Request) -> bool {
    let len = request.body.as_ref().unwrap().len();
    let Some(left) = state.upload_left else {
        return false;
    };
    if left >= len {
        state.upload_left = Some(left - len);
        return false;
    }
    state.upload_left = None;
    let ["v1", "mailboxes", id, "raw", hash] = request.path[1..].split('/').collect::<Vec<_>>()[..]
    else {
        return true;
    };
    let range = request.header("content-range").unwrap();
    let first = range["bytes ".len()..].split_once('-').unwrap().0;
    let total = range.split_once('/').unwrap().1;
    if left > 0 {
        let mut came = request.clone();
        came.body.as_mut().unwrap().truncate(left);
        let last = first.parse::<usize>().unwrap() + left - 1;
        let header = came
            .headers
            .iter_mut()
            .find(|(name, _)| name == "content-range");
        header.unwrap().1 = format!("bytes {first}-{last}/{total}");
        take_part(state, id.parse().unwrap(), hash, &came);
    }
    true
}

/// Applies an Action once, as the server does.
fn act(
    mailbox: &mut FakeMailbox,
    raws: &BTreeMap<String, Vec<u8>>,
    history: Uuid,
    action: &Action,
    reject: Option<&str>,
    now: SystemTime,
) -> ActionResult {
    let id = action.id;
    if let Some((_, original)) = mailbox.acted.iter().find(|(seen, _)| seen.id == id) {
        let original = Box::new(original.clone());
        return ActionResult {
            id,
            outcome: ActionOutcome::Duplicate { original },
        };
    }
    if let Some(name) = reject {
        if let (Change::SaveDraft { raw, .. } | Change::Send { raw, .. }, "raw-not-uploaded") =
            (&action.change, name)
        {
            mailbox.uploads.remove(raw);
        }
        let result = ActionResult {
            id,
            outcome: ActionOutcome::Rejected {
                problem: serde_json::from_slice(&problem(422, name, None).body).unwrap(),
            },
        };
        mailbox.acted.push((action.clone(), result.clone()));
        return result;
    }
    let changed = match &action.change {
        Change::SaveDraft {
            message_id,
            base_raw,
            raw,
            was_sent,
            may_repeat,
        } => {
            let said = (*was_sent, *may_repeat);
            save_draft(
                mailbox,
                raws,
                *message_id,
                base_raw.as_ref(),
                raw,
                said,
                now,
            )
        }
        Change::Send {
            message_id,
            raw,
            answers,
            first_tried_in,
            may_repeat,
        } => {
            let may_have_gone = *first_tried_in != history;
            // One from before this knows of no yes.
            let may_repeat = may_repeat.filter(|_| !mailbox.knows_no_marks);
            let may_repeat = may_repeat.unwrap_or(true);
            let sent = send_draft(
                mailbox,
                raws,
                *message_id,
                raw,
                (may_have_gone, may_repeat),
                now,
            );
            if sent.is_ok()
                && let Some(answers) = answers
            {
                let version = mailbox.summary.version;
                let mut messages = mailbox.messages.iter_mut();
                if let Some(answered) = messages.find(|m| m.id == *answers)
                    && !answered.flags.contains(&Flag::Answered)
                {
                    answered.flags.push(Flag::Answered);
                    answered.version = version;
                }
            }
            sent
        }
        other => change(mailbox, other).map(|()| None),
    };
    let outcome = match changed {
        Ok(saved) => ActionOutcome::Applied {
            version: mailbox.summary.version,
            saved,
        },
        Err((status, name, label_id)) => {
            let body = problem(status, name, None).body;
            let mut problem: Problem = serde_json::from_slice(&body).unwrap();
            problem.label_id = label_id;
            if name == "repeat-not-agreed" {
                problem.version = Some(mailbox.summary.version);
            }
            ActionOutcome::Rejected { problem }
        }
    };
    let result = ActionResult { id, outcome };
    mailbox.acted.push((action.clone(), result.clone()));
    result
}

/// Saves a draft by the spec's rules.
fn save_draft(
    mailbox: &mut FakeMailbox,
    raws: &BTreeMap<String, Vec<u8>>,
    id: Uuid,
    base: Option<&String>,
    raw: &String,
    (says_sent, may_repeat): (bool, bool),
    now: SystemTime,
) -> Result<Option<SavedAs>, (u16, &'static str, Option<Uuid>)> {
    if !mailbox.uploads.contains(raw) {
        return Err((422, "raw-not-uploaded", None));
    }
    let bytes = &raws[raw];
    let parsed = posthouse_mime::parse(bytes);
    let mut labels = mailbox.labels.iter();
    let drafts = labels.find(|l| l.role == Some(LabelRole::Drafts)).unwrap();
    let drafts = drafts.id;
    let held = mailbox.messages.iter().position(|m| m.id == id);
    let there = held.map(|at| &mailbox.messages[at]);
    let was_marked = match there {
        Some(there) => there.was_sent == Some(true),
        None if mailbox.deleted.iter().any(|d| d.id == id) => mailbox.deleted_marked.contains(&id),
        None => says_sent,
    };
    if there.is_some_and(|there| there.raw == *raw) {
        if may_repeat {
            mark(mailbox, id, false);
        }
        return Ok(None);
    }
    let because = match there {
        _ if mailbox.sent.contains_key(&id) => Some(SavedBecause::Sent),
        Some(there) if !there.labels.contains(&drafts) => Some(SavedBecause::Deleted),
        Some(there) => (Some(&there.raw) != base).then_some(SavedBecause::Changed),
        None => (base.is_some() || mailbox.deleted.iter().any(|d| d.id == id))
            .then_some(SavedBecause::Deleted),
    };
    // A raw message is in one Message of a Mailbox.
    if let Some(holder) = mailbox.messages.iter().find(|m| m.raw == *raw) {
        let saved_as = holder.id;
        if because == Some(SavedBecause::Sent) || may_repeat {
            mark(mailbox, saved_as, because == Some(SavedBecause::Sent));
        }
        return Ok(Some(SavedAs {
            saved_as,
            saved_because: because.unwrap_or(SavedBecause::Changed),
        }));
    }
    if because == Some(SavedBecause::Deleted) {
        mailbox.done.saved_too_late.push(raw.clone());
    }
    let new_id = because.map_or(id, |_| Uuid::now_v7());
    let saved = because.map(|saved_because| SavedAs {
        saved_as: new_id,
        saved_because,
    });
    let version = mailbox.bump();
    let old = held
        .filter(|_| saved.is_none())
        .map(|at| mailbox.messages.remove(at));
    let joined = joined_thread(mailbox, &parsed);
    mailbox.messages.push(Message {
        id: new_id,
        thread_id: old
            .as_ref()
            .map_or(joined.unwrap_or(new_id), |old| old.thread_id),
        version,
        raw: raw.clone(),
        size: bytes.len() as i64,
        received_at: humantime::format_rfc3339_seconds(now).to_string(),
        date: parsed.date,
        from: parsed.from,
        to: parsed.to,
        cc: parsed.cc,
        reply_to: parsed.reply_to,
        subject: parsed.subject,
        message_id: parsed.message_id,
        snippet: parsed.snippet,
        attachments: parsed.attachments,
        labels: old.as_ref().map_or(vec![drafts], |old| old.labels.clone()),
        flags: old.map_or(vec![Flag::Read], |old| old.flags),
        was_sent: Some(because == Some(SavedBecause::Sent) || (was_marked && !may_repeat)),
    });
    Ok(saved)
}

/// Says of a draft whether its message went already, if that is news.
fn mark(mailbox: &mut FakeMailbox, id: Uuid, was_sent: bool) {
    let mut labels = mailbox.labels.iter();
    let drafts = labels.find(|l| l.role == Some(LabelRole::Drafts)).unwrap();
    let drafts = drafts.id;
    let is_news =
        |m: &Message| m.id == id && m.labels.contains(&drafts) && m.was_sent != Some(was_sent);
    if mailbox.sent.contains_key(&id) || !mailbox.messages.iter().any(is_news) {
        return;
    }
    let version = mailbox.bump();
    let mut messages = mailbox.messages.iter_mut();
    let message = messages.find(|m| m.id == id).unwrap();
    (message.was_sent, message.version) = (Some(was_sent), version);
}

/// The Thread that a new Message joins: that of one it names, with the same subject, that isn't in
/// Junk.
fn joined_thread(mailbox: &FakeMailbox, parsed: &posthouse_mime::ParsedMessage) -> Option<Uuid> {
    let mut labels = mailbox.labels.iter();
    let junk = labels.find(|l| l.role == Some(LabelRole::Junk));
    let mut messages = mailbox.messages.iter();
    let answered = messages.find(|m| {
        let is_named = |id| parsed.in_reply_to.contains(id) || parsed.references.contains(id);
        m.message_id.as_ref().is_some_and(is_named)
            && posthouse_mime::subject_key(&m.subject) == parsed.subject_key
            && junk.is_none_or(|junk| !m.labels.contains(&junk.id))
    });
    answered.map(|m| m.thread_id)
}

/// Sends a draft by the spec's rules.
fn send_draft(
    mailbox: &mut FakeMailbox,
    raws: &BTreeMap<String, Vec<u8>>,
    id: Uuid,
    raw: &String,
    (may_have_gone, may_repeat): (bool, bool),
    now: SystemTime,
) -> Result<Option<SavedAs>, (u16, &'static str, Option<Uuid>)> {
    let refused = |name| Err((422, name, None));
    let is_sent = mailbox.sent.contains_key(&id);
    if is_sent || (may_have_gone && mailbox.sent.values().any(|sent| sent == raw)) {
        return refused("already-sent");
    }
    let with_role = |role| {
        let mut labels = mailbox.labels.iter();
        labels.find(|l| l.role == Some(role)).unwrap().id
    };
    let (drafts, sent) = (with_role(LabelRole::Drafts), with_role(LabelRole::Sent));
    let trash = with_role(LabelRole::Trash);
    let is_draft = |m: &&Message| m.raw == *raw && m.labels.contains(&drafts);
    let there = mailbox.messages.iter().find(|m| m.id == id);
    let draft = there.filter(is_draft);
    let draft = draft.or(mailbox
        .messages
        .iter()
        .find(is_draft)
        .filter(|_| may_have_gone));
    if !may_have_gone {
        match draft {
            None => return refused("draft-changed"),
            Some(draft) if draft.labels.contains(&trash) => return refused("draft-in-trash"),
            Some(draft) if draft.was_sent == Some(true) && !may_repeat => {
                return refused("repeat-not-agreed");
            }
            Some(_) => {}
        }
    }
    if !mailbox.uploads.contains(raw) {
        return refused("raw-not-uploaded");
    }
    let parsed = posthouse_mime::parse(&raws[raw]);
    let people = || parsed.to.iter().chain(&parsed.cc).chain(&parsed.bcc);
    let own = mailbox.summary.primary_address.as_deref();
    let is_own =
        |from: &Person| Some(from.address.as_str()) == own || from.address == "joel@example.com";
    let is_from_us = matches!(parsed.from.as_slice(), [from] if is_own(from));
    if !is_from_us || !posthouse_mime::is_from_one_person(&raws[raw]) {
        return refused("from-not-allowed");
    } else if !parsed.without_address.is_empty() || people().any(|p| !p.address.contains('.')) {
        return refused("bad-recipients");
    } else if people().next().is_none() {
        return refused("no-recipients");
    }
    let is_gone = there.is_some() || mailbox.deleted.iter().any(|d| d.id == id);
    let because = there.map_or(SavedBecause::Deleted, |there| {
        let is_draft = there.labels.contains(&drafts);
        if is_draft {
            SavedBecause::Changed
        } else {
            SavedBecause::Deleted
        }
    });
    let sent_id = match draft {
        Some(draft) => draft.id,
        None if is_gone => Uuid::now_v7(),
        None => id,
    };
    let is_there = draft.is_some();
    let version = mailbox.bump();
    if !is_there {
        let joined = joined_thread(mailbox, &parsed);
        mailbox.messages.push(Message {
            id: sent_id,
            thread_id: joined.unwrap_or(sent_id),
            version,
            raw: raw.clone(),
            size: raws[raw].len() as i64,
            received_at: humantime::format_rfc3339_seconds(now).to_string(),
            date: parsed.date.clone(),
            from: parsed.from.clone(),
            to: parsed.to.clone(),
            cc: parsed.cc.clone(),
            reply_to: Vec::new(),
            subject: parsed.subject.clone(),
            message_id: parsed.message_id.clone(),
            snippet: parsed.snippet.clone(),
            attachments: Vec::new(),
            labels: vec![],
            flags: vec![],
            was_sent: Some(false),
        });
    }
    let mut messages = mailbox.messages.iter_mut();
    let message = messages.find(|m| m.id == sent_id).unwrap();
    message.version = version;
    message.was_sent = Some(false);
    message.labels.retain(|label| *label != drafts);
    message.labels.push(sent);
    if !message.flags.contains(&Flag::Read) {
        message.flags.push(Flag::Read);
    }
    mailbox.sent.insert(sent_id, raw.clone());
    let list = match may_have_gone {
        true => &mut mailbox.done.uncertain,
        false => &mut mailbox.done.delivered,
    };
    list.push(raw.clone());
    Ok((sent_id != id).then_some(SavedAs {
        saved_as: sent_id,
        saved_because: because,
    }))
}

/// Makes the change, or says with which status and problem it is refused, and the Label that has
/// the name asked for.
fn change(
    mailbox: &mut FakeMailbox,
    change: &Change,
) -> Result<(), (u16, &'static str, Option<Uuid>)> {
    let with_role = |role| {
        let mut labels = mailbox.labels.iter();
        labels
            .find(|label| label.role == Some(role))
            .map(|label| label.id)
    };
    let refused = |refusal| match refusal {
        LabelNameRefusal::Empty | LabelNameRefusal::TooLong => (422, "label-name-invalid", None),
        LabelNameRefusal::Taken(label) => {
            let label_id = label.role.is_none().then_some(label.id);
            (422, "label-name-taken", label_id)
        }
        LabelNameRefusal::System => (422, "system-label", None),
    };
    let held = |id: &Uuid| mailbox.labels.iter().find(|label| label.id == *id);
    let mut renames = Vec::new();
    match change {
        Change::CreateLabel { label_id, name } if held(label_id).is_none() => {
            let name = free_label_name(mailbox.labels.iter(), name).map_err(refused)?;
            let label_id = *label_id;
            renames.push(NewName { label_id, name });
        }
        Change::RenameLabel {
            label_id,
            name,
            nested,
        } => {
            renames = rename_labels(&mailbox.labels, *label_id, name, nested).map_err(refused)?;
        }
        Change::DeleteLabel { label_id } if held(label_id).is_some_and(|l| l.role.is_some()) => {
            return Err((422, "system-label", None));
        }
        _ => {}
    }
    let message_ids = change.message_ids();
    if message_ids.len() > 1000 {
        return Err((413, "too-large", None));
    }
    let known: Vec<Uuid> = mailbox.labels.iter().map(|label| label.id).collect();
    let (inbox, junk) = (with_role(LabelRole::Inbox), with_role(LabelRole::Junk));
    let (drafts_label, sent) = (with_role(LabelRole::Drafts), with_role(LabelRole::Sent));
    let trash = with_role(LabelRole::Trash);
    let version = mailbox.bump();
    match change {
        Change::ChangeFlags { add, remove, .. } => {
            for message in &mut mailbox.messages {
                if message_ids.contains(&message.id) {
                    message.flags.retain(|flag| !add.contains(flag));
                    message.flags.extend(add);
                    message.flags.retain(|flag| !remove.contains(flag));
                    message.version = version;
                }
            }
        }
        Change::ChangeLabels {
            add,
            remove,
            drafts,
            ..
        } => {
            let add: Vec<_> = add.iter().copied().filter(|l| known.contains(l)).collect();
            let in_junk = |m: &Message| junk.is_some_and(|junk| m.labels.contains(&junk));
            for message in &mut mailbox.messages {
                if !message_ids.contains(&message.id) {
                    continue;
                }
                let is_for = |meant: &String| {
                    !mailbox.sent.contains_key(&message.id)
                        && is_meant_for(meant, &message.raw, &message.labels, drafts_label, sent)
                };
                if !drafts.get(&message.id).is_none_or(is_for) {
                    continue;
                }
                let was = in_junk(message);
                let in_trash = |m: &Message| trash.is_some_and(|trash| m.labels.contains(&trash));
                let was_in_trash = in_trash(message);
                change_labels_of(&mut message.labels, &add, remove, inbox);
                if in_trash(message) && !was_in_trash {
                    mailbox.done.binned.insert(message.raw.clone());
                }
                message.version = version;
                // Which Thread it joins is for the server's own tests.
                match (was, in_junk(message)) {
                    (false, true) => {
                        mailbox.left.insert(message.id, message.thread_id);
                        message.thread_id = Uuid::now_v7();
                    }
                    (true, false) => {
                        let left = mailbox.left.remove(&message.id);
                        message.thread_id = left.unwrap_or_else(Uuid::now_v7);
                    }
                    _ => {}
                }
            }
        }
        Change::DeleteForever { drafts, .. } => {
            let roles = MailboxRoles {
                drafts: drafts_label,
                sent,
                trash,
            };
            let sent = &mailbox.sent;
            let is_deleted = |message: &mut Message| {
                let meant = drafts.get(&message.id).map(String::as_str);
                message_ids.contains(&message.id)
                    && !(meant.is_some() && sent.contains_key(&message.id))
                    && is_to_be_deleted(meant, &message.raw, &message.labels, roles)
            };
            for message in mailbox.messages.extract_if(.., is_deleted) {
                if message.was_sent == Some(true) {
                    mailbox.deleted_marked.insert(message.id);
                }
                mailbox.done.destroyed.insert(message.raw);
                mailbox.done.deleted.insert(message.id);
                mailbox.deleted.push(Deleted {
                    kind: DeletedKind::Message,
                    id: message.id,
                    version,
                });
            }
        }
        Change::CreateLabel { .. } | Change::RenameLabel { .. } => {
            for NewName { label_id, name } in renames {
                mailbox.labels.retain(|label| label.id != label_id);
                mailbox.labels.push(Label {
                    id: label_id,
                    version,
                    name,
                    role: None,
                });
            }
        }
        Change::SaveDraft { .. } => unreachable!("save_draft makes it"),
        Change::Send { .. } => unreachable!("send_draft makes it"),
        Change::DeleteLabel { label_id } => {
            if known.contains(label_id) {
                mailbox.remove_label(*label_id);
            }
        }
    }
    Ok(())
}

/// A raw message without what its attachments hold.
fn shown(raw: &[u8]) -> Vec<u8> {
    let spans = posthouse_mime::parse(raw).attachment_spans;
    let kept = posthouse_mime::without_attachments(&spans, raw.len() as u64).unwrap();
    kept.into_iter()
        .flat_map(|range| &raw[range.start as usize..range.end as usize])
        .copied()
        .collect()
}

/// A raw message, whole or from the byte a `Range` asks for, as the
/// server's handler answers.
fn raw_answer(raw: &[u8], tag: &str, request: &Request) -> Response {
    let tag = format!("\"{tag}\"");
    let from = request
        .header("range")
        .filter(|_| request.header("if-range").is_none_or(|t| t == tag))
        .and_then(|r| r.strip_prefix("bytes="))
        .and_then(|r| r.strip_suffix('-'))
        .and_then(|from| from.parse::<usize>().ok());
    let mut headers = vec![
        ("content-type".to_owned(), "message/rfc822".to_owned()),
        ("etag".to_owned(), tag),
    ];
    match from {
        Some(from) if from >= raw.len() => problem(416, "range-not-satisfiable", None),
        Some(from) => {
            headers.push(("content-length".into(), (raw.len() - from).to_string()));
            headers.push((
                "content-range".into(),
                format!("bytes {from}-{}/{}", raw.len() - 1, raw.len()),
            ));
            Response {
                status: 206,
                headers,
                body: raw[from..].to_vec(),
            }
        }
        None => {
            headers.push(("content-length".into(), raw.len().to_string()));
            Response {
                status: 200,
                headers,
                body: raw.to_vec(),
            }
        }
    }
}

enum Item {
    Label(Label),
    Message(Box<Message>),
    Deleted(Deleted),
}

fn changes(
    mailbox: &FakeMailbox,
    since: Option<String>,
    cursor: Option<String>,
    page_size: usize,
) -> Response {
    let Some(since) = since.and_then(|s| s.parse::<i64>().ok()) else {
        return problem(400, "bad-request", None);
    };
    if since < mailbox.oldest || since > mailbox.summary.version {
        return problem(410, "changes-expired", None);
    }
    // The cursor is `V:last`, where `last` is what the page before ended with; the first page fixes
    // V. Labels come first.
    let (upto, last) = match &cursor {
        Some(c) => {
            let (v, last) = c.split_once(':').unwrap();
            (v.parse::<i64>().unwrap(), last)
        }
        None => (mailbox.summary.version, ""),
    };
    let mut labels: Vec<&Label> = mailbox
        .labels
        .iter()
        .filter(|l| l.version > since)
        .collect();
    labels.sort_by_key(|l| (l.version, l.id));
    let mut rest: Vec<(i64, Uuid, Item)> = mailbox
        .given()
        .into_iter()
        .filter(|m| m.version > since && m.version <= upto)
        .map(|m| (m.version, m.id, Item::Message(Box::new(m))))
        .chain(
            mailbox
                .deleted
                .iter()
                .filter(|d| d.version > since && d.version <= upto)
                .map(|d| (d.version, d.id, Item::Deleted(d.clone()))),
        )
        .collect();
    rest.sort_by_key(|(v, id, _)| (*v, *id));
    let mut items: Vec<(String, Item)> = labels
        .into_iter()
        .map(|l| {
            (
                format!("0 {:012} {}", l.version, l.id),
                Item::Label(l.clone()),
            )
        })
        .chain(
            rest.into_iter()
                .map(|(v, id, item)| (format!("1 {v:012} {id}"), item)),
        )
        .filter(|(place, _)| place.as_str() > last)
        .collect();
    let more = items.len() > page_size;
    items.truncate(page_size);
    let last = items.last().map(|(place, _)| place.clone());
    let mut page = Changes {
        labels: vec![],
        messages: vec![],
        deleted: vec![],
        next_cursor: None,
        version: None,
    };
    for (_, item) in items {
        match item {
            Item::Label(l) => page.labels.push(l),
            Item::Message(m) => page.messages.push(*m),
            Item::Deleted(d) => page.deleted.push(d),
        }
    }
    match last.filter(|_| more) {
        Some(last) => page.next_cursor = Some(format!("{upto}:{last}")),
        None => page.version = Some(upto),
    }
    json(&page)
}
