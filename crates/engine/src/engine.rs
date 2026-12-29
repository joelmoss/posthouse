//! The engine an app opens once signed in: its data directory, the sync
//! loop, and the callbacks it reports through (docs/engine.md, "Sync").

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime};

use futures::future::{FutureExt, join_all};
use posthouse_protocol::{Flag, TokenPair};
use tokio::runtime::{Handle, Runtime};
use tokio::sync::{Notify, watch};
use tracing::Dispatch;
use tracing::instrument::WithSubscriber;
use uuid::Uuid;

pub use crate::answer::MOST_FILES;
use crate::answer::{self, Holds, Planned};
pub use crate::attachments::{
    ATTACHMENTS_DIR, ATTACHMENTS_KEPT, AttachmentDownload, AttachmentId, BeginningDownload,
};
use crate::attachments::{Attachments, Beginning};
use crate::bodies::{Bodies, Body, Extent, Part};
use crate::log::{self, LogLevel, Logger};
use crate::lost_changes::{self, LostChanges};
use crate::store::{
    self, Answering, AttachedFile, Begun, DraftContent, FileRefusal, FileSource, FlagDone, GivenUp,
    LabelChange, LabelRefusal, LabelsDone, LastMe, OpenDraft, Position, ReplyTo, SendRefusal,
    Staged, Store, Unwanted, View, Writes,
};
use crate::sync::client::{Api, Failure, Session};
use crate::sync::live::{self, Live, Wake};
use crate::sync::mailbox::{self, Context};
use crate::sync::transport::{ReqwestTransport, Transport};
pub use crate::sync::uploads::Upload;
use crate::sync::uploads::{Ended, Progress, Uploads};
use crate::sync::{AppVersion, backoff};

/// The folder, inside the data directory, that bodies are kept in.
pub const BODIES_DIR: &str = "bodies";

/// The store's file, inside the data directory.
pub const STORE_FILE: &str = "store.sqlite";

/// Where the engine keeps its data and which server it syncs with.
#[derive(Clone, Debug)]
pub struct EngineConfig {
    /// The engine's own directory. It is deleted on sign-out.
    pub data_dir: PathBuf,
    /// Such as `https://posthouse.email`.
    pub server_url: String,
    pub app: AppVersion,
    /// The User who has just signed in, and the server's History, as
    /// `Auth::kept_store` named them. A store that isn't known to be theirs
    /// fails with `StoreNotConfirmed`. Any other is told both before `open`
    /// returns, so once the app keeps the tokens, a refresh names the History
    /// they are from, even in a store that has never synced. `None` at launch,
    /// when the tokens were kept with the store.
    pub signed_in: Option<LastMe>,
}

/// Keeps the token pair, in the Keychain. Every new pair reaches `save`
/// before the engine uses it, so the app must keep it before returning, or
/// say it couldn't. The server has already taken the old refresh token, so
/// after a failed save the engine still uses the new pair, and tries the
/// save again until it works.
pub trait TokenStore: Send + Sync {
    fn save(&self, tokens: TokenPair) -> Result<(), TokenSaveError>;
}

/// Why the app couldn't keep a token pair, such as a locked Keychain. The
/// reason is logged, so it must not hold the tokens.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct TokenSaveError(pub String);

/// Hears what the engine does in the background.
pub trait Observer: Send + Sync {
    /// These Views have new rows, or rows that changed or went.
    fn views_changed(&self, views: Vec<View>);
    fn status(&self, status: SyncStatus);
    /// A large upload has begun, got further or ended. `Engine::uploads` says how far each is.
    fn uploads_changed(&self) {}
    /// The download of an attachment has begun, got further or ended.
    /// `Engine::attachment_downloads` says how far each is, and `Engine::beginnings` what a reply or
    /// a forward waits for.
    fn downloads_changed(&self) {}
    /// The outbox gave up an Action, so its effect has gone. `Store::dropped_actions` says which,
    /// and why, until the app says that the person has been told.
    fn actions_dropped(&self);
    /// The sign-in has ended, and the engine has deleted its data, unless the
    /// reason is `SignInAgain`. The app deletes the tokens and shows the
    /// sign-in screen.
    fn signed_out(&self, reason: SignedOutReason);
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SyncStatus {
    /// Up to date, as far as the engine knows.
    Idle,
    Syncing,
    /// No answer, or the server is busy; the engine tries again then.
    Offline {
        retry_at: SystemTime,
    },
    /// All else is synced, but a draft couldn't be saved; the engine tries again then.
    DraftsWaiting {
        retry_at: SystemTime,
    },
    /// The server no longer supports this app version.
    UpgradeRequired,
    /// Something went wrong that waiting may not fix. The reason is a
    /// problem type or a short description, for logs and support.
    Failing {
        reason: String,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SignedOutReason {
    /// `sign_out()` was called.
    SignedOut,
    /// The server revoked the Device, or its refresh token expired. `lost` is how many unsent
    /// Actions went with the store, or `None` if some may have: they couldn't be counted. It is in
    /// `lost_changes` too, unless it is 0.
    DeviceRevoked { lost: Option<u32> },
    /// The server was restored from a backup and no longer knows the tokens,
    /// or they are for someone other than the store's User. The store is
    /// kept, since it may hold what the server doesn't.
    SignInAgain,
}

/// Why a sign-in ends, before anything has been counted or deleted for it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Ending {
    /// `SignedOutReason::SignedOut`.
    SignedOut,
    /// `SignedOutReason::DeviceRevoked`.
    Revoked,
    /// `SignedOutReason::SignInAgain`.
    SignInAgain,
}

/// What a call can fail with.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum EngineError {
    #[error("the server can't be reached, or is busy")]
    Offline,
    /// Signed out, or a sign-in that was refused.
    #[error("signed out")]
    SignedOut,
    #[error("this app version is no longer supported")]
    UpgradeRequired,
    #[error("not found")]
    NotFound,
    /// A sign-in refused for now, after too many tries: the server says
    /// when to try again.
    #[error("too many tries; try again later")]
    TryLater { retry_at: SystemTime },
    /// The store is a newer engine's, so the app must be updated to open it.
    /// Nothing in the data directory has changed.
    #[error("a newer version of the app made the store")]
    StoreTooNew,
    /// There is a store, but it isn't known to be the User's who signed in:
    /// it can't be read, or is another's. Nothing was deleted.
    #[error("the store isn't known to be this User's")]
    StoreNotConfirmed,
    /// A Label can't have that name, or can't change. Nothing was queued.
    #[error("the Label was refused")]
    LabelRefused(LabelRefusal),
    /// The draft would be larger than the server takes. It is kept here.
    #[error("the draft is too large to save")]
    DraftTooLarge,
    /// The draft holds more than plain text, files and what it quotes, such as other HTML, which
    /// this version would lose.
    #[error("this version can't edit the draft")]
    DraftNotPlain,
    /// The draft waits to be sent, so it can't be written on.
    #[error("the draft is being sent")]
    DraftSending,
    /// The draft can't be sent as it is. Nothing was queued.
    #[error("the draft can't be sent as it is")]
    SendRefused(SendRefusal),
    /// The file wasn't attached, and the draft is as it was.
    #[error("the file can't be attached")]
    FileRefused(FileRefusal),
    /// This Device has no room for a download.
    #[error("there is no room on this Device")]
    DiskFull,
    /// `cancel_attachment` or `cancel_beginning` was called.
    #[error("cancelled")]
    Cancelled,
    #[error("a bug: {reason}")]
    Bug { reason: String },
}

impl EngineError {
    /// A bug, described by `error`.
    pub(crate) fn bug(error: impl std::fmt::Display) -> EngineError {
        EngineError::Bug {
            reason: error.to_string(),
        }
    }
}

impl From<store::Error> for EngineError {
    fn from(error: store::Error) -> EngineError {
        match error {
            store::Error::TooNew { .. } => EngineError::StoreTooNew,
            store::Error::UnknownMailbox(_) | store::Error::DraftGone => EngineError::NotFound,
            store::Error::DraftTooLarge => EngineError::DraftTooLarge,
            store::Error::DraftSending => EngineError::DraftSending,
            store::Error::SendRefused(refusal) => EngineError::SendRefused(refusal),
            store::Error::LabelRefused(refusal) => EngineError::LabelRefused(refusal),
            store::Error::FileRefused(refusal) => EngineError::FileRefused(refusal),
            error => EngineError::bug(error),
        }
    }
}

impl From<Failure> for EngineError {
    fn from(failure: Failure) -> EngineError {
        match failure {
            Failure::Offline(_) | Failure::Busy { .. } => EngineError::Offline,
            Failure::Unauthorized
            | Failure::SignInFailed
            | Failure::Revoked
            | Failure::SignInAgain => EngineError::SignedOut,
            Failure::NotFound => EngineError::NotFound,
            Failure::UpgradeRequired => EngineError::UpgradeRequired,
            Failure::ChangesExpired => EngineError::bug("changes expired"),
            Failure::Stopped => EngineError::bug("stopped"),
            Failure::TooOld => EngineError::bug("an Action waited too long"),
            Failure::DiskFull => EngineError::DiskFull,
            Failure::TooLarge(_) => EngineError::DraftTooLarge,
            Failure::HashMismatch => EngineError::bug("the raw message didn't match its hash"),
            Failure::Bug(reason) => EngineError::Bug { reason },
        }
    }
}

/// The longest `Retry-After` the engine follows. A longer one waits this
/// long instead.
pub(crate) const LONGEST_RETRY: Duration = Duration::from_secs(24 * 60 * 60);

/// The time `wait` after `now`, bounded so a huge wait from the server
/// can't overflow the clock.
pub(crate) fn time_after(now: SystemTime, wait: Duration) -> SystemTime {
    now.checked_add(wait).unwrap_or_else(|| now + LONGEST_RETRY)
}

/// The time in seconds since 1970, or 0 before then.
pub(crate) fn unix_seconds(time: SystemTime) -> i64 {
    let since = time.duration_since(SystemTime::UNIX_EPOCH);
    since.map_or(0, |since| {
        i64::try_from(since.as_secs()).unwrap_or(i64::MAX)
    })
}

/// Waits `wait`, a time on tokio's clock, which stops while the Mac
/// sleeps. When `woken` says the Mac woke, it checks the wall clock: past
/// `wait` from the start by that clock, it ends at once; otherwise it ends
/// then, never later than it would have.
pub(crate) async fn sleep_by_wall_clock(wait: Duration, clock: &Clock, woken: &Notify) {
    let until = time_after(clock(), wait);
    let mut deadline = tokio::time::Instant::now() + wait;
    loop {
        tokio::select! {
            () = tokio::time::sleep_until(deadline) => return,
            () = woken.notified() => match until.duration_since(clock()) {
                Ok(left) => deadline = deadline.min(tokio::time::Instant::now() + left),
                Err(_) => return,
            },
        }
    }
}

/// A number from 0 to 1 that shortens each backoff wait.
pub type Jitter = Arc<dyn Fn() -> f64 + Send + Sync>;

/// The wall clock, which the `retry_at` the engine reports is read against.
/// Unlike tokio's clock, it goes on while the Mac sleeps.
pub type Clock = Arc<dyn Fn() -> SystemTime + Send + Sync>;

/// What `Engine::open` sets up for itself, for tests to replace.
pub struct Seams {
    pub transport: Arc<dyn Transport>,
    /// The runtime the engine's tasks run on.
    pub runtime: Handle,
    pub jitter: Jitter,
    pub clock: Clock,
    /// The least an event must matter to reach the `Logger`.
    pub log_level: LogLevel,
    /// How many bytes of an upload go in one request: [`UPLOAD_PIECE`].
    pub upload_piece: usize,
    /// How much is kept of the attachments downloaded, in bytes: [`ATTACHMENTS_KEPT`].
    pub attachments_kept: u64,
}

/// How much of a raw message goes in one request. The server says after each how much it holds, so
/// this is how finely an upload's progress shows, and about the most that is sent again after a
/// connection is lost. It is some of the server's own pieces, of 64 KiB, which it keeps whole.
pub const UPLOAD_PIECE: usize = 1024 * 1024;

/// The engine's own tokio runtime, shared by every engine and `Auth`.
pub(crate) fn runtime() -> Result<&'static Runtime, EngineError> {
    static RUNTIME: OnceLock<Option<Runtime>> = OnceLock::new();
    RUNTIME
        .get_or_init(|| {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .thread_name("posthouse-engine")
                .enable_all()
                .build()
                .ok()
        })
        .as_ref()
        .ok_or_else(|| EngineError::bug("couldn't start the runtime"))
}

