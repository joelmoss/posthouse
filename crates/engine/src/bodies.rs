//! Message bodies on the device: raw messages downloaded and cached by
//! content hash, prefetched for recent mail, and turned into the sanitised
//! body and parts the app shows (docs/engine.md, "Bodies").

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::ErrorKind;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, Weak};
use std::time::{Duration, SystemTime};

use futures::StreamExt;
use futures::future::{BoxFuture, FutureExt, Shared};
use posthouse_protocol::Attachment;
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use tokio::runtime::Handle;
use tokio::sync::{Semaphore, watch};
use tokio::time::Instant;
use tracing::Dispatch;
use tracing::instrument::WithSubscriber;
use uuid::Uuid;

use crate::downloads::{self, PARTIAL, Quit, TAG, settle, with_suffix};
use crate::engine::{Clock, Ending, EngineError, Jitter, time_after};
use crate::sanitise::{self, Options};
use crate::store::{self, BodySource, Store};
use crate::sync::client::{Failure, Session};
use crate::sync::{backoff, mailbox};
use crate::whole::{Spans, Whole};

/// How far back prefetch reaches, by `received_at`.
const PREFETCH_WINDOW: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// How many downloads prefetch runs at once.
const PREFETCH_AT_ONCE: usize = 2;

/// What the file of a raw message is called that lacks what its attachments hold: its hash, then
/// this.
const SHOWN: &str = ".shown";

/// A Message's body, made safe for the app's web view.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Body {
    /// A whole HTML document (docs/engine.md, "The sanitiser").
    pub html: String,
    /// Whether the body asked for remote content, loaded or not, so the app
    /// can offer to load it.
    pub has_remote_content: bool,
}

/// One MIME part of a Message, decoded, for the web view's
/// `posthouse-part:` scheme.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Part {
    /// Its MIME type, such as `image/png`.
    pub content_type: String,
    /// The `charset` of its Content-Type, in lower case, for a text part.
    pub charset: Option<String>,
    pub bytes: Vec<u8>,
}

/// What holds prefetch back. It goes on once neither does.
#[derive(Clone, Copy, Debug, Default)]
struct Hold {
    /// The loop is backing off, or prefetch hit a failure the loop deals
    /// with: until the loop's next fully synced pass.
    until_synced: bool,
    /// Not before this: a `Retry-After`, or prefetch's own backoff after no
    /// answer. Only time clears it, so a pass that syncs sooner doesn't
    /// (sync spec, section 10).
    until: Option<Instant>,
    /// `until` by the wall clock, which goes on while the Mac sleeps and
    /// tokio's clock doesn't. `woke()` checks it.
    until_wall: Option<SystemTime>,
}

impl Hold {
    fn holds(&self) -> bool {
        self.until_synced || self.until.is_some_and(|until| until > Instant::now())
    }
}

/// A download on its way, which every caller for its hash shares.
type Download = Shared<BoxFuture<'static, Result<Ended, Failure>>>;

/// How much of a raw message is wanted, or held.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Extent {
    Whole,
    /// All that opening its Message shows, which leaves out what its attachments hold if they are
    /// large ([`BodySource::is_large`]).
    Shown,
}

impl BodySource {
    /// What to download of it for this.
    fn to_download(&self, extent: Extent) -> Extent {
        if self.is_large { extent } else { Extent::Whole }
    }
}

/// What the file is called that holds this much of the raw message with this hash.
fn file_name(hash: &str, extent: Extent) -> String {
    match extent {
        Extent::Whole => hash.to_owned(),
        Extent::Shown => format!("{hash}{SHOWN}"),
    }
}

/// How a download ended, unless it failed for a body that is still wanted.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Ended {
    /// Its file is there, and recorded.
    Kept,
    /// No Message refers to it any more, as when the last was deleted meanwhile, so nothing of it
    /// is left. If it failed, that still says what the server has asked for, such as a wait.
    Unwanted(Option<Failure>),
}

/// What runs when a download finds the server ended the sign-in: the
/// engine's sign-out.
pub(crate) type OnSignedOut = Box<dyn Fn(Ending) -> BoxFuture<'static, ()> + Send + Sync>;

pub(crate) struct Bodies {
    /// `<data_dir>/bodies`.
    dir: PathBuf,
    pub(crate) session: Arc<Session>,
    pub(crate) handle: Handle,
    pub(crate) dispatch: Dispatch,
    /// Downloads on their way, by the name of their file.
    in_flight: Mutex<HashMap<String, Download>>,
    /// What prefetch downloads next, newest first.
    queue: Mutex<VecDeque<BodySource>>,
    /// Hashes prefetch won't try again, because the answer won't change:
    /// the server doesn't have it, or its bytes don't match it. `body()`
    /// still tries them.
    given_up: Mutex<HashSet<String>>,
    /// What prefetch waits for before its next download.
    hold: watch::Sender<Hold>,
    /// Prefetch downloads in a row that got no answer, for its backoff.
    unanswered: AtomicU32,
    pub(crate) jitter: Jitter,
    pub(crate) clock: Clock,
    /// Prefetch is on: from the loop's first fully synced pass until it
    /// stops.
    prefetching: AtomicBool,
    /// A prefetch worker is running.
    working: AtomicBool,
    slots: Arc<Semaphore>,
    /// The engine is dropped or signed out: nothing more is written.
    halted: Arc<AtomicBool>,
    /// The folder has been checked for files no Message refers to.
    swept: AtomicBool,
    /// Signs out, once a download finds the server ended the sign-in.
    on_signed_out: OnceLock<OnSignedOut>,
    /// Where the parts lie of the last raw message that was read a piece at a time, and its hash:
    /// each file of an original forwarded is copied by itself.
    spans: Mutex<Option<(String, Arc<Spans>)>>,
}

