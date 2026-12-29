//! The admin pages: the audit trail, the job queue, Reviews, sending and Suppressed addresses, for
//! Posthouse's staff (docs/adr/0029).
//!
//! They are served on a Unix socket of their own, never on a port, so nothing
//! outside this machine can reach them, and neither can the public website.
//! `tailscale serve` passes on requests from the tailnet, and says who each is
//! from in `Tailscale-User-Login`, after removing any such header the browser
//! sent. Only root, which tailscaled runs as, and the server's own user may
//! connect to the socket, so no other process can make that header up.
//!
//! To add a page, add its routes to [`router`] and a link to the navigation in
//! `web/templates/admin/layout.html`. A change is made as [`Operator::acting`].

mod audit;
mod jobs;
mod reviews;
mod sending;
mod suppressed;

use axum::Router;
use axum::extract::{DefaultBodyLimit, Request, State};
use axum::http::header::{
    CACHE_CONTROL, CONTENT_SECURITY_POLICY, CONTENT_TYPE, HeaderName, REFERRER_POLICY,
};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::net::unix::SocketAddr;
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use url::{Host, Url};

use crate::audit::{Acting, Actor, Caller, names_an_address};
use crate::http::logged;
use crate::state::AppState;
use crate::web::{BODY_LIMIT, PageError, from_own_page, look};

/// Who the request is from, set by `tailscale serve`.
const LOGIN: &str = "tailscale-user-login";
/// The address it came from on the tailnet, set by `tailscale serve`.
const FORWARDED_FOR: &str = "x-forwarded-for";

/// Where the admin pages are served, and to whom.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    /// The Unix socket to listen on.
    pub socket: PathBuf,
    /// The pages' address in the browser, such as
    /// `https://mx1.example.ts.net:8443`, which every post must come from.
    pub origin: String,
    /// The Tailscale logins allowed in.
    pub logins: Vec<String>,
}

impl Settings {
    /// `POSTHOUSE_ADMIN_SOCKET`, `POSTHOUSE_ADMIN_ORIGIN` and
    /// `POSTHOUSE_ADMIN_LOGINS`, separated by commas, each read through `var`.
    /// With none of them the pages are off. With only some it is an error, so
    /// a missing list of logins is never taken for an open door.
    pub fn from_vars(var: impl Fn(&str) -> Option<String>) -> Result<Option<Self>, String> {
        let set = |name: &str| {
            var(name)
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
        };
        let (socket, origin, logins) = match (
            set("POSTHOUSE_ADMIN_SOCKET"),
            set("POSTHOUSE_ADMIN_ORIGIN"),
            set("POSTHOUSE_ADMIN_LOGINS"),
        ) {
            (None, None, None) => return Ok(None),
            (Some(socket), Some(origin), Some(logins)) => (socket, origin, logins),
            _ => {
                return Err("set all of POSTHOUSE_ADMIN_SOCKET, POSTHOUSE_ADMIN_ORIGIN and POSTHOUSE_ADMIN_LOGINS, or none to turn the pages off".into());
            }
        };
        let origin = Url::parse(&origin)
            .ok()
            .filter(|url| matches!(url.scheme(), "https" | "http"))
            .ok_or("POSTHOUSE_ADMIN_ORIGIN isn't a web address, such as https://mx1.example.ts.net:8443")?
            .origin()
            .ascii_serialization();
        let logins: Vec<String> = logins
            .split(',')
            .map(str::trim)
            .filter(|login| !login.is_empty())
            .map(str::to_owned)
            .collect();
        if logins.is_empty() {
            return Err("POSTHOUSE_ADMIN_LOGINS names nobody".into());
        }
        Ok(Some(Self {
            socket: socket.into(),
            origin,
            logins,
        }))
    }
}

/// Someone allowed to use the admin pages, and the request they made.
#[derive(Clone, Debug)]
pub struct Operator {
    login: String,
    caller: Caller,
}

impl Operator {
    /// Them, making a change for this reason. The actor names who as well as
    /// why, since more than one person may be allowed in.
    pub fn acting(&self, reason: &str) -> Acting<'_> {
        Actor::Operator(format!("{}: {reason}", self.login)).by(&self.caller)
    }
}

/// The longest reason for a change, in characters.
const REASON_LENGTH: usize = 200;

/// What is wrong with the reason someone gave for a change, if anything. This
/// is what to say when there is none.
fn wrong_with_reason(reason: &str, blank: &str) -> Option<String> {
    if reason.is_empty() {
        Some(blank.to_owned())
    } else if reason.chars().count() > REASON_LENGTH {
        Some(format!("Keep the reason to {REASON_LENGTH} characters."))
    } else if reason.chars().any(char::is_control) {
        Some("Keep the reason to one line of plain text.".to_owned())
    } else {
        None
    }
}

/// How the pages write a time, as Postgres's `to_char` takes it. Each is in UTC.
const TIMES: &str = "FMDD Mon YYYY, HH24:MI:SS";

/// Who made a change and why, from its entry in the audit trail.
fn who_and_why(actor: Option<&str>) -> &str {
    match actor {
        Some(actor) => actor.strip_prefix("operator: ").unwrap_or(actor),
        None => "The audit trail doesn't say.",
    }
}