pub struct Engine {
    core: Arc<Core>,
}

impl Engine {
    /// Opens the store in `config.data_dir` and gets ready to sync, signed
    /// in with `tokens`. Nothing is sent until `start()`. A store from a
    /// newer engine fails with `StoreTooNew`, and is left as it was.
    pub fn open(
        config: EngineConfig,
        tokens: TokenPair,
        token_store: Arc<dyn TokenStore>,
        observer: Arc<dyn Observer>,
        logger: Arc<dyn Logger>,
    ) -> Result<Engine, EngineError> {
        let transport = ReqwestTransport::new(&config.server_url).map_err(EngineError::bug)?;
        let seams = Seams {
            transport: Arc::new(transport),
            runtime: runtime()?.handle().clone(),
            jitter: Arc::new(fastrand::f64),
            clock: Arc::new(SystemTime::now),
            log_level: LogLevel::Warn,
            upload_piece: UPLOAD_PIECE,
            attachments_kept: ATTACHMENTS_KEPT,
        };
        Engine::open_with(config, tokens, token_store, observer, logger, seams)
    }

    /// `open`, with the seams given.
    pub fn open_with(
        config: EngineConfig,
        tokens: TokenPair,
        token_store: Arc<dyn TokenStore>,
        observer: Arc<dyn Observer>,
        logger: Arc<dyn Logger>,
        seams: Seams,
    ) -> Result<Engine, EngineError> {
        std::fs::create_dir_all(&config.data_dir).map_err(EngineError::bug)?;
        // The store first: if it is a newer engine's, so is the directory.
        let path = config.data_dir.join(STORE_FILE);
        let (store, last) = open_store(&path, &config)?;
        let api = Api::new(seams.transport, &config.app);
        let dropped = Arc::new(AtomicBool::new(false));
        let history = last.map(|last| last.history);
        let session = Session::new(api, tokens, history, token_store);
        let dispatch = log::dispatch(logger, seams.log_level);
        let bodies = Arc::new(Bodies::new(
            config.data_dir.join(BODIES_DIR),
            Arc::clone(&session),
            seams.runtime.clone(),
            dispatch.clone(),
            Arc::clone(&seams.jitter),
            Arc::clone(&seams.clock),
        ));
        let observer: Arc<dyn Observer> = Arc::new(Guarded {
            inner: observer,
            dropped: Arc::clone(&dropped),
        });
        let attachments = Arc::new(Attachments::new(
            config.data_dir.join(ATTACHMENTS_DIR),
            Arc::clone(&bodies),
            Arc::clone(&observer),
            seams.attachments_kept,
        ));
        let core = Arc::new(Core {
            session,
            bodies,
            attachments,
            store: Mutex::new(Some(Arc::new(store))),
            queueing: AtomicUsize::new(0),
            data_dir: config.data_dir,
            observer,
            dropped,
            jitter: seams.jitter,
            clock: seams.clock,
            upload_piece: seams.upload_piece,
            handle: seams.runtime,
            dispatch,
            wake: Notify::new(),
            wakes: AtomicU64::new(0),
            queued: Notify::new(),
            answered: Arc::new(Notify::new()),
            is_waiting: AtomicBool::new(false),
            uploads: Arc::default(),
            live_retry: Notify::new(),
            woken: Notify::new(),
            live_woken: Notify::new(),
            wanted: Mutex::new(Wanted::default()),
            signed_out: AtomicBool::new(false),
            cleanup: Mutex::new(None),
            signing_out: AtomicBool::new(false),
            told_signing_out: Mutex::new(None),
            finishing: Mutex::new(()),
            run: Mutex::new(None),
            has_run: AtomicBool::new(false),
        });
        let weak = Arc::downgrade(&core);
        core.bodies.on_signed_out(Box::new(move |reason| {
            let core = weak.clone();
            async move {
                if let Some(core) = core.upgrade() {
                    core.signed_out_by_download(reason).await;
                }
            }
            .boxed()
        }));
        Ok(Engine { core })
    }

    /// Starts the sync loop and opens the live connection. The loop fetches
    /// `/v1/me` once the connection has opened, or failed to, and syncs each
    /// Mailbox the store is behind on. Then it waits to be woken. Does
    /// nothing if it is running, or once signing out has begun. During a
    /// `stop()`, the new loop starts once the old one exits.
    pub fn start(&self) {
        if self.core.signing_out.load(Ordering::SeqCst) {
            return;
        }
        self.core.start();
    }

    /// Stops the sync loop between pages, and closes the live connection,
    /// and returns once both have. The run stays registered until it exits,
    /// so a second `stop()` waits too. So does one while the data directory
    /// is being deleted, or an app that is quitting would cut that short. It waits for a refresh of
    /// the tokens too, whatever that is for, or nobody would keep the new pair.
    pub async fn stop(&self) {
        self.core.stop().await;
        self.core.session.refreshed().await;
        let core = Arc::clone(&self.core);
        let finishing = move || drop(lock(&core.finishing));
        let _ = self.core.handle.spawn_blocking(finishing).await;
    }

    /// Gives the drafts still to be saved or sent a moment to reach the server, before `stop()`. It
    /// waits for nothing if the server can't be reached.
    pub async fn finish_saves(&self) {
        let core = Arc::clone(&self.core);
        let finish = async move {
            let _ = tokio::time::timeout(FINISH_SAVES, core.saves_sent()).await;
            Ok(())
        };
        let _ = self.core.on_runtime(finish).await;
    }

    /// Syncs every Mailbox now, cutting short any wait, including one the
    /// live connection is in.
    pub fn sync_now(&self) {
        self.core.uploads.retry_now();
        self.core.attachments.retry_now();
        self.core.want(Wanted::all());
        // Only a wait under way: a later one keeps its full length.
        self.core.live_retry.notify_waiters();
    }

    /// The network came back or changed: syncs now, cutting short any wait,
    /// including one the live connection is in.
    pub fn network_changed(&self) {
        self.sync_now();
    }

    /// The Mac woke from sleep. The sync loop's wait for a retry doesn't
    /// count the time asleep, so this ends it when its `retry_at` has
    /// passed, or sets it to end at its `retry_at`. The live connection's
    /// wait to reconnect, and the hold on body downloads, keep to the wall
    /// clock the same way. An open live socket must answer a ping within
    /// 10 seconds, or the live connection reconnects.
    pub fn woke(&self) {
        // Each kept until its waiter next waits, so a wake just before a
        // wait starts isn't lost. One kept from an earlier wait only
        // rechecks.
        self.core.woken.notify_one();
        self.core.live_woken.notify_one();
        self.core.uploads.retry_now();
        self.core.attachments.retry_now();
        self.core.bodies.woke();
    }

    /// Fetches `/v1/me` again, then syncs every Mailbox. A new Mailbox gets
    /// a first sync; one gone from the list is removed.
    pub fn refresh_mailboxes(&self) {
        self.core.want(Wanted {
            me: true,
            ..Wanted::all()
        });
    }

    /// Stops the loop, signs the Device out on the server, then deletes the
    /// data directory and calls `signed_out`. With no answer, or a busy
    /// server, it fails with `Offline`, keeps everything and starts the loop
    /// again, so the person can try again. If the server ended the sign-in
    /// meanwhile, that takes effect instead, and it fails with `SignedOut`.
    /// Any other answer signs out here.
    /// If the data directory won't delete, it fails and keeps the cleanup
    /// for the next call.
    pub async fn sign_out(&self) -> Result<(), EngineError> {
        let core = &self.core;
        if core.signed_out.load(Ordering::SeqCst) {
            return Err(EngineError::SignedOut);
        }
        if lock(&core.cleanup).is_some() {
            // The server side is done; only the data directory is left. It
            // runs on the engine's runtime, so its error reaches the logger.
            let core = Arc::clone(core);
            return self
                .core
                .on_runtime(async move { core.finish_sign_out(Ending::SignedOut) })
                .await;
        }
        if core.signing_out.swap(true, Ordering::SeqCst) {
            return Err(EngineError::bug("sign_out is already on its way"));
        }
        // Clears `signing_out` and restarts the loop however this ends,
        // even if the caller drops the future part-way.
        let signing_out = SigningOut {
            core: Arc::clone(core),
            was_running: core.running(),
        };
        core.stop().await;
        // The request and what follows it run as one task, so a caller that
        // stops waiting can't leave the server signed out and the data kept.
        let task = async move {
            let core = Arc::clone(&signing_out.core);
            match core.session.sign_out().await {
                Err(Failure::Offline(_) | Failure::Busy { .. }) => {
                    // Acts on what the server said meanwhile, if it did.
                    drop(signing_out);
                    if core.signed_out.load(Ordering::SeqCst) {
                        return Err(EngineError::SignedOut);
                    }
                    Err(EngineError::Offline)
                }
                // Any answer: the Device is signed out, or never will be by
                // this app.
                answer => {
                    if let Err(failure) = answer {
                        tracing::warn!(?failure, "sign-out refused; signing out here");
                    }
                    core.finish_sign_out(Ending::SignedOut)
                }
            }
        };
        core.handle
            .spawn(task.with_subscriber(core.dispatch.clone()))
            .await
            .unwrap_or_else(|_| Err(EngineError::bug("the sign-out task failed")))
    }

