//! What the attachments of Messages hold: each downloaded by itself once the person asks for it, and
//! handed over as a copy (docs/engine.md, "Attachments of a Message").
//!
//! Nothing here logs what an attachment is called, or where the app wants it.

use std::collections::HashMap;
use std::fs::File;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::{Duration, SystemTime};

use futures::future::{BoxFuture, FutureExt, Shared};
use tokio::sync::watch;
use tracing::instrument::WithSubscriber;
use uuid::Uuid;

use crate::bodies::{Bodies, is_hash};
use crate::downloads::{self, PARTIAL, Quit, TAG, io_failure, with_suffix};
use crate::engine::{EngineError, Observer};
use crate::store::{self, Store};
use crate::sync::client::Failure;
use crate::sync::{backoff, mailbox};
use crate::whole::{Spans, Whole};

/// The folder, inside the data directory, that they are kept in.
pub const ATTACHMENTS_DIR: &str = "downloads";

/// The most that is kept of them, in bytes. What was used longest ago goes first.
pub const ATTACHMENTS_KEPT: u64 = 500 * 1000 * 1000;

/// How many tries in a row may get no further before a download that had begun gives up. The waits
/// between them come to about half a minute.
const TRIES: u32 = 5;

/// The longest `Retry-After` that is waited for. The person is waiting too, and can try again.
const LONGEST_WAIT: Duration = Duration::from_secs(60);

/// One attachment of a Message.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct AttachmentId {
    pub mailbox_id: Uuid,
    pub message_id: Uuid,
    /// The Message's `raw`, whose parts the next is one of.
    pub raw: String,
    /// Which of the Message's attachments it is.
    pub part: String,
}

/// A download that somebody waits for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttachmentDownload {
    pub id: AttachmentId,
    /// How many bytes of it are here.
    pub received: u64,
    pub total: u64,
    /// The connection was lost, and it goes on by itself in a moment.
    pub is_waiting: bool,
}

/// How far what a reply or a forward waits for has got, before it can begin.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BeginningDownload {
    /// What the app calls the draft that is about to begin.
    pub id: Uuid,
    /// How many bytes of the original's files are here, of those that come along.
    pub received: u64,
    pub total: u64,
    /// The connection was lost, and it goes on by itself in a moment.
    pub is_waiting: bool,
}

/// Where a copy goes. Whatever writes there has this until it is done, though nobody waits for it
/// any more. So one that deletes its file as it is dropped does that after the last write.
pub(crate) type Target = Arc<dyn AsRef<Path> + Send + Sync>;

/// A download on its way, which everyone who asks for it shares.
type Task = Shared<BoxFuture<'static, Result<(), Failure>>>;

struct Getting {
    task: Task,
    /// Set once nobody wants it any more.
    cancel: watch::Sender<bool>,
    askers: HashMap<AttachmentId, watch::Sender<bool>>,
    /// Held by each reply or forward that waits for it as well.
    beginnings: Arc<()>,
    /// One of those has had some of what it waits for, so a lost connection is waited for.
    goes_on: Arc<AtomicBool>,
    received: u64,
    /// The `received` that the app last heard of.
    told: u64,
    total: u64,
    is_waiting: bool,
}

impl Getting {
    /// Stops it if nobody waits for it any more.
    fn stop_if_unwanted(&self) {
        if self.askers.is_empty() && Arc::strong_count(&self.beginnings) == 1 {
            self.cancel.send_replace(true);
        }
    }
}

/// What a reply or a forward about to begin waits for.
struct Awaited {
    cancel: watch::Sender<bool>,
    /// How large all of it is, and how much of that has come, but for the one on its way.
    total: u64,
    received: u64,
    /// The name of the file on its way.
    now: Option<String>,
    /// The most that the app has been told has come. What the last file had is counted in neither of
    /// those for a moment as it is copied.
    told: u64,
}

#[derive(Default)]
struct State {
    /// The replies and forwards about to begin, by what the app calls each.
    awaited: HashMap<Uuid, Awaited>,
    /// Downloads on their way, by the name of their file.
    getting: HashMap<String, Getting>,
    /// How many callers each file is in use by, so that it isn't deleted to make room.
    using: HashMap<String, usize>,
}

