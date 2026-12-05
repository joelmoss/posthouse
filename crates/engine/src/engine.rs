//! The engine an app opens once signed in: its data directory, the sync
//! loop, and the callbacks it reports through (docs/engine.md, "Sync").

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime};

use futures::future::join_all;
use posthouse_protocol::TokenPair;
use tokio::runtime::{Handle, Runtime};
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tracing::Dispatch;
use tracing::instrument::WithSubscriber;
use uuid::Uuid;

use crate::log::{self, LogLevel, Logger};
use crate::store::{Store, View};
use crate::sync::client::{Api, Failure, Session};
use crate::sync::mailbox::{self, Context};
use crate::sync::transport::{ReqwestTransport, Transport};
use crate::sync::{AppVersion, backoff};

/// The folder, inside the data directory, that bodies will be kept in.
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
}

/// Keeps the token pair, in the Keychain. Every new pair reaches `save`
/// before the engine uses it, so the app must keep it before returning.
pub trait TokenStore: Send + Sync {
    fn save(&self, tokens: TokenPair);
}

/// Hears what the engine does in the background.
pub trait Observer: Send + Sync {
    /// These Views have new rows, or rows that changed or went.
    fn views_changed(&self, views: Vec<View>);
    fn status(&self, status: SyncStatus);
    /// The engine has deleted its data. The app deletes the tokens and shows
    /// the sign-in screen.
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
    /// The server revoked the Device, or its refresh token expired.
    DeviceRevoked,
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

impl From<Failure> for EngineError {
    fn from(failure: Failure) -> EngineError {
        match failure {
            Failure::Offline(_) | Failure::Busy { .. } => EngineError::Offline,
            Failure::Unauthorized | Failure::SignInFailed | Failure::Revoked => {
                EngineError::SignedOut
            }
            Failure::NotFound => EngineError::NotFound,
            Failure::UpgradeRequired => EngineError::UpgradeRequired,
            Failure::ChangesExpired => EngineError::bug("changes expired"),
            Failure::Stopped => EngineError::bug("stopped"),
            Failure::Bug(reason) => EngineError::Bug { reason },
        }
    }
}

/// The latest a time the server gives can be: a `Retry-After` too large
/// to add to the clock waits this long instead.
const LONGEST_RETRY: Duration = Duration::from_secs(24 * 60 * 60);

/// The time `wait` from now, bounded so a huge wait from the server can't
/// overflow the clock.
pub(crate) fn time_after(wait: Duration) -> SystemTime {
    let now = SystemTime::now();
    now.checked_add(wait).unwrap_or_else(|| now + LONGEST_RETRY)
}

/// A number from 0 to 1 that shortens each backoff wait.
pub type Jitter = Arc<dyn Fn() -> f64 + Send + Sync>;

/// What `Engine::open` sets up for itself, for tests to replace.
pub struct Seams {
    pub transport: Arc<dyn Transport>,
    /// The runtime the engine's tasks run on.
    pub runtime: Handle,
    pub jitter: Jitter,
    /// The least an event must matter to reach the `Logger`.
    pub log_level: LogLevel,
}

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
    /// in with `tokens`. Nothing is sent until `start()`.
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
            log_level: LogLevel::Warn,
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
        let store = Store::open(config.data_dir.join(STORE_FILE)).map_err(EngineError::bug)?;
        let api = Api::new(seams.transport, &config.app);
        Ok(Engine {
            core: Arc::new(Core {
                session: Arc::new(Session::new(api, tokens, token_store)),
                store: Mutex::new(Some(Arc::new(store))),
                data_dir: config.data_dir,
                observer,
                jitter: seams.jitter,
                handle: seams.runtime,
                dispatch: log::dispatch(logger, seams.log_level),
                wake: Notify::new(),
                me_wanted: AtomicBool::new(true),
                signed_out: AtomicBool::new(false),
                run: Mutex::new(None),
            }),
        })
    }

    /// Starts the sync loop: `/v1/me`, then every Mailbox, then waiting to
    /// be woken. Does nothing if it is running.
    pub fn start(&self) {
        if self.core.signed_out.load(Ordering::SeqCst) {
            return;
        }
        let mut run = lock(&self.core.run);
        if run.is_some() {
            return;
        }
        let stop = Arc::new(Stop::default());
        let core = Arc::clone(&self.core);
        let task = core.run_loop(Arc::clone(&stop));
        let task = self
            .core
            .handle
            .spawn(task.with_subscriber(self.core.dispatch.clone()));
        *run = Some(Run { stop, task });
    }

    /// Stops the sync loop between pages, and returns once it has.
    pub async fn stop(&self) {
        let run = lock(&self.core.run).take();
        if let Some(run) = run {
            run.stop.set();
            let _ = run.task.await;
        }
    }

    /// Syncs every Mailbox now, cutting short any wait.
    pub fn sync_now(&self) {
        self.core.wake.notify_one();
    }

    /// The network came back or changed: syncs now, cutting short any wait.
    pub fn network_changed(&self) {
        self.core.wake.notify_one();
    }

    /// Fetches `/v1/me` again, then syncs. A new Mailbox gets a first sync;
    /// one gone from the list is removed.
    pub fn refresh_mailboxes(&self) {
        self.core.me_wanted.store(true, Ordering::SeqCst);
        self.core.wake.notify_one();
    }

    /// Signs the Device out on the server, then deletes the data directory
    /// and calls `signed_out`. With no answer from the server it fails with
    /// `Offline` and keeps everything, so the person can try again.
    pub async fn sign_out(&self) -> Result<(), EngineError> {
        if self.core.signed_out.load(Ordering::SeqCst) {
            return Err(EngineError::SignedOut);
        }
        let session = Arc::clone(&self.core.session);
        let answer = self
            .core
            .handle
            .spawn(
                async move { session.sign_out().await }.with_subscriber(self.core.dispatch.clone()),
            )
            .await
            .map_err(|_| EngineError::bug("the sign-out task failed"))?;
        match answer {
            // Either way the Device is signed out on the server.
            Ok(()) | Err(Failure::Revoked | Failure::Unauthorized) => {}
            Err(failure) => return Err(failure.into()),
        }
        self.stop().await;
        self.core.finish_sign_out(SignedOutReason::SignedOut);
        Ok(())
    }

    /// The store, for reading.
    pub fn store(&self) -> Result<Arc<Store>, EngineError> {
        self.core.store().ok_or(EngineError::SignedOut)
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        if let Some(run) = lock(&self.core.run).take() {
            run.stop.set();
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// One run of the sync loop.
struct Run {
    stop: Arc<Stop>,
    task: JoinHandle<()>,
}

/// Asks a run to stop: a flag checked between pages, and a wake for its
/// wait.
#[derive(Default)]
struct Stop {
    stopping: Arc<AtomicBool>,
    notify: Notify,
}

impl Stop {
    fn set(&self) {
        self.stopping.store(true, Ordering::SeqCst);
        self.notify.notify_one();
    }

    fn is_set(&self) -> bool {
        self.stopping.load(Ordering::SeqCst)
    }
}

struct Core {
    session: Arc<Session>,
    /// `None` once signed out.
    store: Mutex<Option<Arc<Store>>>,
    data_dir: PathBuf,
    observer: Arc<dyn Observer>,
    jitter: Jitter,
    handle: Handle,
    dispatch: Dispatch,
    /// Wakes the loop: `sync_now()` and `network_changed()`.
    wake: Notify,
    /// Fetch `/v1/me` before the next pass.
    me_wanted: AtomicBool,
    signed_out: AtomicBool,
    run: Mutex<Option<Run>>,
}

impl Core {
    fn store(&self) -> Option<Arc<Store>> {
        lock(&self.store).clone()
    }

    async fn run_loop(self: Arc<Self>, stop: Arc<Stop>) {
        self.me_wanted.store(true, Ordering::SeqCst);
        let mut attempt: u32 = 0;
        while !stop.is_set() {
            self.observer.status(SyncStatus::Syncing);
            let wait = match self.pass(&stop).await {
                Ok(()) => {
                    attempt = 0;
                    self.observer.status(SyncStatus::Idle);
                    None
                }
                Err(Failure::Stopped) => break,
                Err(Failure::Revoked) => {
                    tracing::warn!("device revoked; signing out");
                    self.finish_sign_out(SignedOutReason::DeviceRevoked);
                    break;
                }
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
                    let status = match failure {
                        Failure::Offline(_) | Failure::Busy { .. } => SyncStatus::Offline {
                            retry_at: time_after(wait),
                        },
                        other => SyncStatus::Failing {
                            reason: describe(&other),
                        },
                    };
                    self.observer.status(status);
                    Some(wait)
                }
            };
            tokio::select! {
                () = stop.notify.notified() => {}
                () = self.wake.notified() => attempt = 0,
                () = sleep(wait) => {}
            }
        }
    }

    /// `/v1/me` if wanted, then every Mailbox at once. Returns the failure
    /// that matters most, if any.
    async fn pass(&self, stop: &Stop) -> Result<(), Failure> {
        let store = self.store().ok_or(Failure::Stopped)?;
        let cx = Context {
            session: Arc::clone(&self.session),
            store,
            observer: Arc::clone(&self.observer),
            stopping: Arc::clone(&stop.stopping),
        };
        if self.me_wanted.swap(false, Ordering::SeqCst)
            && let Err(failure) = self.sync_me(&cx).await
        {
            self.me_wanted.store(true, Ordering::SeqCst);
            return Err(failure);
        }
        let mailboxes = mailbox::read(&cx.store, |s| s.mailboxes()).await?;
        let outcomes = join_all(mailboxes.iter().map(|m| mailbox::sync(&cx, m.id))).await;
        let mut worst = Ok(());
        for (summary, outcome) in mailboxes.iter().zip(outcomes) {
            let Err(failure) = outcome else { continue };
            if failure != Failure::Stopped {
                tracing::warn!(mailbox_id = %summary.id, ?failure, "mailbox sync failed");
            }
            if failure == Failure::NotFound {
                // The Mailbox may be gone: `/v1/me` says.
                self.me_wanted.store(true, Ordering::SeqCst);
            }
            worst = Err(match worst {
                Err(held) => worse(held, failure),
                Ok(()) => failure,
            });
        }
        worst
    }

    /// Fetches `/v1/me`, keeps each Mailbox it lists, and removes any it
    /// doesn't. A new Mailbox has no synced version, so it gets a first sync.
    async fn sync_me(&self, cx: &Context) -> Result<(), Failure> {
        let me = cx.session.me().await?;
        let stored = mailbox::read(&cx.store, |s| s.mailboxes()).await?;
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
        let listed = me.mailboxes;
        let removing = gone.clone();
        mailbox::write(&cx.store, move |w| {
            for summary in &listed {
                w.put_mailbox(summary)?;
            }
            for &mailbox_id in &removing {
                w.remove_mailbox(mailbox_id)?;
            }
            Ok(())
        })
        .await?;
        for mailbox_id in gone {
            tracing::info!(%mailbox_id, "mailbox gone from /v1/me; removed");
        }
        if !gone_views.is_empty() {
            self.observer.views_changed(gone_views);
        }
        Ok(())
    }

    /// Deletes the data directory and tells the app, once. The loop is
    /// stopped by the caller, or is the caller.
    fn finish_sign_out(&self, reason: SignedOutReason) {
        if self.signed_out.swap(true, Ordering::SeqCst) {
            return;
        }
        if let Some(run) = lock(&self.run).take() {
            run.stop.set();
        }
        // The store closes before its files go.
        drop(lock(&self.store).take());
        match std::fs::remove_dir_all(&self.data_dir) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                tracing::error!(error = ?e.kind(), "couldn't delete the data directory");
            }
            _ => {}
        }
        self.observer.signed_out(reason);
    }
}