    /// The store, for reading.
    pub fn store(&self) -> Result<Arc<Store>, EngineError> {
        self.core.store().ok_or(EngineError::SignedOut)
    }

    /// Sets or clears a Flag on each of these Messages that doesn't show it so already, and returns
    /// those, for an undo to put back. The Action is in the outbox before this returns, so it
    /// outlasts the app, and every read shows it. The server is told once it can be reached.
    ///
    /// The server can keep a draft as another Message at any time. So `as_of` says when these were
    /// what the person meant: `outbox_position()` as they chose them, or for an undo or a redo, the
    /// `at` of the change it is of. It is then for what they are by now. With none, it is for
    /// these.
    pub async fn set_flag(
        &self,
        mailbox_id: Uuid,
        message_ids: Vec<Uuid>,
        flag: Flag,
        set: bool,
        as_of: Option<Position>,
    ) -> Result<FlagDone, EngineError> {
        let done = self.queue(mailbox_id, move |w, now| {
            let done = w.set_flag(mailbox_id, &message_ids, flag, set, as_of, now)?;
            Ok(done.at.map(|_| done).into_iter().collect())
        });
        Ok(done.await?.pop().unwrap_or_default())
    }

    /// Makes each change to those of its Messages that it alters, and returns what that did to
    /// them, whose opposite is an undo. An undo of several changes that touch the same Messages
    /// must also reverse their order. All of it is in the outbox before this returns, and `as_of`
    /// is as for [`Engine::set_flag`] too.
    pub async fn change_labels(
        &self,
        mailbox_id: Uuid,
        changes: Vec<LabelChange>,
        as_of: Option<Position>,
    ) -> Result<LabelsDone, EngineError> {
        let done = self.queue(mailbox_id, move |w, now| {
            let done = w.change_labels(mailbox_id, &changes, as_of, now)?;
            Ok(done.at.map(|_| done).into_iter().collect())
        });
        Ok(done.await?.pop().unwrap_or_default())
    }

    /// Deletes Messages for good, once the person has agreed to that, and returns those it deleted.
    /// They show no more from then on, on this Device at once and on every other once it syncs, and
    /// nothing brings them back.
    ///
    /// Only what they saw goes: a Message that is still in Trash, and a draft that still says the
    /// same. The server decides that again as it applies it. `writing` is the drafts open in a
    /// window, which keep what they say there. What was typed into any other goes too, unless some
    /// of it has yet to be saved.
    pub async fn delete_forever(
        &self,
        mailbox_id: Uuid,
        unwanted: Vec<Unwanted>,
        writing: Vec<Uuid>,
    ) -> Result<Vec<Uuid>, EngineError> {
        self.queue(mailbox_id, move |w, now| {
            w.delete_forever(mailbox_id, &unwanted, &writing, now)
        })
        .await
    }

    /// Deletes a draft for good that was begun here, whose window is closing with nothing in it, as
    /// if it had never been begun. A save that hasn't been tried is withdrawn. What the server has
    /// goes only if it is still what was last saved here, and otherwise it stays.
    pub async fn delete_emptied_draft(
        &self,
        mailbox_id: Uuid,
        id: Uuid,
    ) -> Result<(), EngineError> {
        self.queue(mailbox_id, move |w, now| {
            let is_changed = w.delete_emptied_draft(mailbox_id, id, now)?;
            Ok(if is_changed { vec![id] } else { vec![] })
        })
        .await?;
        Ok(())
    }

    /// Makes a Label, and returns its ID, which can be put on mail at once. It is kept, shown and
    /// sent as [`Engine::set_flag`]'s Actions are. If the server finds that another Device has
    /// since taken the name, that Label takes this one's place, and `actions_dropped` says so.
    pub async fn create_label(&self, mailbox_id: Uuid, name: String) -> Result<Uuid, EngineError> {
        let made = self
            .queue(mailbox_id, move |w, now| {
                Ok(vec![w.create_label(mailbox_id, &name, now)?])
            })
            .await?;
        Ok(made[0])
    }

    /// Renames a Label, and each nested under it.
    pub async fn rename_label(
        &self,
        mailbox_id: Uuid,
        label_id: Uuid,
        name: String,
    ) -> Result<(), EngineError> {
        self.queue(mailbox_id, move |w, now| {
            let renamed = w.rename_label(mailbox_id, label_id, &name, now)?;
            Ok(if renamed { vec![label_id] } else { vec![] })
        })
        .await?;
        Ok(())
    }

    /// Deletes a Label, which takes it off every Message and deletes none. Those nested under it
    /// stay.
    pub async fn delete_label(&self, mailbox_id: Uuid, label_id: Uuid) -> Result<(), EngineError> {
        self.queue(mailbox_id, move |w, now| {
            w.delete_label(mailbox_id, label_id, now)?;
            Ok(vec![label_id])
        })
        .await?;
        Ok(())
    }

    /// Keeps what has been typed into a draft, on this Device alone, before it returns. The app
    /// chooses `id` for a new one, and calls it that from then on, whatever becomes of its Message.
    /// One with nothing in it isn't begun.
    pub async fn write_draft(
        &self,
        mailbox_id: Uuid,
        id: Uuid,
        content: DraftContent,
    ) -> Result<(), EngineError> {
        self.write(move |w, now| w.write_draft(mailbox_id, id, &content, now))
            .await?;
        Ok(())
    }

    /// Forgets what was typed into a draft, once the person has agreed to lose it. What the server
    /// has of it stays.
    pub async fn discard_draft(&self, mailbox_id: Uuid, id: Uuid) -> Result<(), EngineError> {
        self.write(move |w, _| w.discard_draft(mailbox_id, id))
            .await
    }

    /// Attaches a file to a draft, after those it has, and begins the draft if there is none. What
    /// the file holds is copied and on this Device's disk before this returns, so it outlasts the
    /// app and the file it came from. It is saved to the server with the rest of the draft.
    ///
    /// Fails with `FileRefused`, and changes nothing, if the message would be larger than the
    /// server takes, or the file can't be read or kept.
    pub async fn attach_file(
        &self,
        mailbox_id: Uuid,
        id: Uuid,
        name: String,
        content_type: String,
        source: FileSource,
    ) -> Result<AttachedFile, EngineError> {
        let store = self.store()?;
        let staging = move || {
            let staged = store.stage_file(mailbox_id, id, &name, &content_type, source);
            staged.map(|staged| (staged, name, content_type))
        };
        let staged = self.core.handle.spawn_blocking(staging).await;
        let (staged, name, content_type) =
            staged.map_err(|_| EngineError::bug("copying a file panicked"))??;
        self.write(move |w, now| w.add_file(mailbox_id, id, &name, &content_type, staged, now))
            .await
    }

    /// Takes a file out of a draft. Until `forget_removed_files`, `restore_file` puts it back.
    pub async fn remove_file(
        &self,
        mailbox_id: Uuid,
        id: Uuid,
        file: Uuid,
    ) -> Result<(), EngineError> {
        self.write(move |w, now| w.set_file_removed(mailbox_id, id, file, true, now))
            .await?;
        Ok(())
    }

    /// Puts back a file taken out of a draft, where it was among the others. If there is no room
    /// for it any more, the draft is too large to be saved until something else goes. Fails with
    /// `NotFound` if it isn't here any more.
    pub async fn restore_file(
        &self,
        mailbox_id: Uuid,
        id: Uuid,
        file: Uuid,
    ) -> Result<(), EngineError> {
        let is_back = self
            .write(move |w, now| w.set_file_removed(mailbox_id, id, file, false, now))
            .await?;
        if is_back {
            Ok(())
        } else {
            Err(EngineError::NotFound)
        }
    }

    /// Lets go of the files taken out of a draft, as its window closes and with it the way to put
    /// them back.
    pub async fn forget_removed_files(&self, id: Uuid) -> Result<(), EngineError> {
        self.write(move |w, _| w.forget_removed_files(Some(id)))
            .await
    }

    /// The large uploads under way, and those waiting to go on after a failure.
    pub fn uploads(&self) -> Vec<Upload> {
        self.core.uploads.under_way()
    }

    /// Runs a write that queues nothing and changes no View, given the time in seconds since 1970.
    async fn write<T: Send + 'static>(
        &self,
        change: impl FnOnce(&Writes<'_>, i64) -> store::Result<T> + Send + 'static,
    ) -> Result<T, EngineError> {
        let core = Arc::clone(&self.core);
        self.core
            .on_runtime(async move {
                let (store, queueing) = Queueing::begin(&core).ok_or(EngineError::SignedOut)?;
                let now = unix_seconds((core.clock)());
                let write = move || {
                    // Until the write is over, though nobody waits for it any more.
                    let _queueing = queueing;
                    store.write(move |w| change(w, now))
                };
                let written = tokio::task::spawn_blocking(write).await;
                Ok(written.map_err(|_| EngineError::bug("the store's write panicked"))??)
            })
            .await
    }

    /// Queues a save of what has been typed into the draft since the last one, if anything. It is
    /// kept, shown and sent as [`Engine::set_flag`]'s Actions are. Fails with `DraftTooLarge` if
    /// the server wouldn't take it, and then it stays on this Device.
    pub async fn save_draft(&self, mailbox_id: Uuid, id: Uuid) -> Result<(), EngineError> {
        let saved = self
            .queue(mailbox_id, move |w, now| {
                let saved = w.save_draft(mailbox_id, id, now)?;
                Ok(if saved { vec![id] } else { vec![] })
            })
            .await?;
        if !saved.is_empty() {
            self.start_saving(mailbox_id);
        }
        Ok(())
    }