impl Bodies {
    pub(crate) fn new(
        dir: PathBuf,
        session: Arc<Session>,
        handle: Handle,
        dispatch: Dispatch,
        jitter: Jitter,
        clock: Clock,
    ) -> Bodies {
        Bodies {
            dir,
            session,
            handle,
            dispatch,
            in_flight: Mutex::new(HashMap::new()),
            queue: Mutex::new(VecDeque::new()),
            given_up: Mutex::new(HashSet::new()),
            hold: watch::Sender::new(Hold::default()),
            unanswered: AtomicU32::new(0),
            jitter,
            clock,
            prefetching: AtomicBool::new(false),
            working: AtomicBool::new(false),
            slots: Arc::new(Semaphore::new(PREFETCH_AT_ONCE)),
            halted: Arc::new(AtomicBool::new(false)),
            swept: AtomicBool::new(false),
            on_signed_out: OnceLock::new(),
            spans: Mutex::new(None),
        }
    }

    /// Sets what runs when a download finds the server ended the sign-in.
    pub(crate) fn on_signed_out(&self, on_signed_out: OnSignedOut) {
        let _ = self.on_signed_out.set(on_signed_out);
    }

    pub(crate) fn halted(&self) -> bool {
        self.halted.load(Ordering::SeqCst)
    }

    /// `Stopped` once halted: checked before every file is touched.
    fn check_halted(&self) -> Result<(), Failure> {
        if self.halted() {
            return Err(Failure::Stopped);
        }
        Ok(())
    }