/// Which failure of several the loop acts on: the one that stops it, then
/// one worth waiting for, then a bug.
fn rank(failure: &Failure) -> u8 {
    match failure {
        Failure::Revoked => 6,
        Failure::Stopped => 5,
        Failure::UpgradeRequired => 4,
        Failure::Offline(_) | Failure::Busy { .. } => 3,
        Failure::NotFound | Failure::Unauthorized | Failure::SignInFailed => 2,
        Failure::Bug(_) | Failure::ChangesExpired => 1,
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

/// A failure as a status reason: what kind it is, nothing more.
fn describe(failure: &Failure) -> String {
    match failure {
        Failure::Busy { status, .. } => format!("status {status}"),
        Failure::Offline(_) => "offline".into(),
        Failure::Unauthorized => "unauthorized".into(),
        Failure::SignInFailed => "sign-in-failed".into(),
        Failure::Revoked => "device-revoked".into(),
        Failure::NotFound => "not-found".into(),
        Failure::ChangesExpired => "changes-expired".into(),
        Failure::UpgradeRequired => "upgrade-required".into(),
        Failure::Stopped => "stopped".into(),
        Failure::Bug(reason) => reason.clone(),
    }
}

/// Waits `wait`, or for ever with no wait.
async fn sleep(wait: Option<Duration>) {
    match wait {
        Some(wait) => tokio::time::sleep(wait).await,
        None => std::future::pending().await,
    }
}