    /// Sends a draft, with what was last typed into it. It is in the outbox before this returns, and
    /// goes once the server has its last save. From then on it shows as waiting to be sent, and
    /// what is typed into it is a new draft. Asked again for the same text, it does nothing.
    ///
    /// Fails with `SendRefused` if it can be told here that the server wouldn't take it, and then
    /// nothing has changed. If the server refuses it later, `actions_dropped` says so, and the text
    /// is a draft. `AlreadySent` is a question for the person, and [`Engine::send_draft_again`] is
    /// for when they say yes.
    pub async fn send_draft(&self, mailbox_id: Uuid, id: Uuid) -> Result<(), EngineError> {
        self.queue_send(mailbox_id, id, false).await
    }

    /// [`Engine::send_draft`], once the person has agreed that a message that went already goes a
    /// second time.
    pub async fn send_draft_again(&self, mailbox_id: Uuid, id: Uuid) -> Result<(), EngineError> {
        self.queue_send(mailbox_id, id, true).await
    }

    async fn queue_send(
        &self,
        mailbox_id: Uuid,
        id: Uuid,
        may_repeat: bool,
    ) -> Result<(), EngineError> {
        let queued = self
            .queue(mailbox_id, move |w, now| {
                let is_queued = w.send_draft(mailbox_id, id, may_repeat, now)?;
                Ok(if is_queued { vec![id] } else { vec![] })
            })
            .await?;
        if !queued.is_empty() {
            self.start_saving(mailbox_id);
        }
        Ok(())
    }

    /// Moves a draft being written to Trash, with what was last typed into it, whatever its Message
    /// has become. Returns what that did, as [`Engine::change_labels`] does.
    ///
    /// `giving_up` is what is too large to save and the person has agreed to lose. It is forgotten
    /// with the move, and nothing is done if the draft has anything else by now.
    pub async fn trash_draft(
        &self,
        mailbox_id: Uuid,
        id: Uuid,
        giving_up: Option<GivenUp>,
    ) -> Result<LabelsDone, EngineError> {
        let done = self
            .queue(mailbox_id, move |w, now| {
                let (is_saved, moved) = w.trash_draft(mailbox_id, id, giving_up.as_ref(), now)?;
                let is_changed = is_saved || moved.at.is_some();
                Ok(if is_changed { vec![moved] } else { vec![] })
            })
            .await?;
        if !done.is_empty() {
            self.start_saving(mailbox_id);
        }
        Ok(done.into_iter().next().unwrap_or_default())
    }

    /// A save needn't wait for a pass to end. After a failure, it does.
    fn start_saving(&self, mailbox_id: Uuid) {
        if !self.core.is_waiting.load(Ordering::SeqCst) {
            self.core.uploads.start(mailbox_id);
        }
    }

    /// Opens a draft of this Mailbox to go on writing it, downloading it first if this Device
    /// hasn't got it. What was last typed here is there, saved or not, and what it quotes if it
    /// is a reply or a forward. Fails with `DraftNotPlain` if it holds any more than those and
    /// files, and with `DraftSending` if it waits to be sent.
    pub async fn open_draft(
        &self,
        mailbox_id: Uuid,
        message_id: Uuid,
    ) -> Result<OpenDraft, EngineError> {
        let core = Arc::clone(&self.core);
        self.core
            .on_runtime(async move {
                loop {
                    // Not held while it downloads.
                    let store = core.store().ok_or(EngineError::SignedOut)?;
                    let kept = mailbox::read(&store, move |s| {
                        match s.kept_draft(mailbox_id, message_id) {
                            Err(store::Error::DraftSending) => Ok(Err(EngineError::DraftSending)),
                            kept => Ok(Ok(kept?)),
                        }
                    });
                    if let Some(draft) = kept.await?? {
                        return Ok(draft);
                    }
                    let source = async |store: &Arc<Store>| {
                        mailbox::read(store, move |s| s.body_source(mailbox_id, message_id)).await
                    };
                    let before = source(&store).await?;
                    let raw = core
                        .bodies
                        .raw(store, mailbox_id, message_id, Extent::Whole)
                        .await;
                    let store = core.store().ok_or(EngineError::SignedOut)?;
                    // Whatever became of the old text, the draft says something else now.
                    if source(&store).await? != before {
                        continue;
                    }
                    let (raw, _) = raw?;
                    let open = move || {
                        let Some(opened) = store.take_apart(raw)? else {
                            return Ok(None);
                        };
                        let open = move |w: &Writes<'_>| {
                            w.open_draft(mailbox_id, message_id, opened).map(Some)
                        };
                        store.write(open)
                    };
                    let opened = tokio::task::spawn_blocking(open).await;
                    match opened.map_err(|_| EngineError::bug("the store's write panicked"))? {
                        Err(store::Error::DraftChanged) => {}
                        opened => return opened?.ok_or(EngineError::DraftNotPlain),
                    }
                }
            })
            .await
    }

    /// Begins a reply to a Message, which the app calls `id` from then on, with the original quoted
    /// under it. The original is downloaded first if it isn't here, with its own pictures. The line
    /// above the quote says when it was written, by a clock `utc_offset` seconds ahead of UTC.
    ///
    /// It is no draft until something in it changes, a file is attached or it is sent. Fails with
    /// `NotFound` if the original has gone, is in Trash or is a draft, and with `Cancelled` once
    /// [`Engine::cancel_beginning`] is called for it.
    pub async fn begin_reply(
        &self,
        mailbox_id: Uuid,
        id: Uuid,
        message_id: Uuid,
        reply_to: ReplyTo,
        utc_offset: i32,
    ) -> Result<OpenDraft, EngineError> {
        let answering = Answering::Reply(reply_to);
        self.begin(mailbox_id, id, message_id, answering, utc_offset)
            .await
    }

    /// Begins to forward a Message, as [`Engine::begin_reply`] does a reply, with the original quoted
    /// and its files attached. It is to nobody, and answers nothing.
    ///
    /// The files are downloaded first if they aren't here. That goes on after a lost connection, and
    /// `beginnings` says how it gets on. If the message would be too large with all of them, those
    /// that fit come along in order, [`MOST_FILES`] at most, and `left_out` names the rest. Fails
    /// with `DiskFull` too.
    pub async fn begin_forward(
        &self,
        mailbox_id: Uuid,
        id: Uuid,
        message_id: Uuid,
        utc_offset: i32,
    ) -> Result<OpenDraft, EngineError> {
        self.begin(mailbox_id, id, message_id, Answering::Forward, utc_offset)
            .await
    }

    /// Gives up on a reply or a forward that has yet to begin, which the app calls `id`. What has
    /// been downloaded for it is kept, so asking for it again goes on from there.
    pub fn cancel_beginning(&self, id: Uuid) {
        self.core.attachments.cancel_beginning(id);
    }

    /// The replies and forwards that wait for files of the original, and how far those are.
    pub fn beginnings(&self) -> Vec<BeginningDownload> {
        self.core.attachments.beginnings()
    }

    async fn begin(
        &self,
        mailbox_id: Uuid,
        id: Uuid,
        message_id: Uuid,
        answering: Answering,
        utc_offset: i32,
    ) -> Result<OpenDraft, EngineError> {
        let (core, bodies) = (Arc::clone(&self.core), Arc::clone(&self.core.bodies));
        let beginning = core.attachments.begin(id);
        let begun = self.core.on_runtime(async move {
            let of = (mailbox_id, message_id);
            let gathered = tokio::select! {
                gathered = core.gather(of, answering, utc_offset, &beginning) => gathered?,
                () = beginning.cancelled() => return Err(EngineError::Cancelled),
            };
            let store = core.store().ok_or(EngineError::SignedOut)?;
            let write =
                move || store.write(move |w| w.begin_answer(mailbox_id, id, message_id, gathered));
            let begun = tokio::task::spawn_blocking(write).await;
            Ok(begun.map_err(|_| EngineError::bug("the store's write panicked"))??)
        });
        begun.await.map_err(|error| match error {
            EngineError::Cancelled => error,
            // Its files went as they were copied.
            _ if bodies.halted() => EngineError::SignedOut,
            EngineError::FileRefused(FileRefusal::DiskFull) => EngineError::DiskFull,
            error => error,
        })
    }

    /// Runs a write that queues Actions, given the time in seconds since 1970, and returns what it
    /// changed. If that is anything, the app hears which Views to read again, and the outbox goes.
    async fn queue<T: Send + 'static>(
        &self,
        mailbox_id: Uuid,
        actions: impl FnOnce(&Writes<'_>, i64) -> store::Result<Vec<T>> + Send + 'static,
    ) -> Result<Vec<T>, EngineError> {
        let core = Arc::clone(&self.core);
        self.core
            .on_runtime(async move {
                let (store, queueing) = Queueing::begin(&core).ok_or(EngineError::SignedOut)?;
                let now = unix_seconds((core.clock)());
                let write = move || {
                    // Until the write is over, though nobody waits for it any more.
                    let _queueing = queueing;
                    store.write_views(move |w| actions(w, now))
                };
                let (changed, views) = tokio::task::spawn_blocking(write)
                    .await
                    .map_err(|_| EngineError::bug("the store's write panicked"))??;
                if !changed.is_empty() {
                    // Even with no View, as for a Thread with no Label, which may be on show.
                    core.observer.views_changed(views);
                    core.want_again(Wanted::mailbox(mailbox_id));
                    core.queued.notify_one();
                }
                Ok(changed)
            })
            .await
    }

    /// Forgets the dropped Actions up to `position`, once the person has been told of them.
    pub async fn forget_dropped_actions(&self, position: i64) -> Result<(), EngineError> {
        let core = Arc::clone(&self.core);
        self.core
            .on_runtime(async move {
                let store = core.store().ok_or(EngineError::SignedOut)?;
                let write = move || store.write(move |w| w.forget_dropped(position));
                tokio::task::spawn_blocking(write)
                    .await
                    .map_err(|_| EngineError::bug("the store's write panicked"))??;
                Ok(())
            })
            .await
    }

    /// The Message's body, sanitised for the web view, with remote content
    /// allowed for this open if `allow_remote`. Its raw message is
    /// downloaded first if it isn't cached (docs/engine.md, "Bodies").
    pub async fn body(
        &self,
        mailbox_id: Uuid,
        message_id: Uuid,
        allow_remote: bool,
    ) -> Result<Body, EngineError> {
        let core = Arc::clone(&self.core);
        self.core
            .on_runtime(async move {
                let store = core.store().ok_or(EngineError::SignedOut)?;
                core.bodies
                    .body(store, mailbox_id, message_id, allow_remote)
                    .await
            })
            .await
    }

    /// One part of the Message, such as `1.2`, for the web view's
    /// `posthouse-part:` scheme, from its cached raw message: `NotFound` if
    /// `body()` hasn't cached it. Only parts of the Message named are
    /// served. Given what the app calls a reply or a forward, it is a picture of the quote in that.
    pub async fn part(
        &self,
        mailbox_id: Uuid,
        message_id: Uuid,
        part: String,
    ) -> Result<Part, EngineError> {
        let core = Arc::clone(&self.core);
        self.core
            .on_runtime(async move {
                let store = core.store().ok_or(EngineError::SignedOut)?;
                let number = part.clone();
                let quoted = mailbox::read(&store, move |s| {
                    s.quoted_picture(mailbox_id, message_id, &number)
                });
                if let Some((path, content_type)) = quoted.await? {
                    let bytes = tokio::fs::read(path).await;
                    return Ok(Part {
                        content_type,
                        charset: None,
                        bytes: bytes.map_err(|_| EngineError::NotFound)?,
                    });
                }
                core.bodies.part(&store, mailbox_id, message_id, part).await
            })
            .await
    }

    /// Copies what an attachment of a Message holds to `to`, where there must be nothing yet, for
    /// the app to do with as it likes. Fails with `NotFound` if the Message has another raw message
    /// by now, as a draft that was saved again does: its parts are numbered anew.
    ///
    /// If it isn't on this Device it is downloaded first, which goes on after a lost connection.
    /// `downloads_changed` says how that gets on. It is kept for the next time, for as long as there
    /// is room. Fails with `Offline`, with `NotFound` if the Message or the attachment has gone,
    /// with `DiskFull`, and with `Cancelled` once [`Engine::cancel_attachment`] is called for it.
    pub async fn copy_attachment(
        &self,
        attachment: AttachmentId,
        to: PathBuf,
    ) -> Result<(), EngineError> {
        let core = Arc::clone(&self.core);
        self.core
            .on_runtime(async move {
                let store = core.store().ok_or(EngineError::SignedOut)?;
                core.attachments.copy(store, attachment, to).await
            })
            .await
    }

    /// Stops the download of an attachment, for everyone waiting for it. What has come is kept, so
    /// the next one goes on from there.
    pub fn cancel_attachment(&self, attachment: &AttachmentId) {
        self.core.attachments.cancel(attachment);
    }

    /// The downloads of attachments under way.
    pub fn attachment_downloads(&self) -> Vec<AttachmentDownload> {
        self.core.attachments.under_way()
    }

    /// Which attachments of a Message with this raw message can be had without the network, by
    /// part.
    pub fn attachments_here(
        &self,
        mailbox_id: Uuid,
        message_id: Uuid,
        raw: &str,
    ) -> Result<Vec<String>, EngineError> {
        let store = self.store()?;
        let attachments = &self.core.attachments;
        Ok(attachments.here(&store, mailbox_id, message_id, raw)?)
    }
}

