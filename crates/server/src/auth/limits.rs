//! Making callers wait after too many failed sign-ins, counted for each
//! recovery address and each IP address. Counts live in memory: there is one
//! server, and a restart only forgets them.

use crate::problem::Problem;
use axum::extract::{ConnectInfo, FromRequestParts};
use axum::http::request::Parts;
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::Mutex;
use std::time::{Duration, Instant};

#[derive(Clone, Debug)]
pub struct Limits {
    /// Failed sign-ins allowed for one recovery address in each window.
    pub per_address: u32,
    /// Failed sign-ins allowed from one IP address in each window.
    pub per_ip: u32,
    pub window: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            per_address: 10,
            per_ip: 30,
            window: Duration::from_secs(15 * 60),
        }
    }
}

/// What failures are counted against.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Key {
    Address(String),
    Ip(IpAddr),
}

struct Window {
    started: Instant,
    failures: u32,
}

pub struct Limiter {
    limits: Limits,
    windows: Mutex<HashMap<Key, Window>>,
}

impl Limiter {
    pub fn new(limits: Limits) -> Self {
        Self {
            limits,
            windows: Mutex::new(HashMap::new()),
        }
    }

    fn limit(&self, key: &Key) -> u32 {
        match key {
            Key::Address(_) => self.limits.per_address,
            Key::Ip(_) => self.limits.per_ip,
        }
    }

    /// Starts a sign-in attempt, counting it as a failure until `forgive` says
    /// it succeeded. Counting it now, under the lock, means guesses sent at
    /// once can't all slip in before any of them fails. Refuses, with how long
    /// to wait, if any of the keys has used up its failures for the window.
    pub fn attempt(&self, keys: &[Key]) -> Result<(), Problem> {
        let now = Instant::now();
        let mut windows = self.windows.lock().expect("limiter lock");
        let wait = keys
            .iter()
            .filter_map(|key| {
                let window = windows.get(key)?;
                let ends = window.started + self.limits.window;
                (now < ends && window.failures >= self.limit(key)).then(|| ends - now)
            })
            .max();
        if let Some(wait) = wait {
            // Round up, so a caller who waits as told is let in.
            return Err(Problem::rate_limited(wait.as_secs() + 1));
        }
        for key in keys {
            let window = windows.entry(key.clone()).or_insert(Window {
                started: now,
                failures: 0,
            });
            if now >= window.started + self.limits.window {
                *window = Window {
                    started: now,
                    failures: 0,
                };
            }
            window.failures += 1;
        }
        Ok(())
    }

    /// Takes back an attempt that succeeded.
    pub fn forgive(&self, keys: &[Key]) {
        let mut windows = self.windows.lock().expect("limiter lock");
        for key in keys {
            if let Some(window) = windows.get_mut(key) {
                window.failures = window.failures.saturating_sub(1);
            }
        }
    }

    /// Forgets windows that have ended, so the map doesn't grow for ever.
    pub fn prune(&self) {
        let now = Instant::now();
        self.windows
            .lock()
            .expect("limiter lock")
            .retain(|_, window| now < window.started + self.limits.window);
    }
}

/// The caller's IP address. Behind Caddy, on this machine, it is the last
/// entry Caddy added to `X-Forwarded-For`; from anywhere else that header
/// could say anything, so the connection's own address is used.
pub struct ClientIp(pub IpAddr);

impl<S: Send + Sync> FromRequestParts<S> for ClientIp {
    type Rejection = Problem;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Problem> {
        let ConnectInfo(peer) = ConnectInfo::<SocketAddr>::from_request_parts(parts, state)
            .await
            .map_err(|_| Problem::internal("no connection info: serve with connect info"))?;
        if !peer.ip().is_loopback() {
            return Ok(Self(peer.ip()));
        }
        let forwarded = parts
            .headers
            .get_all("x-forwarded-for")
            .iter()
            .filter_map(|value| value.to_str().ok())
            .flat_map(|value| value.split(','))
            .filter_map(|ip| ip.trim().parse().ok())
            .next_back();
        Ok(Self(forwarded.unwrap_or(peer.ip())))
    }
}
