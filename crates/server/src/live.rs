//! `GET /v1/live`: the live connection that nudges a Device when something it
//! syncs changes (docs/specs/sync-protocol.md, section 8).
//!
//! Triggers send each nudge on Postgres's `nudges` channel once its write
//! commits (migrations/*_nudges.sql). [`listen`] hears them and passes each
//! to the sockets it concerns, which [`Live`] keeps.

use axum::extract::State;
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::response::Response;
use futures_util::{SinkExt, StreamExt};
use posthouse_protocol::Nudge;
use serde::Deserialize;
use sqlx::PgPool;
use sqlx::postgres::PgListener;
use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::sync::{mpsc, watch};
use uuid::Uuid;

use crate::auth::guard::SignedIn;
use crate::problem::Problem;
use crate::state::AppState;

/// How often the server pings each socket. An app that hears nothing for 75
/// seconds reconnects.
pub const PING: Duration = Duration::from_secs(30);

/// The open sockets, one per Device.
pub struct Live {
    ping: Duration,
    next_id: AtomicU64,
    sockets: Mutex<HashMap<Uuid, Socket>>,
}

/// An open socket: whose it is, and how to reach it.
struct Socket {
    /// Tells it from the Device's earlier and later sockets.
    id: u64,
    user_id: Uuid,
    to: mpsc::UnboundedSender<Say>,
}

/// What the server says next on a socket.
enum Say {
    Nudge(Nudge),
    /// Close with this code.
    Close(u16),
}

/// The access token expired, or its Device was revoked: the app refreshes
/// and reconnects.
pub const CLOSE_UNAUTHORIZED: u16 = 4001;

/// The Device opened another socket, which takes this one's place: a normal
/// close.
const CLOSE_REPLACED: u16 = 1000;

/// The server stopped hearing nudges for a moment, so it may have missed
/// some: the app reconnects and catches up through `/v1/me`.
const CLOSE_MISSED_NUDGES: u16 = 1012;

/// The server is stopping.
const CLOSE_STOPPING: u16 = 1001;

impl Default for Live {
    fn default() -> Self {
        Self::new(PING)
    }
}

impl Live {
    /// No sockets yet, each to be pinged this often.
    pub fn new(ping: Duration) -> Self {
        Self {
            ping,
            next_id: AtomicU64::new(0),
            sockets: Mutex::new(HashMap::new()),
        }
    }

    /// Keeps a new socket for the Device, closing any it already has: its
    /// ID, and the receiver what it says arrives on.
    fn open(&self, user_id: Uuid, device_id: Uuid) -> (u64, mpsc::UnboundedReceiver<Say>) {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (to, said) = mpsc::unbounded_channel();
        let socket = Socket { id, user_id, to };
        let earlier = self
            .sockets
            .lock()
            .expect("not poisoned")
            .insert(device_id, socket);
        // Each Device keeps one socket.
        if let Some(earlier) = earlier {
            let _ = earlier.to.send(Say::Close(CLOSE_REPLACED));
        }
        (id, said)
    }

    /// Forgets the Device's socket, unless a later one has taken its place.
    fn forget(&self, device_id: Uuid, id: u64) {
        let mut sockets = self.sockets.lock().expect("not poisoned");
        if sockets
            .get(&device_id)
            .is_some_and(|socket| socket.id == id)
        {
            sockets.remove(&device_id);
        }
    }

    /// Nudges every socket of these Users.
    fn nudge(&self, users: &[Uuid], nudge: &Nudge) {
        for socket in self.sockets.lock().expect("not poisoned").values() {
            if users.contains(&socket.user_id) {
                let _ = socket.to.send(Say::Nudge(nudge.clone()));
            }
        }
    }

    /// Closes every socket with this code.
    fn close_all(&self, code: u16) {
        for (_, socket) in self.sockets.lock().expect("not poisoned").drain() {
            let _ = socket.to.send(Say::Close(code));
        }
    }