impl State {
    fn is_in_use(&self, name: &str) -> bool {
        self.using.contains_key(name) || self.getting.contains_key(name)
    }
}

pub(crate) struct Attachments {
    /// `<data_dir>/downloads`.
    dir: PathBuf,
    /// What downloads the messages they are in.
    bodies: Arc<Bodies>,
    observer: Arc<dyn Observer>,
    /// The most that is kept, in bytes.
    limit: u64,
    state: Mutex<State>,
    /// Ends the waits between tries.
    retry: watch::Sender<()>,
}

/// Holds a file against being deleted to make room.
struct InUse<'a> {
    attachments: &'a Attachments,
    name: String,
}

impl Drop for InUse<'_> {
    fn drop(&mut self) {
        let mut state = self.attachments.state();
        if let Some(users) = state.using.get_mut(&self.name) {
            *users -= 1;
            if *users == 0 {
                state.using.remove(&self.name);
            }
        }
    }
}

/// A reply or a forward about to begin, for as long as it waits for the original.
pub(crate) struct Beginning {
    attachments: Arc<Attachments>,
    id: Uuid,
    cancelled: watch::Receiver<bool>,
    /// Some of what it waits for has come from the server, so a lost connection is waited for.
    has_downloaded: AtomicBool,
}

impl Beginning {
    /// Returns once the person has given up on it.
    pub(crate) async fn cancelled(&self) {
        is_set(self.cancelled.clone()).await;
    }

    /// Says how large all is that it waits for.
    pub(crate) fn needs(&self, total: u64) {
        self.edit(|awaited| awaited.total = total);
    }

    /// Copies what one attachment of the original holds to `to`, as [`Attachments::copy`] does.
    /// Nobody else's cancelling stops it, and dropping it stops the download if nobody else waits.
    pub(crate) async fn copy(
        &self,
        store: Arc<Store>,
        id: AttachmentId,
        size: u64,
        to: Target,
    ) -> Result<(), EngineError> {
        self.edit(|awaited| awaited.now = file_name(&id.raw, &id.part));
        self.attachments
            .copy_for(store, id, to, Some(&self.has_downloaded))
            .await?;
        self.edit(|awaited| {
            awaited.now = None;
            awaited.received += size;
        });
        Ok(())
    }

    fn edit(&self, change: impl FnOnce(&mut Awaited)) {
        if let Some(awaited) = self.attachments.state().awaited.get_mut(&self.id) {
            change(awaited);
        }
        self.attachments.observer.downloads_changed();
    }
}

impl Drop for Beginning {
    fn drop(&mut self) {
        self.attachments.state().awaited.remove(&self.id);
        self.attachments.observer.downloads_changed();
    }
}

/// Has a download go on for a reply or a forward that waits for it.
struct Waiting {
    attachments: Arc<Attachments>,
    name: String,
    beginnings: Option<Arc<()>>,
}

impl Drop for Waiting {
    fn drop(&mut self) {
        let state = self.attachments.state();
        let Some(own) = self.beginnings.take() else {
            return;
        };
        // Another by that name may have begun since.
        let getting = state.getting.get(&self.name);
        let getting = getting.filter(|getting| Arc::ptr_eq(&getting.beginnings, &own));
        drop(own);
        if let Some(getting) = getting {
            getting.stop_if_unwanted();
        }
    }
}

/// How far the tries at one download have got.
#[derive(Default)]
struct Reached {
    now: Option<u64>,
    furthest: Option<u64>,
    /// Some of it has come since it was asked for.
    has_begun: bool,
}

impl Reached {
    fn note(&mut self, received: u64) {
        self.has_begun |= self.now.is_some_and(|now| received > now);
        self.now = Some(received);
    }

    /// Whether the try that has just ended got further than any before it.
    fn got_further(&mut self) -> bool {
        let further = self.now > self.furthest;
        self.furthest = self.furthest.max(self.now);
        further
    }
}