/// Runs what works with files beside the store, away from the runtime's own threads.
async fn in_store<T: Send + 'static>(
    store: &Arc<Store>,
    work: impl FnOnce(&Store) -> store::Result<T> + Send + 'static,
) -> Result<T, EngineError> {
    let store = Arc::clone(store);
    let done = tokio::task::spawn_blocking(move || work(&store)).await;
    Ok(done.map_err(|_| EngineError::bug("writing a file panicked"))??)
}

/// Opens the store, and says what it last heard of the Device. At a sign-in it opens only if it is
/// this User's, or has neither mail nor text that may be nowhere else, and records who signed in:
/// `Auth::kept_store` said so earlier, but the file may have changed or stopped reading since.
/// Nothing that opening the engine does after this can fail, so a store that won't do is left as it
/// was.
fn open_store(path: &Path, config: &EngineConfig) -> Result<(Store, Option<LastMe>), EngineError> {
    // A path that can't be looked at may hold one.
    let existed = store::is_there(path).unwrap_or(true);
    let mut confirmed = config.signed_in.is_none();
    let opened = Store::open_checked(path, |w| -> Result<_, EngineError> {
        if let Some(signed_in) = config.signed_in {
            let last = w.last_me()?;
            let own = last.is_some_and(|last| last.user_id == signed_in.user_id)
                || (w.mailboxes()?.is_empty()
                    && !w.texts_left()?.may_be_only_here(signed_in.history));
            if !own {
                return Err(EngineError::StoreNotConfirmed);
            }
            // Each Mailbox keeps the History it was synced in, so one from before a restore still
            // resyncs.
            w.set_last_me(signed_in)?;
        }
        confirmed = true;
        let last = w.last_me()?;
        make_bodies_dir(&config.data_dir)?;
        Ok(last)
    });
    opened.map_err(|error| match error {
        EngineError::StoreTooNew => error,
        _ if existed && !confirmed => EngineError::StoreNotConfirmed,
        error => error,
    })
}

/// Makes the folder the bodies go in, if it isn't there.
pub(crate) fn make_bodies_dir(data_dir: &Path) -> Result<(), EngineError> {
    std::fs::create_dir_all(data_dir.join(BODIES_DIR)).map_err(EngineError::bug)
}

impl Drop for Engine {
    /// Stops the loop, which exits at its next check. Until then it can
    /// neither call the observer nor delete files, since a new engine may
    /// now use the data directory.
    fn drop(&mut self) {
        self.core.dropped.store(true, Ordering::SeqCst);
        self.core.bodies.halt();
        if let Some(run) = lock(&self.core.run).as_ref() {
            run.stop.set();
        }
    }
}

/// An Action on its way into the outbox.
struct Queueing(Arc<Core>);

impl Queueing {
    /// The store to queue it in, or `None` once that has closed.
    fn begin(core: &Arc<Core>) -> Option<(Arc<Store>, Queueing)> {
        let store = lock(&core.store);
        let store = Arc::clone(store.as_ref()?);
        // With `store` held, so that closing it comes before this or sees it.
        core.queueing.fetch_add(1, Ordering::SeqCst);
        Some((store, Queueing(Arc::clone(core))))
    }
}

impl Drop for Queueing {
    fn drop(&mut self) {
        self.0.queueing.fetch_sub(1, Ordering::SeqCst);
    }
}

/// A `sign_out()` on its way. When it ends without signing out, a reason the server gave meanwhile
/// ends the sign-in after all. With none, the loop starts again if it was running; once signed out
/// here, or once the `Engine` is dropped, it doesn't.
struct SigningOut {
    core: Arc<Core>,
    was_running: bool,
}