    /// Set once it has halted, for whatever else must stop then.
    pub(crate) fn halting(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.halted)
    }

    fn partial_path(&self, hash: &str) -> PathBuf {
        self.dir.join(format!("{hash}{PARTIAL}"))
    }

    /// Stops for good: the engine is dropped or signing out. Downloads on
    /// their way stop at their next chunk and keep nothing.
    pub(crate) fn halt(&self) {
        self.halted.store(true, Ordering::SeqCst);
        lock(&self.queue).clear();
        // Wakes a waiting worker, which then sees the halt.
        self.hold.send_replace(Hold::default());
    }

    /// The loop stopped: prefetch waits for its next pass.
    pub(crate) fn stop_prefetch(&self) {
        self.prefetching.store(false, Ordering::SeqCst);
        lock(&self.queue).clear();
    }

    /// The loop is backing off: prefetch waits for its next fully synced
    /// pass too.
    pub(crate) fn pause(&self) {
        self.hold.send_modify(|hold| hold.until_synced = true);
    }

    /// Prefetch waits `wait`, or longer if it already waits longer.
    fn hold_for(&self, wait: Duration) {
        self.hold.send_modify(|hold| {
            // Both clocks read under the hold's lock, which `woke()` takes
            // too, so a wake can't fall between reading and holding.
            let until = Instant::now() + wait;
            let until_wall = time_after((self.clock)(), wait);
            // A hold that has ended is replaced, not merged: its wall-clock
            // time may still be ahead, if the clock was set back.
            let held = hold.until.filter(|held| *held > Instant::now());
            let held_wall = held.and(hold.until_wall);
            hold.until = Some(held.map_or(until, |held| held.max(until)));
            hold.until_wall = Some(held_wall.map_or(until_wall, |held| held.max(until_wall)));
        });
    }

    /// The Mac woke from sleep: a hold whose time passed by the wall clock
    /// ends now, and any other ends at that time, never later than it
    /// would have. Changing the hold wakes a waiting worker.
    pub(crate) fn woke(&self) {
        let now = (self.clock)();
        self.hold.send_if_modified(|hold| {
            let (Some(until), Some(until_wall)) = (hold.until, hold.until_wall) else {
                return false;
            };
            match until_wall.duration_since(now) {
                Ok(left) => hold.until = Some(until.min(Instant::now() + left)),
                Err(_) => (hold.until, hold.until_wall) = (None, None),
            }
            hold.until != Some(until)
        });
    }

    /// The Message's body, sanitised, downloading its raw message first if
    /// it isn't cached.
    pub(crate) async fn body(
        self: &Arc<Self>,
        store: Arc<Store>,
        mailbox_id: Uuid,
        message_id: Uuid,
        allow_remote: bool,
    ) -> Result<Body, EngineError> {
        let show = |raw: Vec<u8>| async move {
            tokio::task::spawn_blocking(move || render(message_id, &raw, allow_remote))
                .await
                .map_err(|_| EngineError::bug("rendering a body panicked"))
        };
        let weak = Arc::downgrade(&store);
        let (raw, extent) = self
            .raw(store, mailbox_id, message_id, Extent::Shown)
            .await?;
        let body = show(raw).await?;
        if extent == Extent::Whole {
            return Ok(body);
        }
        let store = weak.upgrade().ok_or(EngineError::SignedOut)?;
        let (_, attachments) = self.source(&store, mailbox_id, message_id).await?;
        if !attachments
            .iter()
            .any(|a| shows_part(&body.html, message_id, &a.part))
        {
            return Ok(body);
        }
        // What the server took for an attachment is a picture in the text, so that needs the whole.
        match self.raw(store, mailbox_id, message_id, Extent::Whole).await {
            Ok((raw, _)) => show(raw).await,
            Err(EngineError::SignedOut) => Err(EngineError::SignedOut),
            // The text can be read without it.
            Err(_) => Ok(body),
        }
    }

    /// One part of the Message, from its cached raw message; `NotFound`
    /// if it isn't cached, since `body()` caches it. Only the Message named
    /// is read, so a `posthouse-part:` URL can't reach another Message's
    /// parts, nor start a download.
    pub(crate) async fn part(
        &self,
        store: &Arc<Store>,
        mailbox_id: Uuid,
        message_id: Uuid,
        part: String,
    ) -> Result<Part, EngineError> {
        let (source, attachments) = self.source(store, mailbox_id, message_id).await?;
        let (raw, extent) = self
            .cached(store, &source.hash, Extent::Shown)
            .await?
            .ok_or(EngineError::NotFound)?;
        // It would be empty.
        if extent == Extent::Shown && attachments.iter().any(|a| a.part == part) {
            return Err(EngineError::NotFound);
        }
        let decoded = tokio::task::spawn_blocking(move || posthouse_mime::decode_part(&raw, &part))
            .await
            .map_err(|_| EngineError::bug("decoding a part panicked"))?
            .ok_or(EngineError::NotFound)?;
        Ok(Part {
            content_type: decoded.content_type,
            charset: decoded.charset,
            bytes: decoded.body,
        })
    }

    /// Where the Message's raw message comes from, and the Message's attachments.
    pub(crate) async fn source(
        &self,
        store: &Arc<Store>,
        mailbox_id: Uuid,
        message_id: Uuid,
    ) -> Result<(BodySource, Vec<Attachment>), EngineError> {
        let attached = mailbox::read(store, move |s| s.attached(mailbox_id, message_id))
            .await?
            .ok_or(EngineError::NotFound)?;
        if !is_hash(&attached.0.hash) {
            return Err(EngineError::bug("a Message's raw hash isn't a SHA-256"));
        }
        Ok(attached)
    }

    /// The Message's raw message, from its file, downloading it first if it
    /// isn't cached. The download goes ahead of any prefetch waiting. The
    /// store isn't held while it downloads, so sign-out can close it.
    pub(crate) async fn raw(
        self: &Arc<Self>,
        store: Arc<Store>,
        mailbox_id: Uuid,
        message_id: Uuid,
        extent: Extent,
    ) -> Result<(Vec<u8>, Extent), EngineError> {
        let mut store = store;
        loop {
            let (source, _) = self.source(&store, mailbox_id, message_id).await?;
            if let Some(raw) = self.cached(&store, &source.hash, extent).await? {
                return Ok(raw);
            }
            lock(&self.queue).retain(|queued| queued.hash != source.hash);
            let hash = source.hash.clone();
            let download = self.download(&store, source, extent);
            let weak = Arc::downgrade(&store);
            drop(store);
            let outcome = download.await;
            if self.halted() {
                return Err(EngineError::SignedOut);
            }
            let ended = outcome?;
            store = weak.upgrade().ok_or(EngineError::SignedOut)?;
            // Gone, or another now, or wanted again only once it had been let go.
            if matches!(ended, Ended::Unwanted(_)) {
                continue;
            }
            let cached = self.cached(&store, &hash, extent).await?;
            return cached.ok_or_else(|| EngineError::bug("a downloaded raw message went missing"));
        }
    }

    /// The Message's raw message without what its attachments hold, and those, downloading it first
    /// if need be. What they hold is never read. The store isn't held while it downloads.
    pub(crate) async fn without_attachments(
        self: &Arc<Self>,
        store: Arc<Store>,
        mailbox_id: Uuid,
        message_id: Uuid,
    ) -> Result<(Vec<u8>, BodySource, Vec<Attachment>), EngineError> {
        let mut store = store;
        let mut was_downloaded = false;
        loop {
            let (source, attachments) = self.source(&store, mailbox_id, message_id).await?;
            if let Some(whole) = self.whole(&store, &source.hash).await? {
                let listed = attachments.clone();
                let read = move |whole: &Whole, spans: &Spans| whole.without(&listed, spans);
                match self.read_whole(&store, &source.hash, whole, read).await? {
                    Some(raw) => return Ok((raw, source, attachments)),
                    None => continue,
                }
            }
            if let Some((raw, _)) = self.cached(&store, &source.hash, Extent::Shown).await? {
                return Ok((raw, source, attachments));
            }
            if std::mem::replace(&mut was_downloaded, true) {
                return Err(EngineError::bug("a downloaded raw message went missing"));
            }
            lock(&self.queue).retain(|queued| queued.hash != source.hash);
            let download = self.download(&store, source, Extent::Shown);
            let weak = Arc::downgrade(&store);
            drop(store);
            let outcome = download.await;
            if self.halted() {
                return Err(EngineError::SignedOut);
            }
            // Gone, or another now, or wanted again only once it had been let go.
            was_downloaded = !matches!(outcome?, Ended::Unwanted(_));
            store = weak.upgrade().ok_or(EngineError::SignedOut)?;
        }
    }

    /// The raw message with this hash, if all of it is here, to be read a piece at a time.
    pub(crate) async fn whole(
        &self,
        store: &Arc<Store>,
        hash: &str,
    ) -> Result<Option<Whole>, EngineError> {
        let wanted = hash.to_owned();
        let (draft, is_whole) = mailbox::read(store, move |s| {
            Ok((s.raw_source(&wanted)?, s.has_whole_body(&wanted)?))
        })
        .await?;
        if let Some(raw) = draft {
            return Ok(Some(Whole::Draft(raw)));
        }
        if is_whole != Some(true) {
            return Ok(None);
        }
        let path = self.dir.join(file_name(hash, Extent::Whole));
        let opened = tokio::task::spawn_blocking(move || Whole::at(&path)).await;
        let opened = opened.map_err(|_| EngineError::bug("opening a message panicked"))?;
        opened.map_err(|e| {
            if self.halted() {
                return EngineError::SignedOut;
            }
            downloads::io_failure(&e).into()
        })
    }

    /// Reads a raw message that is here whole, away from the runtime's own threads, given where its
    /// parts lie. `None` if it has gone meanwhile, as that of a draft does once the server has it,
    /// and then it is to be looked for again.
    pub(crate) async fn read_whole<T: Send + 'static>(
        self: &Arc<Self>,
        store: &Arc<Store>,
        hash: &str,
        whole: Whole,
        read: impl FnOnce(&Whole, &Spans) -> std::io::Result<T> + Send + 'static,
    ) -> Result<Option<T>, EngineError> {
        let (bodies, store, hash) = (Arc::clone(self), Arc::clone(store), hash.to_owned());
        let work = move || {
            let read = bodies
                .spans_of(&hash, &whole)
                .and_then(|spans| read(&whole, &spans));
            match read {
                Ok(read) => Ok(Some(read)),
                Err(_)
                    if matches!(whole, Whole::Draft(_)) && store.raw_source(&hash)?.is_none() =>
                {
                    Ok(None)
                }
                Err(error) => Err(EngineError::from(downloads::io_failure(&error))),
            }
        };
        let done = tokio::task::spawn_blocking(work).await;
        done.map_err(|_| EngineError::bug("reading a message panicked"))?
    }

    fn spans_of(&self, hash: &str, whole: &Whole) -> std::io::Result<Arc<Spans>> {
        if let Some((of, spans)) = &*lock(&self.spans)
            && of == hash
        {
            return Ok(Arc::clone(spans));
        }
        let spans = Arc::new(whole.spans()?);
        *lock(&self.spans) = Some((hash.to_owned(), Arc::clone(&spans)));
        Ok(spans)
    }

    /// The raw message's bytes, if it is a draft built here, or the store says it is cached and its
    /// file is there. With [`Extent::Shown`], what is cached may lack what its attachments hold,
    /// and then what this returns says so.
    pub(crate) async fn cached(
        &self,
        store: &Arc<Store>,
        hash: &str,
        extent: Extent,
    ) -> Result<Option<(Vec<u8>, Extent)>, EngineError> {
        let wanted = hash.to_owned();
        if let Some(raw) = mailbox::read(store, move |s| s.draft_raw(&wanted)).await? {
            return Ok(Some((raw, Extent::Whole)));
        }
        let wanted = hash.to_owned();
        let is_whole = mailbox::read(store, move |s| s.has_whole_body(&wanted)).await?;
        for held in [Extent::Whole, Extent::Shown] {
            // The whole may be listed and have gone. Then what shows was downloaded in its place.
            let may_be_here = match held {
                Extent::Whole => is_whole == Some(true),
                Extent::Shown => is_whole.is_some() && extent == Extent::Shown,
            };
            if !may_be_here {
                continue;
            }
            match tokio::fs::read(self.dir.join(file_name(hash, held))).await {
                Ok(raw) => return Ok(Some((raw, held))),
                // Deleted under it: download it again.
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                Err(e) if self.halted() => {
                    tracing::debug!(error = ?e.kind(), "body read after halting");
                    return Err(EngineError::SignedOut);
                }
                Err(e) => {
                    return Err(EngineError::bug(format!(
                        "couldn't read a raw message ({:?})",
                        e.kind()
                    )));
                }
            }
        }
        Ok(None)
    }

    /// Whether [`Bodies::cached`] would find the whole of it, without reading it.
    pub(crate) fn is_here_whole(&self, store: &Store, hash: &str) -> store::Result<bool> {
        if store.raw_source(hash)?.is_some() {
            return Ok(true);
        }
        Ok(store.has_whole_body(hash)? == Some(true) && self.dir.join(hash).exists())
    }

    /// Downloads the raw message, or joins its download if one is on its
    /// way. The download runs as its own task, so it finishes even if its
    /// callers stop waiting. It holds the store only to record the file. A
    /// revoked Device signs out before the download ends.
    fn download(
        self: &Arc<Self>,
        store: &Arc<Store>,
        source: BodySource,
        extent: Extent,
    ) -> Download {
        let extent = source.to_download(extent);
        let name = file_name(&source.hash, extent);
        let mut in_flight = lock(&self.in_flight);
        if let Some(download) = in_flight.get(&name) {
            return download.clone();
        }
        let bodies = Arc::clone(self);
        let store = Arc::downgrade(store);
        let own_name = name.clone();
        // The task removes itself once done. It can't before it is added:
        // it needs the lock this holds.
        let task = async move {
            let mut outcome = bodies.fetch_while_wanted(&store, &source, extent).await;
            if extent == Extent::Shown
                && outcome == Err(Failure::NotFound)
                && let Some(open) = store.upgrade()
            {
                // A server that can't leave them out yet. If the message has gone, this says so.
                let whole = bodies.download(&open, source, Extent::Whole);
                drop(open);
                outcome = whole.await;
            }
            lock(&bodies.in_flight).remove(&name);
            if let Err(failure) = &outcome {
                bodies.end_sign_in(failure).await;
            }
            outcome
        };
        let task = self
            .handle
            .spawn(task.with_subscriber(self.dispatch.clone()));
        let download = async move {
            task.await
                .unwrap_or_else(|_| Err(Failure::Bug("a download panicked".into())))
        }
        .boxed()
        .shared();
        in_flight.insert(own_name, download.clone());
        download
    }

    /// Signs out, if this failure of a download says that the server ended the sign-in.
    pub(crate) async fn end_sign_in(&self, failure: &Failure) {
        if let Some(reason) = failure.signs_out()
            && let Some(on_signed_out) = self.on_signed_out.get()
        {
            on_signed_out(reason).await;
        }
    }

    /// Downloads the raw message, and keeps it if a Message still refers to it once that has ended,
    /// however it ended. If one refers to it again by the time it has been let go, it starts again.
    async fn fetch_while_wanted(
        &self,
        store: &Weak<Store>,
        source: &BodySource,
        extent: Extent,
    ) -> Result<Ended, Failure> {
        loop {
            let outcome = match extent {
                Extent::Whole => self.fetch(source).await,
                Extent::Shown => self.fetch_shown(source).await,
            };
            if let Err(failure) = &outcome
                && failure.signs_out().is_some()
            {
                return outcome.map(|()| Ended::Kept);
            }
            if self
                .keep(store, &source.hash, extent, outcome.is_ok())
                .await?
            {
                return outcome.map(|()| Ended::Kept);
            }
            let store = store.upgrade().ok_or(Failure::Stopped)?;
            let hash = source.hash.clone();
            if !mailbox::read(&store, move |s| s.refers_to_body(&hash)).await? {
                return Ok(Ended::Unwanted(outcome.err()));
            }
        }
    }

    /// Downloads the raw message without what its attachments hold.
    async fn fetch_shown(&self, source: &BodySource) -> Result<(), Failure> {
        let BodySource {
            mailbox_id, hash, ..
        } = source;
        let download = downloads::Download {
            session: &self.session,
            path: format!("/v1/mailboxes/{mailbox_id}/raw/{hash}/body"),
            file: self.dir.join(file_name(hash, Extent::Shown)),
            quit: Quit::when_halted(Arc::clone(&self.halted)),
        };
        download.run(|_, _| {}).await
    }

    /// Downloads the raw message to its partial file, checking its hash as
    /// it writes, and renames it once the hash matches. A partial file left
    /// by a download cut off is resumed with `Range`. Bytes that don't match
    /// the hash are deleted. Once halted, it touches no file: a new engine
    /// may be writing the same ones.
    async fn fetch(&self, source: &BodySource) -> Result<(), Failure> {
        let hash = &source.hash;
        let path = self.dir.join(hash);
        let partial = self.partial_path(hash);
        if tokio::fs::try_exists(&path).await.unwrap_or(false) {
            // Renamed, so checked, but not yet recorded.
            return Ok(());
        }

        let mut hasher = Sha256::new();
        let mut have = match tokio::fs::read(&partial).await {
            Ok(bytes) => {
                hasher.update(&bytes);
                bytes.len() as u64
            }
            Err(e) if e.kind() == ErrorKind::NotFound => 0,
            Err(e) => return Err(self.io_failure(e)),
        };
        let size = u64::try_from(source.size).unwrap_or(0);
        if have > 0 && have >= size {
            // All there: it was cut off between its last byte and its rename.
            if hex(&hasher.clone().finalize()) == *hash {
                return self.finish(hash).await;
            }
            self.remove(&partial).await?;
            hasher = Sha256::new();
            have = 0;
        }

        let answer = self.session.raw(source.mailbox_id, hash, have).await;
        // The answer may come long after a halt.
        self.check_halted()?;
        let answer = match answer {
            Ok(answer) => answer,
            Err(failure @ Failure::Bug(_)) if have > 0 => {
                // Such as a `416`: the partial file can't be resumed.
                self.remove(&partial).await?;
                return Err(failure);
            }
            Err(failure) => return Err(failure),
        };
        let resumed = answer.status == 206
            && answer
                .header("content-range")
                .is_some_and(|range| range.trim().starts_with(&format!("bytes {have}-")));
        self.check_halted()?;
        let mut file = match answer.status {
            206 if resumed => tokio::fs::OpenOptions::new()
                .append(true)
                .open(&partial)
                .await
                .map_err(|e| self.io_failure(e))?,
            200 => {
                hasher = Sha256::new();
                tokio::fs::File::create(&partial)
                    .await
                    .map_err(|e| self.io_failure(e))?
            }
            status => {
                // A range that isn't the one asked for: start again next time.
                self.remove(&partial).await?;
                return Err(Failure::Bug(format!("a raw download answered {status}")));
            }
        };

        let mut body = answer.body;
        while let Some(chunk) = body.next().await {
            if self.halted() {
                return Err(Failure::Stopped);
            }
            let chunk = match chunk {
                Ok(chunk) => chunk,
                Err(e) => {
                    // Cut off: what arrived stays, for `Range` to resume.
                    let _ = file.flush().await;
                    return Err(Failure::Offline(e.0));
                }
            };
            hasher.update(&chunk);
            file.write_all(&chunk)
                .await
                .map_err(|e| self.io_failure(e))?;
        }
        self.check_halted()?;
        settle(file).await.map_err(|e| self.io_failure(e))?;

        if hex(&hasher.finalize()) != *hash {
            self.remove(&partial).await?;
            tracing::warn!(mailbox_id = %source.mailbox_id, "a raw message didn't match its hash");
            if resumed && have > 0 {
                // The partial file may have been the bad part: start again
                // from zero.
                return Err(Failure::Bug(
                    "a resumed raw message didn't match its hash".into(),
                ));
            }
            return Err(Failure::HashMismatch);
        }
        self.finish(hash).await
    }

    /// Renames a checked partial file to its hash.
    async fn finish(&self, hash: &str) -> Result<(), Failure> {
        self.check_halted()?;
        tokio::fs::rename(self.partial_path(hash), self.dir.join(hash))
            .await
            .map_err(|e| self.io_failure(e))
    }

    /// Records the hash as cached, if its file `is_complete`, and says whether
    /// a Message refers to it. If none does, it deletes the file and the
    /// partial one, and records nothing: no pass may come for a long time, and
    /// mail that has been deleted mustn't stay. Both are in one write, so no
    /// Message can come to refer to it in between. Once halted, which is
    /// checked again in the write itself, it does nothing.
    async fn keep(
        &self,
        store: &Weak<Store>,
        hash: &str,
        extent: Extent,
        is_complete: bool,
    ) -> Result<bool, Failure> {
        self.check_halted()?;
        let store = store.upgrade().ok_or(Failure::Stopped)?;
        let halted = Arc::clone(&self.halted);
        let file = self.dir.join(file_name(hash, extent));
        let files = [PARTIAL, TAG].map(|suffix| with_suffix(&file, suffix));
        // The whole has all of it.
        let shown = self.dir.join(file_name(hash, Extent::Shown));
        let hash = hash.to_owned();
        let kept = tokio::task::spawn_blocking(move || {
            store.write(move |w| {
                if halted.load(Ordering::SeqCst) {
                    return Ok(None);
                }
                if w.refers_to_body(&hash)? {
                    if is_complete {
                        w.put_body(&hash, extent == Extent::Whole)?;
                    }
                    if is_complete && extent == Extent::Whole {
                        let _ = std::fs::remove_file(shown);
                    }
                    return Ok(Some(true));
                }
                for file in files.iter().chain([&file]) {
                    if let Err(e) = std::fs::remove_file(file)
                        && e.kind() != ErrorKind::NotFound
                    {
                        tracing::warn!(error = ?e.kind(), "couldn't delete a body's file");
                    }
                }
                Ok(Some(false))
            })
        })
        .await
        .map_err(|_| Failure::Bug("the store's write panicked".into()))?
        .map_err(|e| Failure::Bug(format!("store: {e}")))?;
        kept.ok_or(Failure::Stopped)
    }

    /// Deletes a file, if it is there; once halted, it touches nothing.
    async fn remove(&self, path: &std::path::Path) -> Result<(), Failure> {
        self.check_halted()?;
        if let Err(e) = tokio::fs::remove_file(path).await
            && e.kind() != ErrorKind::NotFound
        {
            tracing::warn!(error = ?e.kind(), "couldn't delete a body's file");
        }
        Ok(())
    }

    /// A file call that failed: once halted, its folder may be gone.
    fn io_failure(&self, error: std::io::Error) -> Failure {
        if self.halted() {
            return Failure::Stopped;
        }
        downloads::io_failure(&error)
    }

    /// After a pass in which every Mailbox synced: deletes files no Message
    /// refers to, then queues the recent bodies not yet cached, and lets
    /// prefetch go on, once any `Retry-After` or backoff of its own is
    /// over.
    pub(crate) async fn synced(self: &Arc<Self>, store: &Arc<Store>) {
        if self.halted() {
            return;
        }
        if let Err(failure) = self.collect_garbage(store).await {
            tracing::warn!(?failure, "couldn't delete unused bodies");
        }
        if let Err(failure) = self.refill(store).await {
            tracing::warn!(?failure, "couldn't queue bodies to prefetch");
        }
        self.hold.send_modify(|hold| hold.until_synced = false);
    }

    /// Deletes each cached raw message no Message refers to, after a Resync
    /// or a Mailbox's removal, and each partial file no Message refers to,
    /// such as one cut off whose Message was then deleted. The first time,
    /// it checks every file in the folder, for those a crash or an older
    /// store left. A partial file a download is writing is never deleted.
    async fn collect_garbage(&self, store: &Arc<Store>) -> Result<(), Failure> {
        let writing = Arc::clone(store);
        let removed =
            tokio::task::spawn_blocking(move || writing.write(|w| w.remove_unreferenced_bodies()))
                .await
                .map_err(|_| Failure::Bug("the store's write panicked".into()))?
                .map_err(|e| Failure::Bug(format!("store: {e}")))?;
        let mut outcome = Ok(());
        for hash in removed {
            outcome = outcome.and(self.delete_files(&hash).await);
        }
        let everything = !self.swept.swap(true, Ordering::SeqCst);
        match outcome.and(self.sweep(store, everything).await) {
            // Halted part-way: nothing to report.
            Err(Failure::Stopped) => Ok(()),
            outcome => outcome,
        }
    }

    /// Checks the partial files in the folder, or with `everything` every
    /// file: one no Message refers to is deleted, and a complete one the
    /// store doesn't list is recorded.
    async fn sweep(&self, store: &Arc<Store>, everything: bool) -> Result<(), Failure> {
        let mut entries = match tokio::fs::read_dir(&self.dir).await {
            Ok(entries) => entries,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(self.io_failure(e)),
        };
        while let Ok(Some(entry)) = entries.next_entry().await {
            let name = entry.file_name().to_string_lossy().into_owned();
            let suffix = name
                .strip_suffix(PARTIAL)
                .or_else(|| name.strip_suffix(TAG));
            let (own, complete) = (suffix.unwrap_or(&name), suffix.is_none());
            let (hash, extent) = match own.strip_suffix(SHOWN) {
                Some(hash) => (hash.to_owned(), Extent::Shown),
                None => (own.to_owned(), Extent::Whole),
            };
            if (complete && !everything)
                || !is_hash(&hash)
                || lock(&self.in_flight).contains_key(own)
            {
                continue;
            }
            let wanted = hash.clone();
            self.check_halted()?;
            if !mailbox::read(store, move |s| s.refers_to_body(&wanted)).await? {
                self.remove(&entry.path()).await?;
            } else if complete {
                self.keep(&Arc::downgrade(store), &hash, extent, true)
                    .await?;
            }
        }
        Ok(())
    }

    /// Deletes a hash's files, and its partial ones unless a download is
    /// writing them.
    async fn delete_files(&self, hash: &str) -> Result<(), Failure> {
        for name in [Extent::Whole, Extent::Shown].map(|extent| file_name(hash, extent)) {
            let file = self.dir.join(&name);
            self.remove(&file).await?;
            if !lock(&self.in_flight).contains_key(&name) {
                self.remove(&with_suffix(&file, PARTIAL)).await?;
                self.remove(&with_suffix(&file, TAG)).await?;
            }
        }
        Ok(())
    }

    /// Queues the bodies of Messages received in the window, newest first,
    /// and starts prefetch if it isn't running.
    async fn refill(self: &Arc<Self>, store: &Arc<Store>) -> Result<(), Failure> {
        let since = SystemTime::now()
            .checked_sub(PREFETCH_WINDOW)
            .unwrap_or(SystemTime::UNIX_EPOCH);
        let since = humantime::format_rfc3339_seconds(since).to_string();
        let wanted = mailbox::read(store, move |s| s.bodies_wanted(&since)).await?;
        {
            let given_up = lock(&self.given_up);
            let in_flight = lock(&self.in_flight);
            let mut queue = lock(&self.queue);
            queue.clear();
            queue.extend(wanted.into_iter().filter(|source| {
                is_hash(&source.hash)
                    && !given_up.contains(&source.hash)
                    && !in_flight
                        .contains_key(&file_name(&source.hash, source.to_download(Extent::Shown)))
            }));
        }
        self.prefetching.store(true, Ordering::SeqCst);
        self.start_worker(&Arc::downgrade(store));
        Ok(())
    }

    /// Starts a prefetch worker, unless one is running. It holds the store
    /// weakly, so a sign-out can close it while prefetch waits.
    fn start_worker(self: &Arc<Self>, store: &Weak<Store>) {
        if !self.working.swap(true, Ordering::SeqCst) {
            let bodies = Arc::clone(self);
            let store = Weak::clone(store);
            self.handle.spawn(
                bodies
                    .prefetch(store)
                    .with_subscriber(self.dispatch.clone()),
            );
        }
    }

    /// Downloads the queue, two at a time, waiting while held. Ends when
    /// the queue is empty.
    async fn prefetch(self: Arc<Self>, store: Weak<Store>) {
        loop {
            while let Some(source) = self.next_queued().await {
                let (source, permit) = source;
                let Some(open) = store.upgrade() else {
                    // The store is closed: signed out, or the engine dropped.
                    self.working.store(false, Ordering::SeqCst);
                    return;
                };
                let download = self.download(&open, source.clone(), Extent::Shown);
                drop(open);
                let bodies = Arc::clone(&self);
                let store = Weak::clone(&store);
                let task = async move {
                    let outcome = download.await;
                    // Set any hold the outcome calls for before freeing the
                    // slot, so the next download can't start inside a
                    // Retry-After.
                    bodies.prefetched(&store, source, outcome);
                    drop(permit);
                };
                self.handle
                    .spawn(task.with_subscriber(self.dispatch.clone()));
            }
            self.working.store(false, Ordering::SeqCst);
            // A refill between the last look and the flag going down.
            let more = !self.halted() && !lock(&self.queue).is_empty();
            if !more || self.working.swap(true, Ordering::SeqCst) {
                return;
            }
        }
    }

    /// The next body to prefetch, with a slot to download it in, once
    /// nothing holds prefetch back; `None` once the queue is empty or
    /// prefetch has halted.
    async fn next_queued(&self) -> Option<(BodySource, tokio::sync::OwnedSemaphorePermit)> {
        let mut hold = self.hold.subscribe();
        loop {
            if self.halted() || lock(&self.queue).is_empty() {
                return None;
            }
            let held = *hold.borrow_and_update();
            if held.until_synced {
                hold.changed().await.ok()?;
                continue;
            }
            if let Some(until) = held.until.filter(|until| *until > Instant::now()) {
                tokio::select! {
                    () = tokio::time::sleep_until(until) => {}
                    changed = hold.changed() => changed.ok()?,
                }
                continue;
            }
            let permit = Arc::clone(&self.slots).acquire_owned().await.ok()?;
            // The wait for a slot may have been long.
            if hold.borrow().holds() || self.halted() {
                continue;
            }
            let source = lock(&self.queue).pop_front()?;
            return Some((source, permit));
        }
    }

    /// What prefetch does once a download ends.
    ///
    /// - No answer, or a busy server: the body goes back in the queue, and
    ///   prefetch waits for `Retry-After`, or backs off (1 second, doubling
    ///   up to 5 minutes), then goes on by itself.
    /// - A failure the loop deals with, such as a revoked Device: the body
    ///   goes back in the queue, and prefetch waits for the loop's next
    ///   fully synced pass.
    /// - An answer that won't change (`404`, bytes that don't match the
    ///   hash): prefetch gives the body up.
    /// - Any other, such as a resume the server refused or a full disk:
    ///   the next pass queues the body again, and it downloads from the
    ///   start.
    fn prefetched(
        self: &Arc<Self>,
        store: &Weak<Store>,
        source: BodySource,
        outcome: Result<Ended, Failure>,
    ) {
        let (outcome, is_wanted) = match outcome {
            Ok(Ended::Unwanted(Some(failure))) => (Err(failure), false),
            Ok(_) => (Ok(()), true),
            Err(failure) => (Err(failure), true),
        };
        match outcome {
            Ok(()) => self.unanswered.store(0, Ordering::SeqCst),
            Err(Failure::Stopped) => {}
            Err(failure @ (Failure::Offline(_) | Failure::Busy { .. })) => {
                let wait = match failure {
                    Failure::Busy {
                        retry_after: Some(wait),
                        ..
                    } => wait,
                    _ => backoff(
                        self.unanswered.fetch_add(1, Ordering::SeqCst),
                        (self.jitter)(),
                    ),
                };
                tracing::debug!(?failure, wait_secs = wait.as_secs(), "prefetch waits");
                self.hold_for(wait);
                if is_wanted {
                    self.requeue(store, source);
                }
            }
            Err(
                Failure::Unauthorized
                | Failure::Revoked
                | Failure::SignInAgain
                | Failure::UpgradeRequired,
            ) => {
                self.pause();
                if is_wanted {
                    self.requeue(store, source);
                }
            }
            Err(failure @ (Failure::NotFound | Failure::HashMismatch)) => {
                tracing::debug!(mailbox_id = %source.mailbox_id, ?failure, "prefetch gave up on a body");
                if is_wanted {
                    lock(&self.given_up).insert(source.hash);
                }
            }
            Err(
                failure @ (Failure::Bug(_)
                | Failure::SignInFailed
                | Failure::ChangesExpired
                | Failure::DiskFull
                | Failure::TooOld
                | Failure::TooLarge(_)),
            ) => {
                tracing::debug!(mailbox_id = %source.mailbox_id, ?failure, "prefetch tries a body again next pass");
            }
        }
    }

    /// Puts a body back at the front of the queue, and makes sure a worker
    /// is there to wait for it, unless prefetch has stopped.
    fn requeue(self: &Arc<Self>, store: &Weak<Store>, source: BodySource) {
        if self.halted() || !self.prefetching.load(Ordering::SeqCst) {
            return;
        }
        lock(&self.queue).push_front(source);
        self.start_worker(store);
    }
}

