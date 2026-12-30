//! What the app hears of syncing: one [`SyncStatus`], worked out from how the sync loop and the live
//! connection each are (docs/engine.md, "What the app hears").

use std::convert::Infallible;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime};

use tokio::sync::Notify;
use tokio::time::Instant;

use crate::engine::{Observer, SyncStatus};
use crate::sync::client::Session;

/// How long the live connection may be down before the app hears of it, so that a server which
/// restarts doesn't make the status flicker.
pub(crate) const UNSAID: Duration = Duration::from_secs(2);

/// Tells the observer the status. The sync loop and the live connection both report here, from the
/// one task that a run is, so what they say can't cross.
pub(crate) struct Status {
    observer: Arc<dyn Observer>,
    session: Arc<Session>,
    now: Mutex<Now>,
    /// The live connection went down.
    down: Notify,
    /// A try to open it didn't reach the server.
    failed: Notify,
}

struct Now {
    /// What the sync loop last said, if it has said anything.
    sync: Option<SyncStatus>,
    live: Connection,
    /// What the observer last heard.
    told: Option<SyncStatus>,
}

#[derive(Clone, Copy)]
enum Connection {
    /// Open, or the transport has none to open.
    Up {
        since: Instant,
        /// When it had gone down before that.
        was_down: Option<Instant>,
    },
    Down {
        since: Instant,
        /// When it was last lost: later than `since` if it opened only for a moment.
        lost: Instant,
        /// When it is tried again, if the last try didn't reach the server.
        retry_at: Option<SystemTime>,
    },
}

impl Status {
    pub(crate) fn new(observer: Arc<dyn Observer>, session: Arc<Session>) -> Status {
        Status {
            observer,
            session,
            now: Mutex::new(Now {
                sync: None,
                live: Connection::Up {
                    since: Instant::now(),
                    was_down: None,
                },
                told: None,
            }),
            down: Notify::new(),
            failed: Notify::new(),
        }
    }

    /// The sync loop's own status.
    pub(crate) fn sync(&self, status: SyncStatus) {
        self.now().sync = Some(status);
        self.tell();
    }

    /// A run begins, whose live connection hasn't opened yet. What the last run's loop said no
    /// longer holds, so nothing is told until this one's has.
    pub(crate) fn live_begins(&self) {
        let since = Instant::now();
        {
            let mut now = self.now();
            now.sync = None;
            now.live = Connection::Down {
                since,
                lost: since,
                retry_at: None,
            };
        }
        self.down.notify_one();
    }

    /// The live connection has ended, and will be opened again.
    pub(crate) fn live_down(&self) {
        {
            let mut now = self.now();
            let since = match now.live {
                Connection::Down { since, .. } => since,
                // One that opens and ends at once was never really back.
                Connection::Up {
                    since,
                    was_down: Some(was_down),
                } if since.elapsed() < UNSAID => was_down,
                Connection::Up { .. } => Instant::now(),
            };
            now.live = Connection::Down {
                since,
                lost: Instant::now(),
                retry_at: None,
            };
        }
        self.down.notify_one();
    }

    /// The live connection couldn't open. `retry_at` is when it is tried again, if the server
    /// couldn't be reached.
    pub(crate) fn live_failed(&self, retry_at: Option<SystemTime>) {
        if let Connection::Down { retry_at: held, .. } = &mut self.now().live {
            *held = retry_at;
        }
        self.failed.notify_one();
        self.tell();
    }

    /// The live connection is open. The app hears nothing yet: the caller wakes the loop to catch
    /// up, which says that it syncs, and then how that went.
    pub(crate) fn live_open(&self) {
        let mut now = self.now();
        now.live = Connection::Up {
            since: Instant::now(),
            was_down: match now.live {
                Connection::Down { since, .. } => Some(since),
                Connection::Up { was_down, .. } => was_down,
            },
        };
    }

    /// The transport has no live connection, so there is none to be without.
    pub(crate) fn live_unavailable(&self) {
        self.now().live = Connection::Up {
            since: Instant::now(),
            was_down: None,
        };
        self.tell();
    }

    /// Tells the app of a live connection that stays down for [`UNSAID`], and of what requests then
    /// show of the server. It never returns.
    pub(crate) async fn watch(&self) -> Infallible {
        tokio::select! {
            never = self.tell_in_time() => never,
            never = self.tell_of_requests() => never,
            never = self.check_server() => never,
        }
    }

    async fn tell_in_time(&self) -> Infallible {
        loop {
            self.down.notified().await;
            let live = self.now().live;
            if let Connection::Down { since, .. } = live {
                tokio::time::sleep_until(since + UNSAID).await;
                self.tell();
            }
        }
    }

    /// One that ends while the live connection is down may say whether the server can be reached.
    async fn tell_of_requests(&self) -> Infallible {
        loop {
            self.session.request_ended().await;
            // Once it is open, the loop says how things are when it has caught up.
            if matches!(self.now().live, Connection::Down { .. }) {
                self.tell();
            }
        }
    }

    /// When the live connection can't open and no request has ended since it was lost, makes one:
    /// only that tells a server that can't be reached from a network that blocks WebSockets.
    async fn check_server(&self) -> Infallible {
        loop {
            self.failed.notified().await;
            let is_unknown = {
                let now = self.now();
                match now.live {
                    // While the loop syncs, or waits to, its own requests say.
                    Connection::Down {
                        lost,
                        retry_at: Some(_),
                        ..
                    } if now.sync == Some(SyncStatus::Idle) => {
                        self.session.answered_since(lost).is_none()
                    }
                    _ => false,
                }
            };
            if is_unknown {
                self.session.check_server().await;
            }
        }
    }

    /// Tells the observer how things are, unless that is what it last heard.
    fn tell(&self) {
        let status = {
            let mut now = self.now();
            let status = match now.sync.clone() {
                // All is synced, but new mail may not be heard of.
                Some(SyncStatus::Idle) => self.when_synced(now.live),
                Some(status) => status,
                None => return,
            };
            if now.told.as_ref() == Some(&status) {
                return;
            }
            now.told = Some(status.clone());
            status
        };
        self.observer.status(status);
    }

    fn when_synced(&self, live: Connection) -> SyncStatus {
        match live {
            Connection::Down {
                since,
                lost,
                retry_at,
            } if since.elapsed() >= UNSAID => match retry_at {
                Some(retry_at) if self.session.answered_since(lost) == Some(false) => {
                    SyncStatus::Offline { retry_at }
                }
                _ => SyncStatus::Connecting,
            },
            _ => SyncStatus::Idle,
        }
    }

    fn now(&self) -> MutexGuard<'_, Now> {
        self.now.lock().unwrap_or_else(|e| e.into_inner())
    }
}