impl Drop for SigningOut {
    fn drop(&mut self) {
        let core = &self.core;
        let told = {
            let mut told = lock(&core.told_signing_out);
            core.signing_out.store(false, Ordering::SeqCst);
            told.take()
        };
        match told {
            Some(reason) if !core.signed_out_here() => {
                // This is the app's thread if it gave the sign-out up early.
                tracing::dispatcher::with_default(&core.dispatch, || {
                    core.signed_out_by_server(reason);
                });
            }
            _ if self.was_running => core.start(),
            _ => {}
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// One run of the sync loop, registered from `start()` until it exits.
struct Run {
    stop: Arc<Stop>,
    /// Closed when the run's task ends.
    exited: watch::Receiver<()>,
}

impl Run {
    fn exited(&self) -> bool {
        self.exited.has_changed().is_err()
    }

    /// Waits for the run to exit.
    fn wait(&self) -> impl Future<Output = ()> + Send + 'static {
        let mut exited = self.exited.clone();
        async move { while exited.changed().await.is_ok() {} }
    }
}

/// The app's observer, silenced once the `Engine` is dropped.
struct Guarded {
    inner: Arc<dyn Observer>,
    dropped: Arc<AtomicBool>,
}

impl Guarded {
    fn live(&self) -> bool {
        !self.dropped.load(Ordering::SeqCst)
    }
}

impl Observer for Guarded {
    fn views_changed(&self, views: Vec<View>) {
        if self.live() {
            self.inner.views_changed(views);
        }
    }
    fn status(&self, status: SyncStatus) {
        if self.live() {
            self.inner.status(status);
        }
    }
    fn uploads_changed(&self) {
        if self.live() {
            self.inner.uploads_changed();
        }
    }
    fn downloads_changed(&self) {
        if self.live() {
            self.inner.downloads_changed();
        }
    }
    fn actions_dropped(&self) {
        if self.live() {
            self.inner.actions_dropped();
        }
    }
    fn signed_out(&self, reason: SignedOutReason) {
        if self.live() {
            self.inner.signed_out(reason);
        }
    }
}

/// Asks a run to stop: a flag checked between pages, and a wake for its
/// wait, for its requests and for its live connection.
#[derive(Default)]
pub(crate) struct Stop {
    stopping: AtomicBool,
    requests: Notify,
    notify: Notify,
    live: Notify,
    /// The live connection's first try to open has ended.
    first_try: Notify,
    /// Ends the retries of an unsaved token pair.
    saving: Notify,
}

impl Stop {
    fn set(&self) {
        self.stopping.store(true, Ordering::SeqCst);
        self.requests.notify_waiters();
        self.notify.notify_one();
        self.live.notify_one();
        self.saving.notify_one();
    }

    pub(crate) fn is_set(&self) -> bool {
        self.stopping.load(Ordering::SeqCst)
    }

    /// Returns once it is set.
    pub(crate) async fn stopped(&self) {
        // Made before the flag is read, so that it hears of one set in between.
        let told = self.requests.notified();
        if !self.is_set() {
            told.await;
        }
    }
}

struct Core {
    session: Arc<Session>,
    bodies: Arc<Bodies>,
    attachments: Arc<Attachments>,
    /// `None` once signed out.
    store: Mutex<Option<Arc<Store>>>,
    /// How many Actions are on their way into the store's outbox.
    queueing: AtomicUsize,
    data_dir: PathBuf,
    /// The app's observer, silenced once the `Engine` is dropped.
    observer: Arc<dyn Observer>,
    /// The `Engine` is gone; its loop is on its way out.
    dropped: Arc<AtomicBool>,
    jitter: Jitter,
    clock: Clock,
    upload_piece: usize,
    handle: Handle,
    dispatch: Dispatch,
    /// Wakes the loop: `sync_now()`, `network_changed()` and Nudges.
    wake: Notify,
    /// How many times the loop has been woken, so it can tell a new wake
    /// from one whose work it already took.
    wakes: AtomicU64,
    /// An Action joined the outbox. Unlike `wake`, it doesn't cut short a wait after a failure,
    /// or each Action taken offline would try again.
    queued: Notify,
    /// The server has answered some Actions, or the loop began to wait after a failure.
    answered: Arc<Notify>,
    /// The loop is waiting after a failure, and nothing goes until it is over.
    is_waiting: AtomicBool,
    /// What goes on beside the loop, and outlasts a run.
    uploads: Arc<Uploads>,
    /// Cuts short a wait to reconnect the live connection has under way.
    live_retry: Notify,
    /// The Mac woke: a wait for a retry checks the wall clock again.
    woken: Notify,
    /// The same, for the live connection's wait to reconnect.
    live_woken: Notify,
    /// What the next pass syncs.
    wanted: Mutex<Wanted>,
    /// Signed out, and the data directory is gone, or left for the next
    /// sign-in.
    signed_out: AtomicBool,
    /// Signed out on the server, but the data directory wouldn't delete:
    /// the reason `signed_out` will give once it does.
    cleanup: Mutex<Option<SignedOutReason>>,
    /// A `sign_out()` is on its way.
    signing_out: AtomicBool,
    /// Why the server ended the sign-in while a `sign_out()` was on its way, for when that fails.
    /// `signing_out` is cleared with this held, so no reason falls between the two.
    told_signing_out: Mutex<Option<Ending>>,
    /// Held while `finish_sign_out` runs, which the loop and a download
    /// may both call.
    finishing: Mutex<()>,
    run: Mutex<Option<Run>>,
    /// Whether the loop has started since the engine opened.
    has_run: AtomicBool,
}

impl Core {
    /// Gets all that a reply to this Message, or a forward of it, begins with. The store isn't held
    /// while anything downloads.
    async fn gather(
        self: &Arc<Self>,
        (mailbox_id, message_id): (Uuid, Uuid),
        answering: Answering,
        utc_offset: i32,
        beginning: &Beginning,
    ) -> Result<Begun, EngineError> {
        let store = || self.store().ok_or(EngineError::SignedOut);
        let held = store()?;
        let answered = mailbox::read(&held, move |s| Ok(s.answered(mailbox_id, message_id)));
        let answered = answered.await??;
        drop(held);
        let (raw, source, listed) = self
            .bodies
            .without_attachments(store()?, mailbox_id, message_id)
            .await?;
        let plan =
            move || answer::plan(message_id, &raw, &listed, &answered, answering, utc_offset);
        let planned = tokio::task::spawn_blocking(plan).await;
        let Planned {
            mut begun,
            pictures,
            files,
        } = planned.map_err(|_| EngineError::bug("quoting a message panicked"))?;

        let all = pictures.iter().chain(files.iter().map(|(holds, _)| holds));
        let needed = all.filter_map(|holds| match holds {
            Holds::Listed(attachment) => Some(answer::size_of(attachment)),
            Holds::Bytes(_) => None,
        });
        beginning.needs(needed.sum());
        let get = async |holds: Holds| -> Result<Staged, EngineError> {
            let store = store()?;
            let attachment = match holds {
                Holds::Listed(attachment) => attachment,
                Holds::Bytes(holds) => return in_store(&store, move |s| s.stage(&holds)).await,
            };
            let file = Arc::new(in_store(&store, Store::new_file).await?);
            let wanted = AttachmentId {
                mailbox_id,
                message_id,
                raw: source.hash.clone(),
                part: attachment.part.clone(),
            };
            let size = answer::size_of(&attachment);
            beginning.copy(store, wanted, size, file.clone()).await?;
            let file = Arc::into_inner(file).ok_or_else(|| {
                EngineError::bug("something still writes to a file that was copied")
            })?;
            let written = tokio::task::spawn_blocking(move || file.written()).await;
            Ok(written.map_err(|_| EngineError::bug("reading a file panicked"))??)
        };
        for picture in pictures {
            begun.pictures.push(get(picture).await?);
        }
        for (holds, file) in files {
            begun.files.push((file, get(holds).await?));
        }
        Ok(begun)
    }

    fn store(&self) -> Option<Arc<Store>> {
        lock(&self.store).clone()
    }

    /// Runs `task` on the engine's runtime, logging to its subscriber,
    /// whatever calls it.
    async fn on_runtime<T: Send + 'static>(
        &self,
        task: impl Future<Output = Result<T, EngineError>> + Send + 'static,
    ) -> Result<T, EngineError> {
        self.handle
            .spawn(task.with_subscriber(self.dispatch.clone()))
            .await
            .unwrap_or_else(|_| Err(EngineError::bug("the engine's task failed")))
    }

    /// Signed out, or signed out on the server with the data directory
    /// still to delete.
    fn signed_out_here(&self) -> bool {
        self.signed_out.load(Ordering::SeqCst) || lock(&self.cleanup).is_some()
    }

    /// `Engine::start`, which also does nothing once the `Engine` is
    /// dropped or signed out here.
    fn start(self: &Arc<Self>) {
        if self.dropped.load(Ordering::SeqCst) || self.signed_out_here() {
            return;
        }
        let mut slot = lock(&self.run);
        let previous = match &*slot {
            Some(run) if !run.exited() => {
                if !run.stop.is_set() {
                    return;
                }
                Some(run.wait())
            }
            _ => None,
        };
        let stop = Arc::new(Stop::default());
        let (alive, exited) = watch::channel(());
        let core = Arc::clone(self);
        let looping = Arc::clone(&stop);
        let task = async move {
            // Dropped when the task ends, which is what `exited` hears.
            let _alive = alive;
            if let Some(previous) = previous {
                previous.await;
            }
            let sync = async {
                let ended = Arc::clone(&core).run_loop(Arc::clone(&looping)).await;
                // The live connection ends with the loop, however it ends.
                looping.set();
                ended
            };
            let live = Live {
                session: Arc::clone(&core.session),
                sync: &*core,
                jitter: Arc::clone(&core.jitter),
                stopping: &looping.stopping,
                stop: &looping.live,
                retry: &core.live_retry,
                clock: Arc::clone(&core.clock),
                woken: &core.live_woken,
                first_try: &looping.first_try,
            };
            let saving = core.session.keep_saving(&looping.saving);
            let uploading = core.run_uploads(&looping);
            let (ended, (), (), ()) = tokio::join!(sync, live.run(), saving, uploading);
            // Only now, with the live connection closed, does nothing else
            // hold the store.
            if let Some(reason) = ended {
                core.signed_out_by_server(reason);
            } else {
                // Nothing can refresh now, so this is the last pair: an app
                // stopping for the background may be killed before it runs
                // again.
                core.session.retry_save();
            }
        };
        self.handle
            .spawn(task.with_subscriber(self.dispatch.clone()));
        *slot = Some(Run { stop, exited });
    }

    /// `Engine::stop`.
    async fn stop(&self) {
        let run = lock(&self.run)
            .as_ref()
            .map(|run| (Arc::clone(&run.stop), run.wait()));
        let Some((stop, exited)) = run else { return };
        stop.set();
        exited.await;
        let mut slot = lock(&self.run);
        if slot
            .as_ref()
            .is_some_and(|run| Arc::ptr_eq(&run.stop, &stop))
        {
            *slot = None;
        }
    }

    /// Returns once no save or `send` of a draft waits, but for those that can't go for now.
    async fn saves_sent(&self) {
        let mut is_started = false;
        while self.running() {
            let answered = self.answered.notified();
            let Some(store) = self.store() else { return };
            let Ok(saves) = mailbox::read(&store, |s| s.unsent_saves()).await else {
                return;
            };
            drop(store);
            if !is_started {
                // The loop may be busy, or waiting after a failure.
                saves.iter().for_each(|(id, _)| self.uploads.start(*id));
                is_started = true;
            }
            let is_loop_waiting = self.is_waiting.load(Ordering::SeqCst);
            if self.uploads.all_wait(&saves) || (is_loop_waiting && !self.uploads.is_busy()) {
                return;
            }
            answered.await;
        }
    }

    /// Whether the loop runs and hasn't been asked to stop.
    fn running(&self) -> bool {
        lock(&self.run)
            .as_ref()
            .is_some_and(|run| !run.exited() && !run.stop.is_set())
    }

    /// Wakes the loop to sync `wanted` too.
    fn want(&self, wanted: Wanted) {
        {
            let mut held = lock(&self.wanted);
            held.merge(wanted);
            self.wakes.fetch_add(1, Ordering::SeqCst);
        }
        self.wake.notify_one();
    }

    /// Runs passes until the run stops. Returns why the server ended the
    /// sign-in, if it did; the caller signs out once the live connection has
    /// closed.
    async fn run_loop(self: Arc<Self>, stop: Arc<Stop>) -> Option<Ending> {
        lock(&self.wanted).me = true;
        self.recover_drafts(!self.has_run.swap(true, Ordering::SeqCst))
            .await;
        // The live connection's first open asks for `/v1/me` too, so a
        // start fetches it once. Without a live connection, or with a slow
        // one, the loop goes ahead.
        tokio::select! {
            () = stop.notify.notified() => return None,
            () = stop.first_try.notified() => {}
            () = tokio::time::sleep(FIRST_TRY_WAIT) => {}
        }
        let mut attempt: u32 = 0;
        // What the last pass that worked, or the saves since, had the observer told.
        let mut told = None;
        while !stop.is_set() {
            // The work and the wakes that asked for it, read together: a
            // wake adds its work and counts itself under the same lock.
            let (work, seen) = {
                let mut wanted = lock(&self.wanted);
                (
                    std::mem::take(&mut *wanted),
                    self.wakes.load(Ordering::SeqCst),
                )
            };
            if work.is_empty() {
                // A save has ended with nothing to fetch, or it is a wake whose work an earlier
                // pass did.
                self.tell_progress(&mut told);
                tokio::select! {
                    () = stop.notify.notified() => {}
                    () = self.queued.notified() => {}
                    () = self.wake.notified() => {}
                }
                continue;
            }
            if work.signed_out.is_some() {
                return work.signed_out;
            }
            self.observer.status(SyncStatus::Syncing);
            told = None;
            let outcome = self.pass(&stop, work).await;
            if let Err(failure) = &outcome
                && let Some(reason) = failure.signs_out()
            {
                return Some(reason);
            }
            let wait = match outcome {
                Ok(()) => {
                    attempt = 0;
                    self.tell_progress(&mut told);
                    None
                }
                Err(Failure::Stopped) => break,
                Err(Failure::UpgradeRequired) => {
                    tracing::warn!("app version no longer supported");
                    self.observer.status(SyncStatus::UpgradeRequired);
                    None
                }
                Err(Failure::Bug(reason)) => {
                    tracing::error!(%reason, "sync failed");
                    self.observer.status(SyncStatus::Failing { reason });
                    None
                }
                Err(failure) => {
                    let wait = match failure {
                        Failure::Busy {
                            retry_after: Some(wait),
                            ..
                        } => wait.min(LONGEST_RETRY),
                        _ => backoff(attempt, (self.jitter)()),
                    };
                    attempt = attempt.saturating_add(1);
                    tracing::warn!(?failure, wait_secs = wait.as_secs(), "sync failed; waiting");
                    self.bodies.pause();
                    let retry_at = time_after((self.clock)(), wait);
                    self.observer.status(status_of(&failure, retry_at));
                    Some((wait, retry_at))
                }
            };
            let mut deadline = wait.map(|(wait, _)| tokio::time::Instant::now() + wait);
            self.is_waiting.store(wait.is_some(), Ordering::SeqCst);
            self.answered.notify_waiters();
            loop {
                tokio::select! {
                    () = stop.notify.notified() => break,
                    // tokio's clock stops while the Mac sleeps, the wall
                    // clock doesn't: the retry keeps to its `retry_at`.
                    () = self.woken.notified(), if wait.is_some() => {
                        let Some((_, retry_at)) = wait else { continue };
                        match retry_at.duration_since((self.clock)()) {
                            // Only ever sooner: a clock set back on waking
                            // mustn't stretch the wait.
                            Ok(left) => {
                                let by_clock = tokio::time::Instant::now() + left;
                                deadline = deadline.map(|d| d.min(by_clock));
                            }
                            Err(_) => break,
                        }
                    }
                    () = self.wake.notified() => {
                        // A wake whose work this pass took, such as the
                        // live connection's first open, doesn't cut a
                        // Retry-After short.
                        if self.wakes.load(Ordering::SeqCst) != seen {
                            attempt = 0;
                            break;
                        }
                    }
                    () = self.queued.notified(), if wait.is_none() => break,
                    () = sleep_until(deadline) => break,
                }
            }
            self.is_waiting.store(false, Ordering::SeqCst);
        }
        self.bodies.stop_prefetch();
        None
    }

    /// Says how things are once a pass has worked: all is synced, unless a save is under way or has
    /// failed. The same isn't said twice.
    fn tell_progress(&self, told: &mut Option<SyncStatus>) {
        let status = match self.uploads.progress() {
            Progress::Done if lock(&self.wanted).is_empty() => SyncStatus::Idle,
            // What follows says when all is done.
            Progress::Done | Progress::Saving => return,
            Progress::Failed(retry_at) => SyncStatus::DraftsWaiting { retry_at },
        };
        if told.as_ref() != Some(&status) {
            self.observer.status(status.clone());
            *told = Some(status);
        }
    }

    /// Saves drafts on the server until the run stops, telling the loop as each has ended.
    async fn run_uploads(&self, stop: &Arc<Stop>) {
        let Some(store) = self.store() else { return };
        self.uploads.retry_now();
        let cx = self.context(store, stop);
        let tell = |ended| {
            match ended {
                Ended::Saved(mailbox_id) => self.want_again(Wanted::mailbox(mailbox_id)),
                Ended::Gone(mailbox_id) => self.want_again(Wanted {
                    me: true,
                    ..Wanted::mailbox(mailbox_id)
                }),
                Ended::Failed => {}
            }
            self.queued.notify_one();
        };
        self.uploads.run(&cx, tell).await;
    }

    fn context(&self, store: Arc<Store>, stop: &Arc<Stop>) -> Context {
        Context {
            session: Arc::clone(&self.session),
            store,
            observer: Arc::clone(&self.observer),
            stop: Arc::clone(stop),
            answered: Arc::clone(&self.answered),
            uploads: Arc::clone(&self.uploads),
            clock: Arc::clone(&self.clock),
            jitter: Arc::clone(&self.jitter),
            piece: self.upload_piece,
        }
    }

    /// Queues what was typed into drafts and never saved, as when the app was killed. The first
    /// pass sends it. If it can't, it stays in the store for the next launch. At a launch, it also
    /// forgets the drafts that have gone. The loop starts again after a sign-out that failed too,
    /// when the app may have any of them open.
    async fn recover_drafts(&self, is_launch: bool) {
        let Some(store) = self.store() else { return };
        let now = unix_seconds((self.clock)());
        let recover = move |w: &Writes<'_>| {
            if is_launch {
                w.forget_gone_drafts()?;
            }
            w.save_unsaved_drafts(now)
        };
        match mailbox::write(&store, recover).await {
            Ok((_, views)) if views.is_empty() => {}
            Ok((_, views)) => self.observer.views_changed(views),
            Err(failure) => tracing::error!(?failure, "couldn't save the drafts left"),
        }
    }