/// How a wait for a download ended.
enum Waited {
    Ended(Result<(), Failure>),
    /// Whoever asked has cancelled it.
    Cancelled,
}

impl Attachments {
    pub(crate) fn new(
        dir: PathBuf,
        bodies: Arc<Bodies>,
        observer: Arc<dyn Observer>,
        limit: u64,
    ) -> Attachments {
        Attachments {
            dir,
            bodies,
            observer,
            limit,
            state: Mutex::default(),
            retry: watch::Sender::new(()),
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn halted(&self) -> bool {
        self.bodies.halted()
    }

    /// Copies what the attachment holds to `to`, where there must be nothing yet, downloading it
    /// first if it isn't here. Fails with `Cancelled` once [`Attachments::cancel`] is called for it.
    pub(crate) async fn copy(
        self: &Arc<Self>,
        store: Arc<Store>,
        id: AttachmentId,
        to: PathBuf,
    ) -> Result<(), EngineError> {
        self.copy_for(store, id, Arc::new(to), None).await
    }

    /// [`Attachments::copy`], for a reply or a forward if `goes_on` is given. That says whether it
    /// has had some of what it waits for from the server, and then a connection lost before this
    /// has begun is waited for too.
    async fn copy_for(
        self: &Arc<Self>,
        store: Arc<Store>,
        id: AttachmentId,
        to: Target,
        goes_on: Option<&AtomicBool>,
    ) -> Result<(), EngineError> {
        let mut store = store;
        let mut has_joined = false;
        loop {
            let bodies = &self.bodies;
            let (source, attachments) = bodies.source(&store, id.mailbox_id, id.message_id).await?;
            if source.hash != id.raw {
                return Err(EngineError::NotFound);
            }
            let attachment = attachments.into_iter().find(|a| a.part == id.part);
            let attachment = attachment.ok_or(EngineError::NotFound)?;
            if attachment.size == 0 {
                return write_empty(to).await;
            }
            // A draft written here, and any message downloaded whole.
            if let Some(whole) = bodies.whole(&store, &source.hash).await? {
                let to = Arc::clone(&to);
                let copy = move |whole: &Whole, spans: &Spans| {
                    whole.copy_part(&attachment, spans, (*to).as_ref())
                };
                match bodies.read_whole(&store, &source.hash, whole, copy).await? {
                    Some(true) => return Ok(()),
                    Some(false) => return Err(EngineError::NotFound),
                    None => continue,
                }
            }
            let name = file_name(&id.raw, &id.part)
                .ok_or_else(|| EngineError::bug("an attachment has no part number"))?;
            let _in_use = self.hold(&name);
            if self.copy_kept(&name, &to).await? {
                return Ok(());
            }
            let total = u64::try_from(attachment.size).unwrap_or(0);
            // One that this joins can be about to say that the connection is lost, too late to be
            // told that it should go on.
            let joins = !has_joined && self.state().getting.contains_key(&name);
            let (task, cancelled, _waiting) = self.download(&store, &id, name, total, goes_on);
            let weak = Arc::downgrade(&store);
            // Not held while it downloads, so that sign-out can close it.
            drop(store);
            let waited = tokio::select! {
                ended = task => Waited::Ended(ended),
                () = is_set(cancelled) => Waited::Cancelled,
            };
            if self.halted() {
                return Err(EngineError::SignedOut);
            }
            if let Some(goes_on) = goes_on
                && matches!(waited, Waited::Ended(Ok(())))
            {
                goes_on.store(true, Ordering::SeqCst);
            }
            match waited {
                Waited::Cancelled => return Err(EngineError::Cancelled),
                // It is here now, or its Message has gone. Or someone had cancelled it just before
                // this asked, and it begins again.
                Waited::Ended(Ok(()) | Err(Failure::Stopped)) => {}
                Waited::Ended(Err(Failure::Offline(_)))
                    if joins && goes_on.is_some_and(|goes_on| goes_on.load(Ordering::SeqCst)) =>
                {
                    has_joined = true;
                }
                Waited::Ended(Err(failure)) => return Err(failure.into()),
            }
            store = weak.upgrade().ok_or(EngineError::SignedOut)?;
        }
    }

    /// Stops the download that was asked for so. What came of it stays, for the next time. One that
    /// another Message's attachment shares goes on for that.
    pub(crate) fn cancel(&self, asked: &AttachmentId) {
        let mut found = false;
        for getting in self.state().getting.values_mut() {
            let Some(asker) = getting.askers.remove(asked) else {
                continue;
            };
            found = true;
            asker.send_replace(true);
            getting.stop_if_unwanted();
        }
        if found {
            self.observer.downloads_changed();
        }
    }

    /// Notes that a reply or a forward is about to begin, which the app calls `id`.
    pub(crate) fn begin(self: &Arc<Self>, id: Uuid) -> Beginning {
        let (cancel, cancelled) = watch::channel(false);
        let awaited = Awaited {
            cancel,
            total: 0,
            received: 0,
            now: None,
            told: 0,
        };
        self.state().awaited.insert(id, awaited);
        Beginning {
            attachments: Arc::clone(self),
            id,
            cancelled,
            has_downloaded: AtomicBool::new(false),
        }
    }

    /// Gives up on a reply or a forward that has yet to begin.
    pub(crate) fn cancel_beginning(&self, id: Uuid) {
        if let Some(awaited) = self.state().awaited.get(&id) {
            awaited.cancel.send_replace(true);
        }
    }

    /// The replies and forwards that wait for files of the original.
    pub(crate) fn beginnings(&self) -> Vec<BeginningDownload> {
        let State {
            awaited, getting, ..
        } = &mut *self.state();
        let awaited = awaited.iter_mut().filter(|(_, of)| of.total > 0);
        let downloads = awaited.map(|(id, of)| {
            let now = of.now.as_ref().and_then(|name| getting.get(name));
            let coming = now.map_or(0, |now| now.received.min(now.total));
            of.told = of.told.max((of.received + coming).min(of.total));
            BeginningDownload {
                id: *id,
                received: of.told,
                total: of.total,
                is_waiting: now.is_some_and(|now| now.is_waiting),
            }
        });
        downloads.collect()
    }

    /// The downloads that somebody waits for.
    pub(crate) fn under_way(&self) -> Vec<AttachmentDownload> {
        let state = self.state();
        let downloads = state.getting.values().flat_map(|getting| {
            let asked = getting.askers.keys();
            asked.map(|id| AttachmentDownload {
                id: id.clone(),
                received: getting.received.min(getting.total),
                total: getting.total,
                is_waiting: getting.is_waiting,
            })
        });
        downloads.collect()
    }

    /// Which of the Message's attachments can be had without the network, by part.
    pub(crate) fn here(
        &self,
        store: &Store,
        mailbox_id: Uuid,
        message_id: Uuid,
        raw: &str,
    ) -> store::Result<Vec<String>> {
        let Some((source, attachments)) = store.attached(mailbox_id, message_id)? else {
            return Ok(Vec::new());
        };
        if attachments.is_empty() || source.hash != raw {
            return Ok(Vec::new());
        }
        let is_whole = self.bodies.is_here_whole(store, &source.hash)?;
        let parts = attachments.into_iter().filter(|attachment| {
            let name = file_name(&source.hash, &attachment.part);
            is_whole
                || attachment.size == 0
                || name.is_some_and(|name| self.dir.join(name).exists())
        });
        Ok(parts.map(|attachment| attachment.part).collect())
    }

    /// Ends the waits between tries: the network came back, or the Mac woke.
    pub(crate) fn retry_now(&self) {
        self.retry.send_replace(());
    }

    fn hold(&self, name: &str) -> InUse<'_> {
        *self.state().using.entry(name.to_owned()).or_default() += 1;
        InUse {
            attachments: self,
            name: name.to_owned(),
        }
    }

    /// Copies a file that is kept, and says whether there was one. Its caller must hold it.
    async fn copy_kept(&self, name: &str, to: &Target) -> Result<bool, EngineError> {
        let (from, to) = (self.dir.join(name), Arc::clone(to));
        let now = (self.bodies.clock)();
        let copied = tokio::task::spawn_blocking(move || -> std::io::Result<bool> {
            let kept = match File::open(&from) {
                Ok(kept) => kept,
                Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
                Err(e) => return Err(e),
            };
            // What says which was used longest ago.
            let _ = kept.set_modified(now);
            drop(kept);
            let to = (*to).as_ref();
            if to.try_exists()? {
                return Err(ErrorKind::AlreadyExists.into());
            }
            // On the Mac's own disk this takes no more room.
            std::fs::copy(&from, to).inspect_err(|_| {
                let _ = std::fs::remove_file(to);
            })?;
            Ok(true)
        });
        let copied = copied.await;
        let copied = copied.map_err(|_| EngineError::bug("copying an attachment panicked"))?;
        copied.map_err(|e| io_failure(&e).into())
    }

    /// Begins the download, or joins it if it is on its way. It runs as its own task. Returns what
    /// is set once whoever asked cancels it, too.
    fn download(
        self: &Arc<Self>,
        store: &Arc<Store>,
        asked: &AttachmentId,
        name: String,
        total: u64,
        goes_on: Option<&AtomicBool>,
    ) -> (Task, watch::Receiver<bool>, Waiting) {
        let mut waiting = Waiting {
            attachments: Arc::clone(self),
            name: name.clone(),
            beginnings: None,
        };
        let mut state = self.state();
        if let Some(getting) = state.getting.get_mut(&name) {
            let (never, cancelled) = watch::channel(false);
            let task = getting.task.clone();
            if *getting.cancel.borrow() {
                // It is ending. The caller asks again once it has.
                return (task, cancelled, waiting);
            }
            if let Some(goes_on) = goes_on {
                if goes_on.load(Ordering::SeqCst) {
                    getting.goes_on.store(true, Ordering::SeqCst);
                }
                waiting.beginnings = Some(Arc::clone(&getting.beginnings));
                return (task, cancelled, waiting);
            }
            let asker = getting.askers.entry(asked.clone()).or_insert(never);
            return (task, asker.subscribe(), waiting);
        }
        let is_beginning = goes_on.is_some();
        let goes_on = goes_on.is_some_and(|goes_on| goes_on.load(Ordering::SeqCst));
        let goes_on = Arc::new(AtomicBool::new(goes_on));
        let task_goes_on = Arc::clone(&goes_on);
        let (cancel, is_cancelled) = watch::channel(false);
        let quit = Quit::new(self.bodies.halting(), is_cancelled);
        let attachments = Arc::clone(self);
        let (store, own_name) = (Arc::downgrade(store), name.clone());
        let id = asked.clone();
        // The task takes itself off the list once done. It can't before it is on it: it needs the
        // lock this holds.
        let task = async move {
            let AttachmentId {
                mailbox_id,
                raw,
                part,
                ..
            } = id;
            let path = format!("/v1/mailboxes/{mailbox_id}/raw/{raw}/parts/{part}");
            let outcome = attachments.get(path, &own_name, quit, &task_goes_on).await;
            attachments.keep(&store, &raw, &own_name).await;
            attachments.state().getting.remove(&own_name);
            attachments.observer.downloads_changed();
            if let Err(failure) = &outcome {
                tracing::debug!(%mailbox_id, ?failure, "an attachment's download ended");
                attachments.bodies.end_sign_in(failure).await;
            }
            outcome
        };
        let task = task.with_subscriber(self.bodies.dispatch.clone());
        let task = self.bodies.handle.spawn(task);
        let task = async move {
            task.await
                .unwrap_or_else(|_| Err(Failure::Bug("a download panicked".into())))
        }
        .boxed()
        .shared();
        let (asker, cancelled) = watch::channel(false);
        let beginnings = Arc::new(());
        let askers = if is_beginning {
            waiting.beginnings = Some(Arc::clone(&beginnings));
            HashMap::new()
        } else {
            HashMap::from([(asked.clone(), asker)])
        };
        let getting = Getting {
            task: task.clone(),
            cancel,
            askers,
            beginnings,
            goes_on,
            received: 0,
            told: 0,
            total,
            is_waiting: false,
        };
        state.getting.insert(name, getting);
        drop(state);
        self.observer.downloads_changed();
        (task, cancelled, waiting)
    }

    /// Downloads it to its file. One that had begun when the connection was lost goes on from
    /// there. It must get further than it ever was, or it waits longer before each try and then
    /// gives up, so it never goes round and round. One that gets no answer at first says so at once,
    /// unless a reply or a forward that has had something else `goes_on`.
    async fn get(
        &self,
        path: String,
        name: &str,
        quit: Quit,
        goes_on: &AtomicBool,
    ) -> Result<(), Failure> {
        // Not the one it is in, which signing out may have deleted by now.
        match tokio::fs::create_dir(&self.dir).await {
            Err(error) if error.kind() != ErrorKind::AlreadyExists => {
                return Err(io_failure(&error));
            }
            _ => {}
        }
        let download = downloads::Download {
            session: &self.bodies.session,
            path,
            file: self.dir.join(name),
            quit: quit.clone(),
        };
        let mut retry = self.retry.subscribe();
        let reached = Mutex::new(Reached::default());
        let reached = || reached.lock().unwrap_or_else(|e| e.into_inner());
        let mut idle = 0;
        loop {
            let note = |received, total| {
                reached().note(received);
                self.note(name, received, total);
            };
            let failure = match download.run(note).await {
                Err(failure @ (Failure::Offline(_) | Failure::Busy { .. })) => failure,
                ended => return ended,
            };
            if reached().got_further() {
                idle = 0;
            }
            let wait = match failure {
                Failure::Busy {
                    retry_after: Some(wait),
                    ..
                } => wait,
                _ => backoff(idle, (self.bodies.jitter)()),
            };
            idle += 1;
            let has_begun = reached().has_begun || goes_on.load(Ordering::SeqCst);
            if !has_begun || idle > TRIES || wait > LONGEST_WAIT {
                return Err(failure);
            }
            self.wait(name, true);
            retry.mark_unchanged();
            tokio::select! {
                () = tokio::time::sleep(wait) => {}
                _ = retry.changed() => {}
                () = quit.cancelled() => return Err(Failure::Stopped),
            }
            self.wait(name, false);
        }
    }

    /// Notes how far a download has got, and tells the app each time it is about a hundredth
    /// further.
    fn note(&self, name: &str, received: u64, total: Option<u64>) {
        let mut state = self.state();
        let Some(getting) = state.getting.get_mut(name) else {
            return;
        };
        getting.received = received;
        getting.total = total.unwrap_or(getting.total);
        let step = (getting.total / 100).max(64 * 1024);
        if received.abs_diff(getting.told) < step {
            return;
        }
        getting.told = received;
        drop(state);
        self.observer.downloads_changed();
    }

    fn wait(&self, name: &str, is_waiting: bool) {
        if let Some(getting) = self.state().getting.get_mut(name) {
            getting.is_waiting = is_waiting;
        }
        self.observer.downloads_changed();
    }

    /// Keeps what a download that has ended left, however it ended, if a Message still refers to its
    /// raw message, and makes room for it.
    async fn keep(self: &Arc<Self>, store: &Weak<Store>, hash: &str, name: &str) {
        let Some(store) = store.upgrade() else { return };
        let hash = hash.to_owned();
        let wanted = mailbox::read(&store, move |s| s.refers_to_body(&hash)).await;
        if matches!(wanted, Ok(false)) && !self.halted() {
            // Deleted meanwhile, and the pass that heard so leaves what is in use. So nothing of it
            // stays.
            remove(&self.dir.join(name));
        }
        let attachments = Arc::clone(self);
        let make_room = move || attachments.make_room();
        let _ = tokio::task::spawn_blocking(make_room).await;
    }

    /// Deletes what was used longest ago, until what is kept is within the limit. What is in use
    /// stays.
    fn make_room(&self) {
        let mut kept = self.kept();
        let mut total: u64 = kept.iter().map(|(_, about)| about.size).sum();
        kept.sort_by_key(|(_, about)| about.used);
        for (name, about) in kept {
            if total <= self.limit || self.halted() {
                return;
            }
            // Held for the delete, so that nobody begins to use it meanwhile.
            let state = self.state();
            if state.is_in_use(&name) {
                continue;
            }
            remove(&self.dir.join(&name));
            drop(state);
            total -= about.size;
        }
    }

    /// Each file in the folder, with its partial one if it has that.
    fn kept(&self) -> Vec<(String, About)> {
        let mut kept: HashMap<String, About> = HashMap::new();
        // There is none before the first download.
        for entry in std::fs::read_dir(&self.dir).into_iter().flatten().flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let own = name.strip_suffix(PARTIAL).or(name.strip_suffix(TAG));
            let Ok(about) = entry.metadata() else {
                continue;
            };
            let used = about.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            let sum = kept.entry(own.unwrap_or(&name).to_owned()).or_default();
            sum.size += about.len();
            sum.used = Some(sum.used.map_or(used, |other| other.max(used)));
        }
        kept.into_iter().collect()
    }