/// The body to show, sanitised: the HTML if there is any, else the text.
fn render(message_id: Uuid, raw: &[u8], allow_remote: bool) -> Body {
    let shown = posthouse_mime::body(raw);
    let sanitised = match shown.text {
        posthouse_mime::BodyText::Html(html) => sanitise::sanitise_html(
            &html,
            &Options {
                message_id,
                content_ids: shown.content_ids.into_iter().collect(),
                allow_remote,
                for_quote: false,
            },
        ),
        posthouse_mime::BodyText::Text(text) => sanitise::sanitise_text(&text),
    };
    Body {
        html: sanitised.html,
        has_remote_content: sanitised.has_remote_content,
    }
}

/// Whether the HTML shows this part of the Message, as the sanitiser writes what a `cid:` named.
fn shows_part(html: &str, message_id: Uuid, part: &str) -> bool {
    let url = format!("{}://{message_id}/{part}", sanitise::PART_SCHEME);
    html.match_indices(&url).any(|(at, _)| {
        let next = html[at + url.len()..].chars().next();
        !next.is_some_and(|next| next == '.' || next.is_ascii_digit())
    })
}

/// Whether `text` is a hash as the sync API writes it: 64 lowercase hex
/// characters. Only such a name is joined to the folder's path.
pub(crate) fn is_hash(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// A digest as the sync API writes hashes.
fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_64_lowercase_hex_characters_are_a_hash() {
        assert!(is_hash(&"0a".repeat(32)));
        assert!(!is_hash(&"0A".repeat(32)));
        assert!(!is_hash(&"0a".repeat(31)));
        assert!(!is_hash(&format!("../{}", "a".repeat(61))));
    }

    /// A write tokio buffered, then failed: `sync_all` alone says nothing.
    #[tokio::test]
    async fn settling_a_file_reports_a_buffered_write_that_failed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("read-only");
        std::fs::write(&path, b"").unwrap();
        let open = || tokio::fs::File::open(&path);

        let mut unsettled = open().await.unwrap();
        unsettled.write_all(b"lost").await.unwrap();
        assert!(unsettled.sync_all().await.is_ok());

        let mut file = open().await.unwrap();
        file.write_all(b"lost").await.unwrap();
        assert!(settle(file).await.is_err());
    }
}