    /// Closes the Device's socket with this code.
    fn close(&self, device_id: Uuid, code: u16) {
        if let Some(socket) = self
            .sockets
            .lock()
            .expect("not poisoned")
            .remove(&device_id)
        {
            let _ = socket.to.send(Say::Close(code));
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
    // Kept before the socket opens, so nothing that happens after the app
    // hears it open is missed.
    let device_id = signed_in.device_id;
    let (id, said) = state.live.open(signed_in.user_id, device_id);
    // A Device revoked since its token was checked had no socket to close.
    let still_there = sqlx::query_scalar!(
        r#"SELECT EXISTS (SELECT FROM devices WHERE id = $1) AS "exists!""#,
        device_id
    )
    .fetch_one(&state.db)
    .await;
    if !matches!(still_there, Ok(true)) {
        state.live.forget(device_id, id);
        still_there?;
        return Err(Problem::unauthorized());
    }
    let expires_in = signed_in.expires_in;
    let failed = state.live.clone();
    Ok(upgrade
        .on_failed_upgrade(move |_| failed.forget(device_id, id))
        .on_upgrade(move |socket| async move {
            serve(socket, said, state.live.ping, expires_in).await;
            state.live.forget(device_id, id);
        }))
}

async fn serve(
    socket: WebSocket,
    mut said: mpsc::UnboundedReceiver<Say>,
    ping: Duration,
    expires_in: Duration,
) {
    let (mut to_app, mut from_app) = socket.split();
    let mut pings = tokio::time::interval_at(tokio::time::Instant::now() + ping, ping);
    let expiry = tokio::time::sleep(expires_in);
    tokio::pin!(expiry);
    loop {
        tokio::select! {
            say = said.recv() => match say {
                Some(Say::Nudge(nudge)) => {
                    let text = serde_json::to_string(&nudge).expect("a nudge serializes");
                    if to_app.send(Message::Text(text.into())).await.is_err() {
                        break;
                    }
                }
                Some(Say::Close(code)) => {
                    let _ = to_app.send(close(code)).await;
                    break;
                }
                None => break,
            },
            () = &mut expiry => {
                let _ = to_app.send(close(CLOSE_UNAUTHORIZED)).await;
                break;
            }
            _ = pings.tick() => {
                if to_app.send(Message::Ping(Default::default())).await.is_err() {
                    break;
                }
            }
            // The app sends nothing but pongs and its close.
            message = from_app.next() => match message {
                None | Some(Err(_) | Ok(Message::Close(_))) => break,
                Some(Ok(_)) => {}
            },
        }
    }
}

fn close(code: u16) -> Message {
    Message::Close(Some(CloseFrame {
        code,
        reason: Default::default(),
    }))
}

/// A nudge as a trigger sends it.
#[derive(Deserialize)]
#[serde(untagged)]
enum Notification {
    Mailbox {
        mailbox: Uuid,
        version: i64,
    },
    /// What this User can open changed.
    User {
        user: Uuid,
    },
    /// This Device was revoked.
    Device {
        device: Uuid,
    },
}

/// Listens for nudges, returning once listening, and passes each to the
/// sockets it concerns until `stopping`.
pub async fn listen(
    db: PgPool,
    live: std::sync::Arc<Live>,
    mut stopping: watch::Receiver<bool>,
) -> sqlx::Result<tokio::task::JoinHandle<()>> {
    let mut listener = PgListener::connect_with(&db).await?;
    listener.listen("nudges").await?;
    Ok(tokio::spawn(async move {
        loop {
            let notification = tokio::select! {
                notification = listener.try_recv() => notification,
                _ = stopping.wait_for(|stop| *stop) => {
                    live.close_all(CLOSE_STOPPING);
                    break;
                }
            };
            match notification {
                Ok(Some(notification)) => pass_on(&db, &live, notification.payload()).await,
                // The connection dropped, and Postgres doesn't keep what it
                // sent meanwhile. The next try reconnects.
                Ok(None) => {
                    tracing::warn!("lost the connection that hears nudges: closing every socket");
                    live.close_all(CLOSE_MISSED_NUDGES);
                }
                // Still no connection: a socket opened since would miss what
                // was sent meanwhile too.
                Err(error) => {
                    tracing::warn!(%error, "couldn't hear nudges: closing every socket");
                    live.close_all(CLOSE_MISSED_NUDGES);
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            }
        }
    }))
}

async fn pass_on(db: &PgPool, live: &Live, payload: &str) {
    let notification = match serde_json::from_str(payload) {
        Ok(notification) => notification,
        Err(error) => {
            tracing::warn!(%error, "a nudge that doesn't parse");
            return;
        }
    };
    match notification {
        Notification::Mailbox { mailbox, version } => {
            let users = sqlx::query_scalar!(
                "SELECT user_id FROM mailbox_access WHERE mailbox_id = $1",
                mailbox
            )
            .fetch_all(db)
            .await;
            match users {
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
            }
        }
        Notification::User { user } => live.nudge(&[user], &Nudge::Me),
        Notification::Device { device } => live.close(device, CLOSE_UNAUTHORIZED),
    }
}