    /// Deletes each file whose raw message no Message refers to any more: the last was deleted for
    /// good or saved again, or its Mailbox has gone. It is for after a pass in which every Mailbox
    /// synced, as it is for bodies.
    pub(crate) async fn synced(self: &Arc<Self>, store: &Arc<Store>) {
        let (attachments, store) = (Arc::clone(self), Arc::clone(store));
        let clean = move || {
            for (name, _) in attachments.kept() {
                let hash = name.split_once('-').map_or("", |(hash, _)| hash);
                // One that can't be looked up stays.
                let is_wanted = is_hash(hash) && store.refers_to_body(hash).unwrap_or(true);
                let state = attachments.state();
                if attachments.halted() {
                    return;
                }
                if !is_wanted && !state.is_in_use(&name) {
                    remove(&attachments.dir.join(&name));
                }
            }
            attachments.make_room();
        };
        let _ = tokio::task::spawn_blocking(clean).await;
    }
}

/// How large a file is with its partial one, and when either was last used.
#[derive(Clone, Copy, Default)]
struct About {
    size: u64,
    used: Option<SystemTime>,
}

/// What the file of this part of a raw message is called, or `None` if that isn't a part number.
/// Only such a name is joined to the folder's path.
fn file_name(hash: &str, part: &str) -> Option<String> {
    let is_number = |number: &str| {
        !number.is_empty() && number.len() < 10 && number.bytes().all(|b| b.is_ascii_digit())
    };
    let is_part = part.len() < 100 && part.split('.').all(is_number);
    (is_hash(hash) && is_part).then(|| format!("{hash}-{part}"))
}

