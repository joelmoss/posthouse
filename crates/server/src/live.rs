//! `GET /v1/live`: the live connection that nudges a Device when something it
//! syncs changes (docs/specs/sync-protocol.md, section 8).
//!
//! Triggers send a signal on Postgres's `nudges` channel once a write commits
//! (migrations/*_nudges.sql). [`listen`] hears each signal and passes it to
//! the sockets it concerns, which [`Live`] keeps.

use axum::extract::State;
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::response::Response;
use futures_util::{SinkExt, StreamExt};
use posthouse_protocol::Nudge;
use serde::Deserialize;
use sqlx::PgPool;
use sqlx::postgres::PgListener;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::{Instant, timeout};
use uuid::Uuid;

use crate::auth::guard::SignedIn;
use crate::db;
use crate::problem::Problem;
use crate::state::AppState;

/// How often the server pings each socket. An app that hears nothing for 75
/// seconds reconnects.
pub const PING: Duration = Duration::from_secs(30);

/// How many nudges may wait for a socket that isn't keeping up. Past that it
/// is closed, and its app catches up when it reconnects.
const WAITING_NUDGES: usize = 32;

/// How long one write to a socket may take before the socket is given up on.
const WRITE_DEADLINE: Duration = Duration::from_secs(10);

/// The access token expired, or its Device was revoked: the app refreshes
/// and reconnects.
pub const CLOSE_UNAUTHORIZED: u16 = 4001;

/// The Device opened another socket, which takes this one's place. A normal
/// close.
const CLOSE_REPLACED: u16 = 1000;

/// The server may have missed a nudge for this socket. The app reconnects
/// and catches up through `/v1/me`.
const CLOSE_MISSED_NUDGES: u16 = 1012;

/// The server is stopping.
const CLOSE_STOPPING: u16 = 1001;

/// The open sockets, one per Device.
pub struct Live {
    ping: Duration,
    next_id: AtomicU64,
    sockets: Mutex<HashMap<Uuid, Socket>>,
}

/// An open socket, as the server reaches it.
struct Socket {
    /// Tells this socket apart from the Device's earlier and later ones.
    id: u64,
    user_id: Uuid,
    nudges: mpsc::Sender<Nudge>,
    /// Closes the socket with a code. Dropped unsent, it closes the socket
    /// as having missed a nudge.
    close: oneshot::Sender<u16>,
}

/// The socket's own ends of what [`Socket`] holds.
struct Inbox {
    nudges: mpsc::Receiver<Nudge>,
    close: oneshot::Receiver<u16>,
}

impl Default for Live {
    fn default() -> Self {
        Self::new(PING)
    }
}

impl Live {
    /// No sockets yet. Each will be pinged this often, and closed when its
    /// app answers nothing for three pings.
    pub fn new(ping: Duration) -> Self {
        Self {
            ping,
            next_id: AtomicU64::new(0),
            sockets: Mutex::new(HashMap::new()),
        }
    }

    fn sockets(&self) -> std::sync::MutexGuard<'_, HashMap<Uuid, Socket>> {
        self.sockets.lock().expect("not poisoned")
    }

    /// Keeps a new socket for the Device, and closes any it already has.
    /// The socket is forgotten when the returned [`Kept`] is dropped.
    fn keep(self: &Arc<Self>, user_id: Uuid, device_id: Uuid) -> (Kept, Inbox) {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (nudges, nudges_in) = mpsc::channel(WAITING_NUDGES);
        let (close, close_in) = oneshot::channel();
        let socket = Socket {
            id,
            user_id,
            nudges,
            close,
        };
        // Each Device keeps one socket.
        if let Some(earlier) = self.sockets().insert(device_id, socket) {
            let _ = earlier.close.send(CLOSE_REPLACED);
        }
        let kept = Kept {
            live: self.clone(),
            device_id,
            id,
        };
        let inbox = Inbox {
            nudges: nudges_in,
            close: close_in,
        };
        (kept, inbox)
    }

    /// Nudges every socket of these Users. A socket too far behind to take
    /// another nudge is closed.
    fn nudge(&self, users: &[Uuid], nudge: &Nudge) {
        self.sockets().retain(|_, socket| {
            !users.contains(&socket.user_id) || socket.nudges.try_send(nudge.clone()).is_ok()
        });
    }

    /// Closes every socket with this code.
    fn close_all(&self, code: u16) {
        for (_, socket) in self.sockets().drain() {
            let _ = socket.close.send(code);
        }
    }

    /// Closes the Device's socket with this code.
    fn close(&self, device_id: Uuid, code: u16) {
        if let Some(socket) = self.sockets().remove(&device_id) {
            let _ = socket.close.send(code);
        }
    }
}

