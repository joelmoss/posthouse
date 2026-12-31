//! The live connection: one WebSocket to `/v1/live` while the loop runs,
//! whose Nudges wake the loop (sync spec, section 8).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

use posthouse_protocol::Nudge;
use tokio::sync::Notify;
use tokio::time::Instant;
use uuid::Uuid;

use super::client::{Failure, Session};
use super::mailbox;
use super::transport::{LiveEvent, LiveSocket};
use super::{backoff, backoff_up_to};
use crate::engine::{Clock, Ending, Jitter, LONGEST_RETRY, sleep_by_wall_clock, time_after};
use crate::status::Status;
use crate::store::Store;

/// How long the engine waits to hear anything, a ping included, before it
/// takes the connection for lost. The server pings every 30 seconds.
pub(crate) const SILENCE: Duration = Duration::from_secs(75);

/// How long a socket has to answer the ping it gets after the Mac wakes.
/// The silence check counts time awake, so a socket the server dropped
/// while the Mac slept would otherwise be given all of [`SILENCE`] again.
pub(crate) const WOKEN_SILENCE: Duration = Duration::from_secs(10);

/// The close code that means the access token expired, or the Device was
/// revoked.
const CLOSE_UNAUTHORIZED: u16 = 4001;

/// What a wake asks the loop to sync.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Wake {
    /// `/v1/me`, then each Mailbox it shows the store is behind on.
    Me,
    /// This Mailbox, which the store is behind on.
    Mailbox(Uuid),
    /// The server ended the sign-in, for this reason: sign out, with no
    /// request.
    SignedOut(Ending),
}

/// What the live connection needs from the loop it wakes.
pub(crate) trait Loop: Send + Sync {
    fn wake(&self, wake: Wake);
    /// The store, until signed out.
    fn store(&self) -> Option<Arc<Store>>;
}

/// How long a socket must stay open to prove itself, if it hears nothing
/// first. One that has proved itself resets the backoff.
const PROVEN_AFTER: Duration = Duration::from_secs(30);

/// The longest wait between tries while the server can't be reached, so that mail comes soon after
/// it is back: nothing else says that it is.
const LONGEST_WAIT_AT_FIRST: Duration = Duration::from_secs(10);

/// How long an outage goes on before the tries come less often.
const LONG_OUTAGE: Duration = Duration::from_secs(10 * 60);

/// The longest wait between tries in an outage longer than that.
const LONGEST_WAIT: Duration = Duration::from_secs(60);

/// One run's live connection.
pub(crate) struct Live<'a> {
    pub(crate) session: Arc<Session>,
    pub(crate) sync: &'a dyn Loop,
    /// Hears when the connection goes down, can't open and opens.
    pub(crate) status: &'a Status,
    pub(crate) jitter: Jitter,
    /// Set when the run stops.
    pub(crate) stopping: &'a AtomicBool,
    /// Notified when the run stops. Only the live connection waits on it.
    pub(crate) stop: &'a Notify,
    /// Cuts short a wait to reconnect that is under way when it is
    /// notified: the network came back.
    pub(crate) retry: &'a Notify,
    /// The wall clock, which a wait to reconnect keeps to after a sleep.
    pub(crate) clock: Clock,
    /// Notified when the Mac wakes from sleep: a wait to reconnect keeps
    /// to the wall clock, and an open socket is pinged.
    pub(crate) woken: &'a Notify,
    /// Notified once the first try to open has ended, however it ended.
    pub(crate) first_try: &'a Notify,
}

/// How a try to open the socket went.
enum Opened {
    Socket(LiveSocket, String),
    /// The transport has no live connection.
    Unavailable,
    Stopped,
    Failed(Failure),
}

/// How a socket ended.
#[derive(Debug)]
enum Ended {
    Stopped,
    /// The server closed it, with this code if it gave one.
    Closed(Option<u16>),
    /// The connection broke.
    Lost,
    /// Nothing was heard for [`SILENCE`], or no answer came to the ping
    /// after a wake within [`WOKEN_SILENCE`].
    Silent,
}

/// The tries to reconnect that have come to nothing so far.
#[derive(Default)]
struct Tries {
    /// How many, for the backoff. A socket that proves itself resets it, as does the network
    /// coming back.
    attempt: u32,
    /// When the live connection was lost, or first couldn't open, by the wall clock, which goes on
    /// while the Mac sleeps. Only a socket that proves itself ends it.
    out_since: Option<SystemTime>,
}