/// The same, for a reason to do with somebody's mail, which can't name them.
fn wrong_with_reason_about_mail(reason: &str, blank: &str) -> Option<String> {
    wrong_with_reason(reason, blank).or_else(|| {
        names_an_address(reason).then(|| {
            "Give a reason with no address in it, since the audit trail keeps it.".to_owned()
        })
    })
}

/// The server the pages are about, as far as the commands on them go: each must be for it, and for
/// no other.
#[derive(Clone, Copy, Debug)]
struct Server {
    /// Whether it is the local stack's, and so not production's or a restore drill's.
    local: bool,
}

impl Server {
    /// The one whose pages are at this address.
    fn at(origin: &str) -> Self {
        let local = Url::parse(origin).is_ok_and(|url| match url.host() {
            Some(Host::Domain(name)) => name == "localhost" || name.ends_with(".localhost"),
            Some(Host::Ipv4(ip)) => ip.is_loopback(),
            Some(Host::Ipv6(ip)) => ip.is_loopback(),
            None => false,
        });
        Self { local }
    }

    /// What runs an operator command.
    fn operator(self) -> &'static str {
        match self.local {
            true => "bin/dev operator",
            false => "bin/operator",
        }
    }

    /// What prints the outbound Postfix's log.
    fn log(self) -> &'static str {
        match self.local {
            true => "bin/dev logs --follow=false outbound",
            false => "sudo journalctl -u posthouse-postfix-outbound",
        }
    }

    /// The same, with the time in UTC on every line.
    fn timed_log(self) -> &'static str {
        match self.local {
            true => "bin/dev logs --follow=false --timestamps outbound",
            false => "sudo journalctl -u posthouse-postfix-outbound --utc -o short-iso",
        }
    }

    /// What says whether the outbound Postfix is running, and what it says if so.
    fn running(self) -> (&'static str, &'static str) {
        match self.local {
            true => (
                "docker compose -f infra/local/compose.yml exec outbound postfix status",
                "is running",
            ),
            false => ("systemctl is-active posthouse-postfix-outbound", "active"),
        }
    }

    /// What runs `grep` on the server.
    fn grep(self) -> &'static str {
        match self.local {
            true => "docker compose -f infra/local/compose.yml exec outbound grep",
            false => "sudo grep",
        }
    }

    /// Every folder where the outbound Postfix keeps a message it has yet to deliver.
    fn queue(self) -> &'static str {
        match self.local {
            true => "/var/spool/postfix/{incoming,active,deferred,hold}",
            false => "/var/spool/postfix-outbound/{incoming,active,deferred,hold}",
        }
    }
}

const NOBODY: PageError = PageError::new(
    StatusCode::FORBIDDEN,
    "Tailscale didn't say who you are. Open this page from a device that is signed in to Tailscale as you: a tagged device belongs to nobody.",
);
const NOT_ALLOWED: PageError = PageError::new(
    StatusCode::FORBIDDEN,
    "You aren't one of the people allowed to use these pages.",
);
const ANOTHER_SITE: PageError =
    PageError::new(StatusCode::FORBIDDEN, "That form came from another site.");

/// The header's value, if the request has exactly one.
fn only<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    let mut values = headers.get_all(name).iter();
    let value = values.next()?.to_str().ok()?;
    values.next().is_none().then_some(value)
}

/// Who the request is from, if they may make it.
fn admit(request: &Request, settings: &Settings) -> Result<Operator, PageError> {
    let headers = request.headers();
    let (Some(login), Some(ip)) = (
        only(headers, LOGIN),
        only(headers, FORWARDED_FOR).and_then(|ip| ip.parse().ok()),
    ) else {
        tracing::info!("refused a request for the admin pages that doesn't say who it is from");
        return Err(NOBODY);
    };
    if !settings
        .logins
        .iter()
        .any(|allowed| allowed.eq_ignore_ascii_case(login))
    {
        tracing::info!("refused a request for the admin pages from someone not allowed");
        return Err(NOT_ALLOWED);
    }
    let safe = matches!(*request.method(), Method::GET | Method::HEAD);
    if !safe && !from_own_page(headers, &settings.origin) {
        return Err(ANOTHER_SITE);
    }
    Ok(Operator {
        login: login.to_owned(),
        caller: Caller::new(ip, headers),
    })
}