/// Deletes a file, with what a download of it left.
fn remove(file: &Path) {
    let partial = [PARTIAL, TAG].map(|suffix| with_suffix(file, suffix));
    for path in partial.iter().map(PathBuf::as_path).chain([file]) {
        if let Err(error) = std::fs::remove_file(path)
            && error.kind() != ErrorKind::NotFound
        {
            tracing::warn!(error = ?error.kind(), "couldn't delete a downloaded attachment");
        }
    }
}

/// Makes a new file that holds nothing.
async fn write_empty(to: Target) -> Result<(), EngineError> {
    let write = move || File::create_new((*to).as_ref());
    let written = tokio::task::spawn_blocking(write).await;
    let written = written.map_err(|_| EngineError::bug("writing an attachment panicked"))?;
    written.map(drop).map_err(|e| io_failure(&e).into())
}

/// Returns once it is set, and never if it can't be any more.
async fn is_set(mut flag: watch::Receiver<bool>) {
    if flag.wait_for(|is| *is).await.is_err() {
        std::future::pending::<()>().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_part_number_names_a_file() {
        let hash = "0a".repeat(32);
        assert_eq!(file_name(&hash, "1.2"), Some(format!("{hash}-1.2")));
        for part in ["", "1.", "..", "../1", "1/2", "a", "99999999999"] {
            assert_eq!(file_name(&hash, part), None, "{part}");
        }
        assert_eq!(file_name("../x", "1"), None);
    }
}