/// A socket [`Live`] keeps, forgotten when this is dropped, unless a later
/// socket from the Device has taken its place.
struct Kept {
    live: Arc<Live>,
    device_id: Uuid,
    id: u64,
}

impl Drop for Kept {
    fn drop(&mut self) {
        let mut sockets = self.live.sockets();
        if sockets
            .get(&self.device_id)
            .is_some_and(|socket| socket.id == self.id)
        {
            sockets.remove(&self.device_id);
        }
    }
}

/// `GET /v1/live`. A missing or expired access token is refused before the
/// socket opens.
pub async fn live(
    State(state): State<AppState>,
    signed_in: SignedIn,
    upgrade: WebSocketUpgrade,
) -> Result<Response, Problem> {
    let expires_at = Instant::now() + signed_in.expires_in;
    // Kept before the socket opens, so the app misses nothing that happens
    // after it hears the socket open.
    let (kept, inbox) = state.live.keep(signed_in.user_id, signed_in.device_id);
    // A Device revoked since its token was checked had no socket to close.
    let still_there = sqlx::query_scalar!(
        r#"SELECT EXISTS (SELECT FROM devices WHERE id = $1) AS "exists!""#,
        signed_in.device_id
    )
    .fetch_one(&state.db)
    .await?;
    if !still_there || Instant::now() >= expires_at {
        return Err(Problem::unauthorized());
    }
    let ping = state.live.ping;
    Ok(upgrade.on_upgrade(move |socket| async move {
        serve(socket, inbox, ping, expires_at).await;
        drop(kept);
    }))
}

async fn serve(socket: WebSocket, mut inbox: Inbox, ping: Duration, expires_at: Instant) {
    let (mut to_app, mut from_app) = socket.split();
    let mut pings = tokio::time::interval_at(Instant::now() + ping, ping);
    let mut heard_at = Instant::now();
    let close_code = loop {
        tokio::select! {
            // A close comes before any nudges still waiting.
            biased;
            code = &mut inbox.close => break Some(code.unwrap_or(CLOSE_MISSED_NUDGES)),
            () = tokio::time::sleep_until(expires_at) => break Some(CLOSE_UNAUTHORIZED),
            nudge = inbox.nudges.recv() => {
                let Some(nudge) = nudge else { break Some(CLOSE_MISSED_NUDGES) };
                let text = serde_json::to_string(&nudge).expect("a nudge serializes");
                if !send(&mut to_app, Message::Text(text.into())).await {
                    break None;
                }
            }
            _ = pings.tick() => {
                // An app that answered none of the last three pings is gone.
                if heard_at.elapsed() > ping * 3 {
                    break None;
                }
                if !send(&mut to_app, Message::Ping(Default::default())).await {
                    break None;
                }
            }
            // The app sends nothing but pongs and its close.
            message = from_app.next() => match message {
                Some(Ok(Message::Close(_))) => {
                    // Finishes the closing handshake the app began.
                    let _ = timeout(WRITE_DEADLINE, to_app.close()).await;
                    break None;
                }
                Some(Ok(_)) => heard_at = Instant::now(),
                None | Some(Err(_)) => break None,
            },
        }
    };
    if let Some(code) = close_code {
        let frame = CloseFrame {
            code,
            reason: Default::default(),
        };
        send(&mut to_app, Message::Close(Some(frame))).await;
    }
}

/// Writes one message to the app, giving up after [`WRITE_DEADLINE`].
/// Whether it was written.
async fn send(
    to_app: &mut futures_util::stream::SplitSink<WebSocket, Message>,
    message: Message,
) -> bool {
    matches!(
        timeout(WRITE_DEADLINE, to_app.send(message)).await,
        Ok(Ok(()))
    )
}