/// Lets in only the people allowed, and keeps what they see out of other
/// sites' frames and out of caches.
async fn guard(
    State(settings): State<Arc<Settings>>,
    mut request: Request,
    next: Next,
) -> Response {
    let mut response = match admit(&request, &settings) {
        Ok(operator) => {
            let extensions = request.extensions_mut();
            extensions.insert(operator);
            extensions.insert(Server::at(&settings.origin));
            next.run(request).await
        }
        Err(refusal) => refusal.into_response(),
    };
    let headers = response.headers_mut();
    headers
        .entry(CACHE_CONTROL)
        .or_insert(HeaderValue::from_static("no-store"));
    let always: [(HeaderName, &'static str); 2] = [
        (
            CONTENT_SECURITY_POLICY,
            "default-src 'none'; style-src 'self'; img-src 'self'; form-action 'self'; base-uri 'none'; frame-ancestors 'none'",
        ),
        // Not no-referrer, which would make browsers send a post's Origin as
        // null.
        (REFERRER_POLICY, "same-origin"),
    ];
    for (name, value) in always {
        headers.insert(name, HeaderValue::from_static(value));
    }
    response
}

/// The admin pages. Nothing on them is served to a request [`guard`] refuses.
pub fn router(state: AppState, settings: Settings) -> Router {
    logged(
        Router::new()
            .route("/", get(async || Redirect::to("/audit")))
            .route("/audit", get(audit::page))
            .route("/jobs", get(jobs::list))
            .route("/jobs/{id}", get(jobs::page))
            .route("/jobs/{id}/run-again", post(jobs::run_again))
            .route("/reviews", get(reviews::list))
            .route("/reviews/{id}", get(reviews::page))
            .route("/reviews/{id}/{decision}", post(reviews::decide))
            .route("/sending", get(sending::list))
            .route("/sending/{name}", get(sending::page))
            .route("/sending/{name}/{choice}", post(sending::settle))
            .route("/suppressed", get(suppressed::list))
            .route("/suppressed/{id}/clear", post(suppressed::clear))
            .route("/assets/admin.css", get(stylesheet))
            .merge(look())
            .fallback(async || {
                PageError::new(StatusCode::NOT_FOUND, "There's no page at that address.")
            })
            .layer(DefaultBodyLimit::max(BODY_LIMIT))
            .layer(middleware::from_fn_with_state(Arc::new(settings), guard))
            .with_state(state),
    )
}

async fn stylesheet() -> impl IntoResponse {
    (
        [
            (CONTENT_TYPE, "text/css; charset=utf-8"),
            (CACHE_CONTROL, "no-cache"),
        ],
        include_str!("../../../../web/assets/admin.css"),
    )
}

/// Serves the admin pages until `stopping` turns true, if the environment sets
/// them up.
pub fn start(
    state: &AppState,
    mut stopping: watch::Receiver<bool>,
) -> Result<Option<JoinHandle<()>>, Box<dyn std::error::Error>> {
    let Some(settings) = Settings::from_vars(|name| std::env::var(name).ok())? else {
        tracing::info!("the admin pages are off: no POSTHOUSE_ADMIN_* settings");
        return Ok(None);
    };
    let listener = Listener::bind(&settings.socket)
        .map_err(|error| format!("{}: {error}", settings.socket.display()))?;
    tracing::info!("serving the admin pages on {}", settings.socket.display());
    let app = router(state.clone(), settings);
    Ok(Some(tokio::spawn(async move {
        let stopped = async move {
            let _ = stopping.wait_for(|stop| *stop).await;
        };
        // It never returns an error: a failed accept is tried again.
        let _ = axum::serve(listener, app)
            .with_graceful_shutdown(stopped)
            .await;
    })))
}

/// A Unix socket that takes connections only from root and the user this
/// server runs as. Its folder shuts everyone else out in production already
/// (`RuntimeDirectoryMode` in the service). This check doesn't depend on the
/// folder.
pub struct Listener {
    socket: UnixListener,
    own_uid: u32,
}

impl Listener {
    /// Listens at `path`, in place of a socket a stopped server left there.
    pub fn bind(path: &Path) -> std::io::Result<Self> {
        let left_over = std::fs::symlink_metadata(path)
            .is_ok_and(|found| found.file_type().is_socket())
            && std::os::unix::net::UnixStream::connect(path)
                .is_err_and(|error| error.kind() == std::io::ErrorKind::ConnectionRefused);
        if left_over {
            std::fs::remove_file(path)?;
        }
        let socket = UnixListener::bind(path)?;
        let own_uid = std::fs::symlink_metadata(path)?.uid();
        Ok(Self { socket, own_uid })
    }
}

/// Whether a process running as `uid` may connect. The server's own user can
/// already change the database directly, so letting it in gives nothing away.
fn may_connect(uid: u32, own_uid: u32) -> bool {
    uid == 0 || uid == own_uid
}

impl axum::serve::Listener for Listener {
    type Io = UnixStream;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (UnixStream, SocketAddr) {
        loop {
            let (stream, address) = axum::serve::Listener::accept(&mut self.socket).await;
            match stream.peer_cred() {
                Ok(peer) if may_connect(peer.uid(), self.own_uid) => return (stream, address),
                Ok(peer) => tracing::info!(
                    uid = peer.uid(),
                    "refused a connection to the admin pages from another user"
                ),
                Err(error) => tracing::info!(
                    %error,
                    "refused a connection to the admin pages from an unknown user"
                ),
            }
        }
    }

    fn local_addr(&self) -> std::io::Result<SocketAddr> {
        self.socket.local_addr()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_root_and_the_server_s_own_user_may_connect() {
        assert!(may_connect(0, 999));
        assert!(may_connect(999, 999));
        // Such as Caddy's user, or Postfix's.
        assert!(!may_connect(998, 999));
    }
}