    /// `/v1/me` if wanted, then the Mailboxes wanted, at once. What fails
    /// stays wanted for the next pass. Returns the failure that matters
    /// most, if any.
    async fn pass(&self, stop: &Arc<Stop>, work: Wanted) -> Result<(), Failure> {
        let Some(store) = self.store() else {
            self.want_again(work);
            return Err(Failure::Stopped);
        };
        let cx = self.context(store, stop);
        let mut targets = BTreeSet::new();
        if work.me {
            match self.sync_me(&cx).await {
                Ok(behind) => targets.extend(behind),
                Err(failure) => {
                    self.want_again(work);
                    return Err(failure);
                }
            }
        }
        let stored = match mailbox::read(&cx.store, |s| s.mailboxes()).await {
            Ok(stored) => stored,
            Err(failure) => {
                self.want_again(work);
                return Err(failure);
            }
        };
        // A Mailbox `/v1/me` no longer lists is gone from the store.
        let mailboxes: Vec<Uuid> = stored
            .iter()
            .map(|m| m.id)
            .filter(|id| work.all || targets.contains(id) || work.mailboxes.contains(id))
            .collect();
        let outcomes = join_all(mailboxes.iter().map(|&id| mailbox::sync(&cx, id))).await;
        let mut worst = Ok(());
        for (&mailbox_id, outcome) in mailboxes.iter().zip(outcomes) {
            let Err(failure) = outcome else { continue };
            if failure != Failure::Stopped {
                tracing::warn!(%mailbox_id, ?failure, "mailbox sync failed");
            }
            let mut again = Wanted::mailbox(mailbox_id);
            // The Mailbox may be gone: `/v1/me` says.
            again.me = failure == Failure::NotFound;
            self.want_again(again);
            worst = Err(match worst {
                Err(held) => worse(held, failure),
                Ok(()) => failure,
            });
        }
        if worst.is_ok() {
            self.bodies.synced(&cx.store).await;
            self.attachments.synced(&cx.store).await;
        }
        worst
    }

    /// Adds work without waking the loop, such as what a pass didn't finish:
    /// the loop's wait after the failure decides when it runs.
    fn want_again(&self, work: Wanted) {
        lock(&self.wanted).merge(work);
    }

    /// Fetches `/v1/me`, keeps each Mailbox it lists, and removes any it
    /// doesn't. Returns the Mailboxes the store is behind on: a server
    /// version or history other than the synced one, or no synced version, as
    /// a new Mailbox has, or anything waiting in its outbox. An answer for
    /// someone other than the store's User writes nothing, and ends the
    /// sign-in.
    async fn sync_me(&self, cx: &Context) -> Result<Vec<Uuid>, Failure> {
        let me = cx.session.me(&cx.stop).await?;
        let (last, stored) =
            mailbox::read(&cx.store, |s| Ok((s.last_me()?, s.mailboxes()?))).await?;
        if last.is_some_and(|last| last.user_id != me.user.id) {
            tracing::error!("the store is another User's; signing out and keeping it");
            return Err(Failure::SignInAgain);
        }
        let gone: Vec<Uuid> = stored
            .iter()
            .map(|m| m.id)
            .filter(|id| !me.mailboxes.iter().any(|m| m.id == *id))
            .collect();
        let mut gone_views = Vec::new();
        for &mailbox_id in &gone {
            let labels = mailbox::read(&cx.store, move |s| s.labels(mailbox_id)).await?;
            gone_views.extend(labels.iter().map(|l| View {
                mailbox_id,
                label_id: l.id,
            }));
        }
        let (user_id, history) = (me.user.id, me.history);
        let listed = me.mailboxes;
        let versions: Vec<(Uuid, i64)> = listed.iter().map(|m| (m.id, m.version)).collect();
        let removing = gone.clone();
        let (dropped, _) = mailbox::write(&cx.store, move |w| {
            w.set_last_me(LastMe { user_id, history })?;
            let mut dropped = false;
            for summary in &listed {
                w.put_mailbox(summary)?;
            }
            for &mailbox_id in &removing {
                dropped |= w.remove_mailbox(mailbox_id)?;
            }
            Ok(dropped)
        })
        .await?;
        for mailbox_id in gone {
            tracing::info!(%mailbox_id, "mailbox gone from /v1/me; removed");
            self.uploads.forget(mailbox_id);
        }
        if !gone_views.is_empty() {
            self.observer.views_changed(gone_views);
        }
        if dropped {
            tracing::warn!("a Mailbox went with Actions waiting for it; dropped");
            self.observer.actions_dropped();
        }
        mailbox::read(&cx.store, move |s| {
            let mut behind = s.mailboxes_waiting()?;
            for (mailbox_id, version) in versions {
                match s.synced_version(mailbox_id)? {
                    // After a server restore the history is another, even
                    // where the version is the same: the changes call
                    // answers `410` and the Mailbox resyncs.
                    Some(synced)
                        if synced == version && s.synced_history(mailbox_id)? == Some(history) => {}
                    _ => behind.push(mailbox_id),
                }
            }
            Ok(behind)
        })
        .await
    }