/// A signal as a trigger sends it.
#[derive(Deserialize)]
#[serde(untagged)]
enum Signal {
    /// The Mailbox has a new version.
    Mailbox { mailbox: Uuid, version: i64 },
    /// What this User can open changed.
    User { user: Uuid },
    /// This Device was revoked.
    Device { device: Uuid },
}

/// Listens for signals, returning once listening, and passes each to the
/// sockets it concerns until `stopping`.
pub async fn listen(
    db: PgPool,
    live: Arc<Live>,
    mut stopping: watch::Receiver<bool>,
) -> sqlx::Result<tokio::task::JoinHandle<()>> {
    let mut listener = subscribe(&db).await?;
    Ok(tokio::spawn(async move {
        loop {
            let signal = tokio::select! {
                signal = listener.try_recv() => signal,
                _ = stopping.wait_for(|stop| *stop) => break,
            };
            match signal {
                Ok(Some(signal)) => pass_on(&db, &live, signal.payload()).await,
                // Postgres keeps no signal for a listener that isn't
                // connected, so any sent meanwhile are lost.
                Ok(None) | Err(_) => {
                    let lost_at = Instant::now();
                    tracing::warn!("lost the connection that hears nudges: closing every socket");
                    live.close_all(CLOSE_MISSED_NUDGES);
                    let Some(again) = resubscribe(&db, &mut stopping).await else {
                        break;
                    };
                    listener = again;
                    tracing::info!(down_for = ?lost_at.elapsed(), "hearing nudges again");
                    // Sockets opened while it was down missed nudges too.
                    live.close_all(CLOSE_MISSED_NUDGES);
                }
            }
        }
        live.close_all(CLOSE_STOPPING);
    }))
}

async fn subscribe(db: &PgPool) -> sqlx::Result<PgListener> {
    // Waited for here, so that an outage logs a warning every half a minute, not every few seconds.
    drop(db::acquire_patiently(db).await?);
    let mut listener = PgListener::connect_with(db).await?;
    // Or it would say that it lost its connection only once it had another.
    listener.eager_reconnect(false);
    listener.listen("nudges").await?;
    Ok(listener)
}

/// Listens again, trying each second, or gives up at `stopping`.
async fn resubscribe(db: &PgPool, stopping: &mut watch::Receiver<bool>) -> Option<PgListener> {
    loop {
        match subscribe(db).await {
            Ok(listener) => return Some(listener),
            Err(error) => tracing::warn!(%error, "couldn't listen for nudges again"),
        }
        tokio::select! {
            () = tokio::time::sleep(Duration::from_secs(1)) => {}
            _ = stopping.wait_for(|stop| *stop) => return None,
        }
    }
}

async fn pass_on(db: &PgPool, live: &Live, payload: &str) {
    let signal = match serde_json::from_str(payload) {
        Ok(signal) => signal,
        Err(error) => {
            tracing::warn!(%error, "a nudge signal that doesn't parse");
            return;
        }
    };
    match signal {
        Signal::Mailbox { mailbox, version } => match who_can_open(db, mailbox).await {
            Ok(users) => live.nudge(
                &users,
                &Nudge::Mailbox {
                    mailbox_id: mailbox,
                    version,
                },
            ),
            // The nudge is lost, as if the listener had dropped.
            Err(error) => {
                tracing::warn!(%error, "couldn't find who can open a Mailbox: closing every socket");
                live.close_all(CLOSE_MISSED_NUDGES);
            }
        },
        Signal::User { user } => live.nudge(&[user], &Nudge::Me),
        Signal::Device { device } => live.close(device, CLOSE_UNAUTHORIZED),
    }
}

/// The Users who can open the Mailbox, asked a few times over a second
/// before giving up, so a moment's wait for the pool doesn't close every
/// socket.
async fn who_can_open(db: &PgPool, mailbox: Uuid) -> sqlx::Result<Vec<Uuid>> {
    let mut wait = Duration::from_millis(100);
    loop {
        let users = sqlx::query_scalar!(
            "SELECT user_id FROM mailbox_access WHERE mailbox_id = $1",
            mailbox
        )
        .fetch_all(db)
        .await;
        match users {
            Err(error) if wait < Duration::from_secs(1) => {
                tracing::warn!(%error, "couldn't find who can open a Mailbox: trying again");
                tokio::time::sleep(wait).await;
                wait *= 2;
            }
            users => return users,
        }
    }
}
