//! Making callers wait after too many failed sign-ins, counted for each
//! sign-in address and each IP address. Counts live in memory: there is one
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
    /// Failed sign-ins allowed for one sign-in address in each window.
    pub per_sign_in_address: u32,
    /// Failed sign-ins allowed from one IP address in each window.
    pub per_ip: u32,
    /// Passkey sign-ins begun from one IP address in each window, failed or
    /// not: each one stores a challenge.
    pub passkey_begins_per_ip: u32,
    /// Sign-ups from one IP address in each window, whatever their outcome:
    /// each one hashes a password.
    pub sign_ups_per_ip: u32,
    pub window: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            per_sign_in_address: 10,
            per_ip: 30,
            passkey_begins_per_ip: 60,
            sign_ups_per_ip: 20,
            window: Duration::from_secs(15 * 60),
        }
    }
}

/// What attempts are counted against.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Key {
    SignInAddress(String),
    Ip(IpAddr),
    PasskeyBegin(IpAddr),
    SignUp(IpAddr),
}

impl Key {
    /// Failed sign-ins from the caller.
    pub fn ip(ip: IpAddr) -> Self {
        Self::Ip(caller(ip))
    }

    /// Sign-ups from the caller.
    pub fn sign_up(ip: IpAddr) -> Self {
        Self::SignUp(caller(ip))
    }

    /// Passkey sign-ins begun by the caller.
    pub fn passkey_begin(ip: IpAddr) -> Self {
        Self::PasskeyBegin(caller(ip))
    }
}

/// Who the caller is, for counting. One IPv6 connection usually has a whole
/// /64 to pick addresses from, so the block counts as one caller.
fn caller(ip: IpAddr) -> IpAddr {
    match ip.to_canonical() {
        ip @ IpAddr::V4(_) => ip,
        IpAddr::V6(v6) => {
            let block = u128::from(v6) & !((1u128 << 64) - 1);
            IpAddr::V6(block.into())
        }
    }
}

/// A sign-in attempt, counted as a failure as it starts. Unless `keep` says
/// it failed, it is taken back when dropped: on success, and on errors that
/// were ours rather than a wrong guess.
pub struct Attempt<'a> {
    limiter: &'a Limiter,
    keys: Vec<Key>,
    kept: bool,
}

impl Attempt<'_> {
    /// Keeps the attempt counted.
    pub fn keep(mut self) {
        self.kept = true;
    }
}

impl Drop for Attempt<'_> {
    fn drop(&mut self) {
        if !self.kept {
            self.limiter.forgive(&self.keys);
        }
    }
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
            Key::SignInAddress(_) => self.limits.per_sign_in_address,
            Key::Ip(_) => self.limits.per_ip,
            Key::PasskeyBegin(_) => self.limits.passkey_begins_per_ip,
            Key::SignUp(_) => self.limits.sign_ups_per_ip,
        }
    }

    /// Starts an attempt, counting it now, under the lock, so that guesses
    /// sent at once can't all slip in before any of them fails. Refuses, with
    /// how long to wait, if any of the keys has used up its attempts for the
    /// window.
    pub fn attempt(&self, keys: &[Key]) -> Result<Attempt<'_>, Problem> {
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
        Ok(Attempt {
            limiter: self,
            keys: keys.to_vec(),
            kept: false,
        })
    }

    fn forgive(&self, keys: &[Key]) {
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
        // An IPv4 address arrives written as IPv6 on a socket listening on
        // `[::]`, so is put back first.
        let peer = peer.ip().to_canonical();
        if !peer.is_loopback() {
            return Ok(Self(peer));
        }
        let forwarded = parts
            .headers
            .get_all("x-forwarded-for")
            .iter()
            .filter_map(|value| value.to_str().ok())
            .flat_map(|value| value.split(','))
            .filter_map(|ip| ip.trim().parse().ok())
            .next_back();
        Ok(Self(forwarded.unwrap_or(peer)))
    }
}