    /// A download found the server ended the sign-in: stops the loop, then
    /// signs out as the loop does.
    async fn signed_out_by_download(&self, ending: Ending) {
        if self.dropped.load(Ordering::SeqCst) || self.signed_out.load(Ordering::SeqCst) {
            return;
        }
        self.stop().await;
        self.signed_out_by_server(ending);
    }

    /// Signs out after a `device-revoked` or `sign-in-again`. If the data
    /// directory won't delete, the status says `Failing`, and `sign_out()`
    /// tries again.
    fn signed_out_by_server(&self, ending: Ending) {
        let signing_out = {
            let mut told = lock(&self.told_signing_out);
            let signing_out = self.signing_out.load(Ordering::SeqCst);
            if signing_out && ending == Ending::SignInAgain {
                // The person asked for the store to go, which `sign_out()` sees to. If it fails, it
                // acts on this.
                *told = Some(ending);
                return;
            }
            signing_out
        };
        let ending = match ending {
            // During `sign_out()`, the refusal is the sign-out's own.
            _ if signing_out => Ending::SignedOut,
            ending => {
                tracing::warn!(reason = ?ending, "the server ended the sign-in; signing out");
                ending
            }
        };
        if let Err(error) = self.finish_sign_out(ending) {
            self.observer.status(SyncStatus::Failing {
                reason: error.to_string(),
            });
        }
    }

    /// Closes the store, deletes the data directory, unless the person is to
    /// sign in again, then tells the app, once. If the directory won't
    /// delete, it fails and keeps the reason, so a later `sign_out()` can try
    /// again. The loop is stopped by the caller, or is the caller.
    ///
    /// From here on the engine neither deletes nor writes anything, nor saves
    /// a token pair, even if the app still holds it: a new engine may use the
    /// directory as soon as the app hears. A dropped engine's loop does
    /// nothing here, for the same reason.
    fn finish_sign_out(&self, ending: Ending) -> Result<(), EngineError> {
        let _finishing = lock(&self.finishing);
        if self.dropped.load(Ordering::SeqCst) || self.signed_out.load(Ordering::SeqCst) {
            return Ok(());
        }
        self.bodies.halt();
        self.session.stop_saving();
        let tried = *lock(&self.cleanup);
        let reason = tried.unwrap_or_else(|| self.close_store(ending));
        *lock(&self.cleanup) = Some(reason);
        if let Some(run) = lock(&self.run).as_ref() {
            run.stop.set();
        }
        if reason != SignedOutReason::SignInAgain {
            self.delete_data_dir()?;
        }
        if !self.signed_out.swap(true, Ordering::SeqCst) {
            lock(&self.cleanup).take();
            self.observer.signed_out(reason);
        }
        Ok(())
    }

    /// Closes the store, before its files go, and says why, with what goes with it. A loss is on
    /// the disk before this returns, so the app can quit part-way through the delete. If it can't
    /// be written, the delete goes on.
    fn close_store(&self, ending: Ending) -> SignedOutReason {
        let store = lock(&self.store).take();
        let count = || store.as_deref().and_then(|store| self.count_unsent(store));
        match ending {
            // The app has asked the person.
            Ending::SignedOut => SignedOutReason::SignedOut,
            Ending::Revoked => {
                let here = LostChanges { count: count() };
                // An earlier try got as far as this, and the app quit before the person signed in
                // again. What it left of the store may be a new one, with nothing in it.
                let lost = match lost_changes::read(&self.data_dir) {
                    Some(earlier) => earlier.or_more(here),
                    None => here,
                };
                if lost.count != Some(0)
                    && let Err(error) = lost_changes::keep(&self.data_dir, lost)
                {
                    tracing::warn!(error = ?error.kind(), "couldn't keep the lost count");
                }
                SignedOutReason::DeviceRevoked { lost: lost.count }
            }
            Ending::SignInAgain => {
                // Nothing deleted this store after all, so what was to go with it is still in it.
                if lost_changes::read(&self.data_dir).is_some()
                    && count().is_some_and(|unsent| unsent > 0)
                    && let Err(error) = lost_changes::forget(&self.data_dir)
                {
                    tracing::warn!(error = ?error.kind(), "couldn't forget the lost count");
                }
                SignedOutReason::SignInAgain
            }
        }
    }

    /// How many unsent Actions deleting the store loses, or `None` if that can't be told. It never
    /// waits for a write: an Action still on its way in may or may not be there.
    fn count_unsent(&self, store: &Store) -> Option<u32> {
        if self.queueing.load(Ordering::SeqCst) > 0 {
            return None;
        }
        store
            .unsent_actions()
            .inspect_err(|error| tracing::warn!(%error, "couldn't count the unsent Actions"))
            .ok()
    }

    fn delete_data_dir(&self) -> Result<(), EngineError> {
        const TRIES: usize = 10;
        // A copy that was still being written can add a file to a folder as that goes. No more
        // begin.
        let full = std::io::ErrorKind::DirectoryNotEmpty;
        let mut deleted = std::fs::remove_dir_all(&self.data_dir);
        for _ in 1..TRIES {
            if !matches!(&deleted, Err(error) if error.kind() == full) {
                break;
            }
            deleted = std::fs::remove_dir_all(&self.data_dir);
        }
        match deleted {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                tracing::error!(error = ?e.kind(), "couldn't delete the data directory");
                Err(EngineError::bug(format!(
                    "couldn't delete the data directory ({:?})",
                    e.kind()
                )))
            }
            _ => Ok(()),
        }
    }
}

impl live::Loop for Core {
    fn wake(&self, wake: Wake) {
        self.want(match wake {
            Wake::Me => Wanted {
                me: true,
                ..Wanted::default()
            },
            Wake::Mailbox(mailbox_id) => Wanted::mailbox(mailbox_id),
            Wake::SignedOut(reason) => Wanted {
                signed_out: Some(reason),
                ..Wanted::default()
            },
        });
    }

    fn store(&self) -> Option<Arc<Store>> {
        Core::store(self)
    }
}

/// How long a start waits for the live connection's first try to open
/// before the loop goes ahead without it.
const FIRST_TRY_WAIT: Duration = Duration::from_secs(2);

/// How long `finish_saves()` holds up an app that is quitting.
const FINISH_SAVES: Duration = Duration::from_secs(3);

/// What the loop's next pass syncs.
#[derive(Debug, Default)]
struct Wanted {
    /// Fetch `/v1/me` first, then sync each Mailbox it shows the store is
    /// behind on.
    me: bool,
    /// Sync every Mailbox, as the app asked.
    all: bool,
    /// Sync these Mailboxes, which Nudges said are behind.
    mailboxes: BTreeSet<Uuid>,
    /// The live connection heard the server ended the sign-in: sign out.
    signed_out: Option<Ending>,
}

impl Wanted {
    fn all() -> Wanted {
        Wanted {
            all: true,
            ..Wanted::default()
        }
    }

    fn mailbox(mailbox_id: Uuid) -> Wanted {
        Wanted {
            mailboxes: BTreeSet::from([mailbox_id]),
            ..Wanted::default()
        }
    }

    fn is_empty(&self) -> bool {
        !self.me && !self.all && self.mailboxes.is_empty() && self.signed_out.is_none()
    }

    fn merge(&mut self, other: Wanted) {
        self.me |= other.me;
        self.all |= other.all;
        self.mailboxes.extend(other.mailboxes);
        self.signed_out = self.signed_out.or(other.signed_out);
    }
}

/// Which failure of several the loop acts on: the one that stops it, then
/// one worth waiting for, then a bug.
fn rank(failure: &Failure) -> u8 {
    match failure {
        Failure::Revoked | Failure::SignInAgain => 6,
        Failure::Stopped => 5,
        Failure::UpgradeRequired => 4,
        Failure::Offline(_) | Failure::Busy { .. } => 3,
        Failure::NotFound | Failure::Unauthorized | Failure::SignInFailed => 2,
        Failure::Bug(_)
        | Failure::ChangesExpired
        | Failure::HashMismatch
        | Failure::DiskFull
        | Failure::TooOld
        | Failure::TooLarge(_) => 1,
    }
}

/// The failure of two the loop acts on. Of two worth waiting for, the one
/// with the longer `Retry-After` wins, so every Mailbox waits at least as
/// long as the server asked (sync spec, section 10).
fn worse(held: Failure, new: Failure) -> Failure {
    let retry_after = |failure: &Failure| match failure {
        Failure::Busy { retry_after, .. } => *retry_after,
        _ => None,
    };
    match rank(&held).cmp(&rank(&new)) {
        std::cmp::Ordering::Greater => held,
        std::cmp::Ordering::Less => new,
        std::cmp::Ordering::Equal if retry_after(&new) > retry_after(&held) => new,
        std::cmp::Ordering::Equal => held,
    }
}

fn status_of(failure: &Failure, retry_at: SystemTime) -> SyncStatus {
    match failure {
        Failure::Offline(_) | Failure::Busy { .. } => SyncStatus::Offline { retry_at },
        other => SyncStatus::Failing {
            reason: describe(other),
        },
    }
}

/// A failure as a status reason: what kind it is, nothing more.
fn describe(failure: &Failure) -> String {
    match failure {
        Failure::Busy { status, .. } => format!("status {status}"),
        Failure::Offline(_) => "offline".into(),
        Failure::Unauthorized => "unauthorized".into(),
        Failure::SignInFailed => "sign-in-failed".into(),
        Failure::Revoked => "device-revoked".into(),
        Failure::SignInAgain => "sign-in-again".into(),
        Failure::NotFound => "not-found".into(),
        Failure::ChangesExpired => "changes-expired".into(),
        Failure::UpgradeRequired => "upgrade-required".into(),
        Failure::Stopped => "stopped".into(),
        Failure::TooOld => "too-old".into(),
        Failure::HashMismatch => "hash-mismatch".into(),
        Failure::DiskFull => "disk-full".into(),
        Failure::TooLarge(_) => "too-large".into(),
        Failure::Bug(reason) => reason.clone(),
    }
}

/// Waits until `deadline`, or for ever with none.
pub(crate) async fn sleep_until(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}