impl Live<'_> {
    /// Keeps the live connection open until the run stops, and has the app told while it is down.
    pub(crate) async fn run(self) {
        self.status.live_begins();
        tokio::select! {
            () = self.keep_open() => {}
            never = self.status.watch() => match never {},
        }
    }

    /// Keeps the live connection open until the run stops, reconnecting as
    /// the spec says. A refresh is never cut short by a stop, since a new
    /// pair the server has issued must reach the `TokenStore`.
    ///
    /// The backoff counts every socket that ends before it has proved
    /// itself, so one that opens and closes at once can't reconnect in a
    /// tight loop.
    async fn keep_open(&self) {
        let mut tries = Tries::default();
        let mut wait = None;
        let mut first = true;
        loop {
            if let Some(wait) = wait.take() {
                tokio::select! {
                    biased;
                    () = self.stop.notified() => return,
                    () = self.retry.notified() => tries.attempt = 0,
                    () = sleep_by_wall_clock(wait, &self.clock, self.woken) => {}
                }
            }
            if self.stopping.load(Ordering::SeqCst) {
                return;
            }
            let opened = self.open().await;
            if std::mem::take(&mut first) {
                self.first_try.notify_one();
            }
            let (socket, token) = match opened {
                Opened::Socket(socket, token) => (socket, token),
                Opened::Unavailable => {
                    self.status.live_unavailable();
                    return;
                }
                Opened::Stopped => return,
                Opened::Failed(failure) => {
                    wait = Some(self.failed(failure, &mut tries));
                    continue;
                }
            };
            tracing::info!("live connection open");
            // Before the wake, which has the loop say how things are.
            self.status.live_open();
            // Anything missed while disconnected shows in `/v1/me`'s
            // versions.
            self.sync.wake(Wake::Me);
            let (ended, proven) = self.listen(socket).await;
            if proven {
                tries = Tries::default();
            }
            if matches!(ended, Ended::Stopped) {
                return;
            }
            self.status.live_down();
            tries.out_since.get_or_insert_with(|| (self.clock)());
            match ended {
                Ended::Closed(Some(CLOSE_UNAUTHORIZED)) => {
                    tracing::info!("live connection closed for its token; refreshing");
                    if let Err(failure) = self.session.refresh_after(&token).await {
                        wait = Some(self.failed(failure, &mut tries));
                        continue;
                    }
                    // The first reconnects at once; one after a socket that
                    // didn't prove itself backs off.
                    if let Some(before) = tries.attempt.checked_sub(1) {
                        wait = Some(backoff(before, (self.jitter)()));
                    }
                    tries.attempt = tries.attempt.saturating_add(1);
                }
                ended => {
                    if let Ended::Closed(code) = ended {
                        tracing::info!(?code, "live connection closed; reconnecting");
                    } else {
                        tracing::warn!(?ended, "live connection lost; reconnecting");
                    }
                    wait = Some(backoff(tries.attempt, (self.jitter)()));
                    tries.attempt = tries.attempt.saturating_add(1);
                }
            }
        }
    }

    /// Opens the socket, refreshing the token and trying once more if the
    /// server refuses it.
    async fn open(&self) -> Opened {
        match self.try_open().await {
            Ok(opened) => opened,
            Err(failure) => Opened::Failed(failure),
        }
    }

    async fn try_open(&self) -> Result<Opened, Failure> {
        let token = self.session.fresh_token().await?;
        let Some(answer) = self.unless_stopped(self.session.live(&token)).await else {
            return Ok(Opened::Stopped);
        };
        let (answer, token) = match answer {
            Err(Failure::Unauthorized) => {
                self.session.refresh_after(&token).await?;
                let token = self.session.fresh_token().await?;
                let Some(answer) = self.unless_stopped(self.session.live(&token)).await else {
                    return Ok(Opened::Stopped);
                };
                (answer, token)
            }
            answer => (answer, token),
        };
        Ok(match answer? {
            Some(socket) => Opened::Socket(socket, token),
            None => Opened::Unavailable,
        })
    }

    /// `future`'s output, or nothing if the run stops first.
    async fn unless_stopped<T>(&self, future: impl Future<Output = T>) -> Option<T> {
        tokio::select! {
            biased;
            () = self.stop.notified() => None,
            output = future => Some(output),
        }
    }

    /// How long to wait after the socket couldn't open.
    fn failed(&self, failure: Failure, tries: &mut Tries) -> Duration {
        let now = (self.clock)();
        let out_since = *tries.out_since.get_or_insert(now);
        if let Some(reason) = failure.signs_out() {
            // The loop signs out, without needing another request to work.
            self.sync.wake(Wake::SignedOut(reason));
        }
        let mut is_growing = true;
        let wait = match failure {
            Failure::Busy {
                retry_after: Some(wait),
                ..
            } => {
                // The server chose it, so it says nothing of how long to wait after the next.
                is_growing = false;
                wait.min(LONGEST_RETRY)
            }
            // The server asks for fewer requests.
            Failure::Busy { status: 429, .. } => backoff(tries.attempt, (self.jitter)()),
            Failure::Offline(_) | Failure::Busy { .. } => {
                // A clock set back counts as no time.
                let out_for = now.duration_since(out_since).unwrap_or_default();
                let longest = if out_for < LONG_OUTAGE {
                    LONGEST_WAIT_AT_FIRST
                } else {
                    LONGEST_WAIT
                };
                let wait = backoff_up_to(longest, tries.attempt, (self.jitter)());
                // Tries as far apart as these get don't count, or the many of an outage would have
                // a socket that then opens and closes at once wait minutes.
                is_growing = backoff_up_to(longest, tries.attempt, 0.0) < longest;
                wait
            }
            _ => backoff(tries.attempt, (self.jitter)()),
        };
        if is_growing {
            tries.attempt = tries.attempt.saturating_add(1);
        }
        let is_unreached = matches!(failure, Failure::Offline(_) | Failure::Busy { .. });
        self.status
            .live_failed(is_unreached.then(|| time_after(now, wait)));
        tracing::warn!(
            ?failure,
            wait_secs = wait.as_secs(),
            "live connection failed; waiting"
        );
        wait
    }

    /// Hears the socket until it ends, the run stops, or it goes silent.
    /// Says too whether the socket proved itself: it heard something, or
    /// stayed open for [`PROVEN_AFTER`]. On a stop, it closes the socket.
    async fn listen(&self, mut socket: LiveSocket) -> (Ended, bool) {
        let opened = Instant::now();
        let mut heard = false;
        // After a wake: when the socket must have answered its ping by,
        // and that ping's payload. Only the pong to that ping clears it,
        // not something sent before the sleep, nor a pong to an earlier
        // wake's ping.
        let mut answer_by: Option<(Instant, Vec<u8>)> = None;
        let mut wakes: u64 = 0;
        let ended = loop {
            let silent_at = answer_by
                .as_ref()
                .map_or_else(|| Instant::now() + SILENCE, |(by, _)| *by);
            let event = tokio::select! {
                biased;
                () = self.stop.notified() => {
                    socket.close().await;
                    break Ended::Stopped;
                }
                // The Mac woke: the socket proves itself by answering a
                // ping soon, or is given up. A ping that can't be sent
                // changes nothing: a Close waiting to be read still is.
                () = self.woken.notified() => {
                    wakes += 1;
                    let payload = wakes.to_be_bytes().to_vec();
                    tokio::select! {
                        biased;
                        () = self.stop.notified() => {
                            socket.close().await;
                            break Ended::Stopped;
                        }
                        _ = socket.ping(payload.clone()) => {}
                    }
                    answer_by = Some((Instant::now() + WOKEN_SILENCE, payload));
                    continue;
                }
                event = tokio::time::timeout_at(silent_at, socket.next()) => event,
            };
            match event {
                Err(_) => break Ended::Silent,
                Ok(None) => break Ended::Lost,
                Ok(Some(LiveEvent::Closed(code))) => break Ended::Closed(code),
                Ok(Some(LiveEvent::Pong(payload))) => {
                    heard = true;
                    if answer_by.as_ref().is_some_and(|(_, sent)| *sent == payload) {
                        answer_by = None;
                    }
                }
                Ok(Some(LiveEvent::Heard)) => heard = true,
                Ok(Some(LiveEvent::Text(text))) => {
                    heard = true;
                    self.nudged(&text).await;
                }
            }
        };
        (ended, heard || opened.elapsed() >= PROVEN_AFTER)
    }

    /// Wakes the loop if the Nudge tells of something the store doesn't
    /// have yet.
    async fn nudged(&self, text: &str) {
        let nudge = match serde_json::from_str::<Nudge>(text) {
            Ok(nudge) => nudge,
            // Perhaps a kind of Nudge from a later server: not a reason to
            // drop the connection.
            Err(error) => {
                tracing::warn!(error = ?error.classify(), "a Nudge the engine can't read");
                return;
            }
        };
        match nudge {
            Nudge::Me => self.sync.wake(Wake::Me),
            Nudge::Mailbox {
                mailbox_id,
                version,
            } => {
                let Some(store) = self.sync.store() else {
                    return;
                };
                match behind(&store, mailbox_id, version).await {
                    Ok(Behind::NotStored) => self.sync.wake(Wake::Me),
                    Ok(Behind::Yes) => self.sync.wake(Wake::Mailbox(mailbox_id)),
                    Ok(Behind::No) => {}
                    Err(failure) => {
                        tracing::warn!(?failure, "couldn't read a synced version");
                        self.sync.wake(Wake::Mailbox(mailbox_id));
                    }
                }
            }
        }
    }
}

enum Behind {
    /// The store doesn't have the Mailbox: `/v1/me` may list it.
    NotStored,
    Yes,
    No,
}

/// Whether the store's copy of the Mailbox is older than `version`. One
/// that has never finished a first sync is.
async fn behind(store: &Arc<Store>, mailbox_id: Uuid, version: i64) -> Result<Behind, Failure> {
    mailbox::read(store, move |s| {
        if !s.mailboxes()?.iter().any(|m| m.id == mailbox_id) {
            return Ok(Behind::NotStored);
        }
        Ok(match s.synced_version(mailbox_id)? {
            // A version below the stored one means a server restore.
            Some(synced) if synced == version => Behind::No,
            _ => Behind::Yes,
        })
    })
    .await
}
