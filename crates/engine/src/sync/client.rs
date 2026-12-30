//! Typed calls to the API, the `Posthouse-App` header, and the token pair
//! with its refreshes (sync spec, sections 1, 2 and 10).

use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, TryLockError, Weak};
use std::task::{Context, Poll, ready};
use std::time::{Duration, SystemTime};

use posthouse_protocol::{
    Action, ActionResults, Actions, Changes, Labels, Me, Messages, PasskeyOptions, PasskeySignIn,
    PasswordSignIn, Platform, Problem, Refresh, TokenPair,
};
use serde::Serialize;
use serde::de::DeserializeOwned;
use tokio::runtime::Handle;
use tokio::sync::{Notify, watch};
use tokio::time::Instant;
use tracing::instrument::WithSubscriber;
use uuid::Uuid;

use super::transport::{
    BoxFuture, LiveAnswer, LiveSocket, Method, Request, Response, Streamed, Transport,
};
use crate::engine::{Ending, LONGEST_RETRY, Stop, TokenStore};

/// How long before its access token expires a pair is refreshed.
const REFRESH_MARGIN: Duration = Duration::from_secs(5 * 60);

/// How long the server has to answer `check_server`: the person waits to hear that they're offline.
const CHECK_TIMEOUT: Duration = Duration::from_secs(5);

/// How long the server's access tokens last (sync spec, section 2).
const ACCESS_LIFETIME: Duration = Duration::from_secs(60 * 60);

/// How long a refresh may take. The server lets a refresh token whose
/// answer was lost be sent again for 60 seconds after its first use (sync
/// spec, section 2); after that, sending it again revokes the Device. Two
/// tries of 15 seconds both reach the server well inside that.
const REFRESH_TIMEOUT: Duration = Duration::from_secs(15);

/// How often a pair the `TokenStore` couldn't keep is offered again while
/// the engine sends nothing. Before each request it is offered anyway.
const SAVE_RETRY: Duration = Duration::from_secs(30);

/// How long a download may take. One cut off resumes with `Range`.
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// How long a raw message's upload may go on with none of it sent. A slow one takes as long as it
/// needs.
const UPLOAD_STALL: Duration = Duration::from_secs(60);

/// The app and its version, sent as `Posthouse-App` on every request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppVersion {
    pub platform: Platform,
    /// Such as `1.4.0`.
    pub version: String,
    /// Such as `212`.
    pub build: String,
}

impl AppVersion {
    /// The header's value, such as `mac 1.4.0 (212)`.
    pub fn header(&self) -> String {
        let platform = match self.platform {
            Platform::Mac => "mac",
            Platform::Ios => "ios",
        };
        format!("{platform} {} ({})", self.version, self.build)
    }
}

/// Why a call failed, sorted by what the engine does about it. None carries
/// mail content: only problem types, statuses and what failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Failure {
    /// No answer.
    Offline(String),
    /// `429`, `503` or another `5xx`: wait for `Retry-After`, or back off.
    Busy {
        status: u16,
        retry_after: Option<Duration>,
    },
    /// `401 unauthorized`, still, after a refresh.
    Unauthorized,
    /// `401 sign-in-failed`.
    SignInFailed,
    /// `401 device-revoked`.
    Revoked,
    /// `401 sign-in-again`: the server was restored, and no longer knows the
    /// refresh token. Or the pair belongs to someone other than the store's
    /// User. Either way the store is kept.
    SignInAgain,
    /// `404 not-found`.
    NotFound,
    /// `410 changes-expired`.
    ChangesExpired,
    /// `413 too-large`: the server takes no message of this size.
    TooLarge(Box<Problem>),
    /// `426`.
    UpgradeRequired,
    /// An Action came to have waited longer than the server remembers it, so it wasn't posted.
    TooOld,
    /// `stop()` was called; not an error.
    Stopped,
    /// This Device has no room for a download.
    DiskFull,
    /// A downloaded raw message didn't match its hash: downloading it again won't change that. Or
    /// `422 hash-mismatch`: the server didn't get an upload as it was sent.
    HashMismatch,
    /// Something that shouldn't happen: a `400`, an answer the engine can't
    /// read, a store that failed.
    Bug(String),
}

impl Failure {
    /// Why this ends the sign-in, if it does.
    pub(crate) fn signs_out(&self) -> Option<Ending> {
        match self {
            Failure::Revoked => Some(Ending::Revoked),
            Failure::SignInAgain => Some(Ending::SignInAgain),
            _ => None,
        }
    }

    /// The failure an answer of this status and problem is.
    fn from_response(response: &Response) -> Failure {
        let problem: Option<Problem> = serde_json::from_slice(&response.body).ok();
        let name = problem.as_ref().and_then(|p| p.name());
        // Followed as given, as section 10 says, but never past a day, so a
        // huge value can't stall sync for good or overflow a clock.
        let retry_after = response
            .header("retry-after")
            .and_then(|value| value.trim().parse::<u64>().ok())
            .map(|seconds| Duration::from_secs(seconds).min(LONGEST_RETRY));
        if let (413, Some("too-large"), Some(problem)) = (response.status, name, &problem) {
            return Failure::TooLarge(Box::new(problem.clone()));
        }
        match (response.status, name) {
            (401, Some("device-revoked")) => Failure::Revoked,
            (401, Some("sign-in-again")) => Failure::SignInAgain,
            (401, Some("sign-in-failed")) => Failure::SignInFailed,
            (401, _) => Failure::Unauthorized,
            (404, _) => Failure::NotFound,
            (410, Some("changes-expired")) => Failure::ChangesExpired,
            (422, Some("hash-mismatch")) => Failure::HashMismatch,
            (426, _) => Failure::UpgradeRequired,
            (status @ (429 | 500..=599), _) => Failure::Busy {
                status,
                retry_after,
            },
            (status, Some(name)) => Failure::Bug(format!("{status} {name}")),
            (status, None) => Failure::Bug(format!("status {status}")),
        }
    }
}

/// The calls outside a [`Session`]: sign-in, refresh, and what a new sign-in
/// does with its access token before there is an engine.
pub(crate) struct Api {
    transport: Arc<dyn Transport>,
    app: String,
    /// When the last request ended, and whether the server answered it with anything but a `5xx`.
    last: Mutex<Option<(Instant, bool)>>,
    /// A request ended.
    ended: Notify,
}

impl Api {
    pub(crate) fn new(transport: Arc<dyn Transport>, app: &AppVersion) -> Api {
        Api {
            transport,
            app: app.header(),
            last: Mutex::new(None),
            ended: Notify::new(),
        }
    }

    /// Notes whether a request got an answer of this status, or none.
    fn note(&self, status: Option<u16>) {
        let is_answered = status.is_some_and(|status| status < 500);
        *self.last.lock().unwrap_or_else(|e| e.into_inner()) = Some((Instant::now(), is_answered));
        self.ended.notify_one();
    }

    fn request(&self, method: Method, path: String) -> Request {
        Request {
            method,
            path,
            query: Vec::new(),
            headers: vec![("posthouse-app".into(), self.app.clone())],
            body: None,
            timeout: None,
            stall: None,
        }
    }

    fn post<B: Serialize>(&self, path: &str, body: &B) -> Result<Request, Failure> {
        let mut request = self.request(Method::Post, path.into());
        let body = serde_json::to_vec(body).map_err(|_| Failure::Bug("encoding".into()))?;
        request.body = Some(body);
        Ok(request)
    }

    /// Sends the request, and turns an error status into a [`Failure`].
    async fn send(&self, request: Request) -> Result<Response, Failure> {
        let path = request.path.clone();
        let answer = self.transport.send(request).await;
        self.note(answer.as_ref().ok().map(|response| response.status));
        let response = answer.map_err(|e| Failure::Offline(e.0))?;
        // The Mailbox is there, and hasn't the raw message asked about.
        let not_uploaded = response.status == 404 && response.header("upload-offset").is_some();
        if response.status >= 400 && !not_uploaded {
            let failure = Failure::from_response(&response);
            tracing::debug!(%path, status = response.status, ?failure, "request failed");
            return Err(failure);
        }
        Ok(response)
    }

    /// Sends a download, and turns an error status into a [`Failure`].
    async fn download(&self, request: Request) -> Result<Streamed, Failure> {
        let path = request.path.clone();
        let answer = self.transport.download(request).await;
        self.note(answer.as_ref().ok().map(|answer| answer.status));
        let answer = answer.map_err(|e| Failure::Offline(e.0))?;
        if answer.status >= 400 {
            let response = answer.collect().await.map_err(|e| Failure::Offline(e.0))?;
            let failure = Failure::from_response(&response);
            tracing::debug!(%path, status = response.status, ?failure, "download failed");
            return Err(failure);
        }
        Ok(answer)
    }

    pub(crate) async fn passkey_begin(&self) -> Result<PasskeyOptions, Failure> {
        let request = self.request(Method::Post, "/v1/auth/passkey/begin".into());
        read(&self.send(request).await?)
    }

    pub(crate) async fn passkey_finish(&self, body: &PasskeySignIn) -> Result<TokenPair, Failure> {
        let request = self.post("/v1/auth/passkey/finish", body)?;
        read(&self.send(request).await?)
    }

    pub(crate) async fn sign_in_password(
        &self,
        body: &PasswordSignIn,
    ) -> Result<TokenPair, Failure> {
        let request = self.post("/v1/auth/password", body)?;
        read(&self.send(request).await?)
    }

    /// Opens the live connection, or nothing if the transport has none. A
    /// refusal is a [`Failure`], as a request's would be.
    async fn live(&self, request: Request) -> Result<Option<LiveSocket>, Failure> {
        let answer = self
            .transport
            .live(request)
            .await
            .map_err(|e| Failure::Offline(e.0))?;
        match answer {
            LiveAnswer::Open(socket) => Ok(Some(socket)),
            LiveAnswer::Unavailable => Ok(None),
            LiveAnswer::Refused(response) if response.status >= 400 => {
                let failure = Failure::from_response(&response);
                tracing::debug!(
                    status = response.status,
                    ?failure,
                    "live connection refused"
                );
                Err(failure)
            }
            LiveAnswer::Refused(response) => Err(Failure::Bug(format!(
                "the live connection answered status {}",
                response.status
            ))),
        }
    }

    pub(crate) async fn me(&self, access_token: &str) -> Result<Me, Failure> {
        let request = self.request(Method::Get, "/v1/me".into());
        read(&self.send(signed(request, access_token)).await?)
    }

    pub(crate) async fn sign_out(&self, access_token: &str) -> Result<(), Failure> {
        let request = self.request(Method::Post, "/v1/auth/sign-out".into());
        self.send(signed(request, access_token)).await.map(|_| ())
    }

    async fn refresh(&self, body: &Refresh) -> Result<TokenPair, Failure> {
        let mut request = self.post("/v1/auth/refresh", body)?;
        request.timeout = Some(REFRESH_TIMEOUT);
        read(&self.send(request).await?)
    }
}

/// Reads a JSON answer. A body that doesn't match is a bug; the error says
/// where, never what it found, since that could be mail.
fn read<T: DeserializeOwned>(response: &Response) -> Result<T, Failure> {
    serde_json::from_slice(&response.body).map_err(|e| {
        Failure::Bug(format!(
            "unreadable answer ({:?} at line {} column {})",
            e.classify(),
            e.line(),
            e.column()
        ))
    })
}

/// The token pair, kept fresh.
struct Current {
    pair: TokenPair,
    /// Whether the `TokenStore` has kept `pair`.
    saved: bool,
    /// When its access token expires, on tokio's clock.
    expires: Instant,
}

impl Current {
    fn new(pair: TokenPair) -> Current {
        // The pair names a wall-clock time; the engine waits on tokio's
        // clock, so the time left is measured once, now, and is never more
        // than a whole lifetime. An expiry that looks past or within the
        // refresh margin, or can't be read, is the Device's clock
        // disagreeing with the server's: the token is taken to last its
        // whole lifetime from now, or every request would refresh first. If
        // it really has expired, the server answers `401` and the engine
        // refreshes.
        let left = humantime::parse_rfc3339(&pair.access_expires_at)
            .ok()
            .and_then(|at| at.duration_since(SystemTime::now()).ok())
            .filter(|left| *left > REFRESH_MARGIN);
        if left.is_none() {
            tracing::warn!("access token expiry looks near or can't be read; assuming an hour");
        }
        Current {
            expires: Instant::now() + left.map_or(ACCESS_LIFETIME, |l| l.min(ACCESS_LIFETIME)),
            pair,
            saved: true,
        }
    }
}

/// Whether pairs may still go to the `TokenStore`.
#[derive(Default)]
struct Saving {
    /// The sign-in has ended, for good.
    stopped: bool,
}

/// The signed-in calls: each carries the access token, which is refreshed a
/// few minutes before it expires and after a `401 unauthorized`.
pub(crate) struct Session {
    /// Itself, for a refresh to hold.
    own: Weak<Session>,
    api: Api,
    current: Mutex<Current>,
    /// The history in the last `/v1/me`, which a refresh names, so a server
    /// that was restored can tell a token it lost from one it revoked.
    history: Mutex<Option<Uuid>>,
    /// Held while a refresh is on its way, so there is only ever one. It
    /// keeps the last refresh's outcome for those who waited on it.
    refreshing: tokio::sync::Mutex<Result<(), Failure>>,
    /// How many refreshes have finished.
    refreshes: AtomicU64,
    /// How many callers' refreshes haven't.
    unfinished: watch::Sender<usize>,
    token_store: Arc<dyn TokenStore>,
    /// Held while the `TokenStore` saves, so saves reach it one at a time,
    /// in order, and an older pair never lands after a newer one. `current`
    /// isn't held meanwhile, so a slow Keychain doesn't hold up requests.
    saving: Mutex<Saving>,
    /// Told when a new pair couldn't be saved, for `keep_saving`.
    save_failed: Notify,
}

/// Counts a refresh as unfinished until it is dropped, even by a panic.
struct Unfinished(Arc<Session>);

impl Unfinished {
    fn new(session: Arc<Session>) -> Unfinished {
        session.unfinished.send_modify(|count| *count += 1);
        Unfinished(session)
    }
}

impl Drop for Unfinished {
    fn drop(&mut self) {
        self.0.unfinished.send_modify(|count| *count -= 1);
    }
}

/// A refresh that goes on as a task of its own if it is dropped before it has ended.
struct ToItsEnd(Option<BoxFuture<Result<(), Failure>>>);

impl Future for ToItsEnd {
    type Output = Result<(), Failure>;

    fn poll(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        let Some(refresh) = &mut self.0 else {
            return Poll::Pending;
        };
        let outcome = ready!(refresh.as_mut().poll(context));
        self.0 = None;
        Poll::Ready(outcome)
    }
}

impl Drop for ToItsEnd {
    fn drop(&mut self) {
        // Without a runtime, as once the engine itself has gone, nothing can go on.
        if let (Some(refresh), Ok(runtime)) = (self.0.take(), Handle::try_current()) {
            runtime.spawn(refresh.with_current_subscriber());
        }
    }
}

impl Session {
    /// `history` is the one in the last `/v1/me` the store saw.
    pub(crate) fn new(
        api: Api,
        pair: TokenPair,
        history: Option<Uuid>,
        token_store: Arc<dyn TokenStore>,
    ) -> Arc<Session> {
        Arc::new_cyclic(|own| Session {
            own: Weak::clone(own),
            api,
            current: Mutex::new(Current::new(pair)),
            history: Mutex::new(history),
            refreshing: tokio::sync::Mutex::new(Ok(())),
            refreshes: AtomicU64::new(0),
            unfinished: watch::Sender::new(0),
            token_store,
            saving: Mutex::default(),
            save_failed: Notify::new(),
        })
    }

    fn current(&self) -> (String, Instant) {
        let current = self.current.lock().unwrap_or_else(|e| e.into_inner());
        (current.pair.access_token.clone(), current.expires)
    }

    /// Swaps the refresh token for a new pair, unless the access token
    /// `stale` has already been replaced. A caller that waited for another's
    /// refresh that failed shares its failure, so a `429` isn't answered
    /// with more refreshes. The new pair goes to the `TokenStore` before
    /// anything uses it.
    ///
    /// It goes on though its caller is dropped, as when a download is cancelled. The server has let
    /// go of the old token by the time it answers, so an answer that nobody took would end the
    /// sign-in, and the store with it.
    async fn refresh(&self, stale: &str) -> Result<(), Failure> {
        let unfinished = Unfinished::new(self.own.upgrade().ok_or(Failure::Stopped)?);
        let stale = stale.to_owned();
        let refresh = async move { unfinished.0.refresh_in_turn(&stale).await };
        ToItsEnd(Some(Box::pin(refresh))).await
    }

    /// Returns once no refresh is under way.
    pub(crate) async fn refreshed(&self) {
        let _ = self
            .unfinished
            .subscribe()
            .wait_for(|count| *count == 0)
            .await;
    }

    /// [`Session::refresh`], once any other that is under way has ended.
    async fn refresh_in_turn(&self, stale: &str) -> Result<(), Failure> {
        let before = self.refreshes.load(Ordering::SeqCst);
        let mut last = self.refreshing.lock().await;
        if self.refreshes.load(Ordering::SeqCst) != before
            && let Err(failure) = &*last
        {
            return Err(failure.clone());
        }
        let outcome = self.refresh_now(stale).await;
        *last = outcome.clone();
        self.refreshes.fetch_add(1, Ordering::SeqCst);
        outcome
    }

    async fn refresh_now(&self, stale: &str) -> Result<(), Failure> {
        let refresh_token = {
            let current = self.current.lock().unwrap_or_else(|e| e.into_inner());
            if current.pair.access_token != stale {
                return Ok(());
            }
            current.pair.refresh_token.clone()
        };
        let refresh = Refresh {
            refresh_token,
            history: *self.history.lock().unwrap_or_else(|e| e.into_inner()),
        };
        // With no answer, the server may have used the token anyway, so the
        // same token goes again at once, inside the server's grace, rather
        // than after the loop's backoff.
        let answer = match self.api.refresh(&refresh).await {
            Err(Failure::Offline(_)) => self.api.refresh(&refresh).await,
            answer => answer,
        };
        let pair = match answer {
            Ok(pair) => pair,
            // A `401` that doesn't say why, which the server never sends for
            // a refresh. Only `device-revoked` may cost the store.
            Err(Failure::Unauthorized) => return Err(Failure::SignInAgain),
            // With no History named, the server can't tell a token it revoked from one a restore
            // lost, and says revoked for both.
            Err(Failure::Revoked) if refresh.history.is_none() => {
                return Err(Failure::SignInAgain);
            }
            Err(failure) => return Err(failure),
        };
        tracing::info!(device_id = %pair.device_id, "refreshed the token pair");
        let saving = self.saving.lock().unwrap_or_else(|e| e.into_inner());
        if saving.stopped {
            // The `TokenStore` may hold the next sign-in's pair by now.
            return Err(Failure::Stopped);
        }
        let saved = match self.token_store.save(pair.clone()) {
            Ok(()) => true,
            Err(error) => {
                // Once per pair: the retries log only at debug, so a
                // Keychain locked all night doesn't fill the logs.
                tracing::warn!(%error, "couldn't save the token pair; will try again");
                false
            }
        };
        let mut current = Current::new(pair);
        current.saved = saved;
        *self.current.lock().unwrap_or_else(|e| e.into_inner()) = current;
        if !saved {
            // Only now, with the pair in place, so `keep_saving` finds it.
            self.save_failed.notify_one();
        }
        Ok(())
    }

    /// While the engine runs, tries again every `SAVE_RETRY` to save a pair
    /// the `TokenStore` couldn't keep, so an idle engine keeps it too. A
    /// pair left unsaved by an earlier run is tried too. Ends once `stop` is
    /// told; the run then tries one last time, once nothing can refresh.
    pub(crate) async fn keep_saving(&self, stop: &Notify) {
        loop {
            if self.saved() {
                tokio::select! {
                    () = stop.notified() => return,
                    () = self.save_failed.notified() => continue,
                }
            }
            tokio::select! {
                () = stop.notified() => return,
                () = tokio::time::sleep(SAVE_RETRY) => {}
            }
            self.retry_save();
        }
    }

    fn saved(&self) -> bool {
        self.current.lock().unwrap_or_else(|e| e.into_inner()).saved
    }

    /// Tries again to save a pair the `TokenStore` couldn't keep, waiting
    /// for a save already on its way.
    pub(crate) fn retry_save(&self) {
        let saving = self.saving.lock().unwrap_or_else(|e| e.into_inner());
        self.save_unsaved(&saving);
    }

    /// Offers no pair to the `TokenStore` again, not even one from a refresh still on its way: the
    /// app is about to delete the pair it holds, and may then keep another sign-in's. It waits for a
    /// save under way, which calls out to the app, so the caller must hold nothing a save needs.
    pub(crate) fn stop_saving(&self) {
        self.saving
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .stopped = true;
    }

    /// Before a request: tries again to save an unsaved pair, unless a save
    /// is already on its way. The request goes ahead either way, so a slow
    /// Keychain doesn't hold it up.
    fn retry_save_before_sending(&self) {
        let saving = match self.saving.try_lock() {
            Ok(saving) => saving,
            Err(TryLockError::Poisoned(e)) => e.into_inner(),
            Err(TryLockError::WouldBlock) => return,
        };
        self.save_unsaved(&saving);
    }

    /// Saves the pair if it is unsaved, unless saving has stopped. `saving`
    /// is the held lock: no refresh can replace the pair until this ends.
    fn save_unsaved(&self, saving: &MutexGuard<'_, Saving>) {
        if saving.stopped {
            return;
        }
        let pair = {
            let current = self.current.lock().unwrap_or_else(|e| e.into_inner());
            if current.saved {
                return;
            }
            current.pair.clone()
        };
        if let Err(error) = self.token_store.save(pair) {
            tracing::debug!(%error, "still couldn't save the token pair");
            return;
        }
        tracing::info!("saved the token pair at last");
        self.current.lock().unwrap_or_else(|e| e.into_inner()).saved = true;
    }

    /// Sends a signed-in request, refreshing first if the access token is
    /// about to expire, and again, then retrying once, after a `401`.
    async fn send(&self, request: Request) -> Result<Response, Failure> {
        self.send_with(request, None, || true).await
    }

    /// As [`Session::send`], for a sync run: cut off as soon as that is to stop.
    async fn send_until(&self, request: Request, stop: &Stop) -> Result<Response, Failure> {
        self.send_with(request, Some(stop), || true).await
    }

    /// `may_go` is asked right before each try, with nothing to wait for in between: a refresh, or a
    /// Mac that sleeps through one, can take any time. If it says no, this fails with
    /// [`Failure::TooOld`].
    async fn send_with(
        &self,
        request: Request,
        stop: Option<&Stop>,
        may_go: impl Fn() -> bool,
    ) -> Result<Response, Failure> {
        // Only the request itself: a run that stops waits for its refresh.
        let send = async |request: Request, token: &str| {
            if !may_go() {
                return Err(Failure::TooOld);
            }
            let answer = self.api.send(signed(request, token));
            let Some(stop) = stop else {
                return answer.await;
            };
            tokio::select! {
                answer = answer => answer,
                () = stop.stopped() => Err(Failure::Stopped),
            }
        };
        self.retry_save_before_sending();
        let (mut token, expires) = self.current();
        if Instant::now() + REFRESH_MARGIN >= expires {
            self.refresh(&token).await?;
            token = self.current().0;
        }
        match send(request.clone(), &token).await {
            Err(Failure::Unauthorized) => {
                self.refresh(&token).await?;
                let token = self.current().0;
                send(request, &token).await
            }
            answer => answer,
        }
    }

    /// The access token to send, refreshed first if it is about to expire.
    pub(crate) async fn fresh_token(&self) -> Result<String, Failure> {
        self.retry_save_before_sending();
        let (token, expires) = self.current();
        if Instant::now() + REFRESH_MARGIN >= expires {
            self.refresh(&token).await?;
            return Ok(self.current().0);
        }
        Ok(token)
    }

    /// Refreshes the pair after the server refused the access token
    /// `stale`, unless it has been replaced already. It goes through the one
    /// refresh every caller shares.
    pub(crate) async fn refresh_after(&self, stale: &str) -> Result<(), Failure> {
        self.refresh(stale).await
    }

    /// Whether the server answered the last request to end since then, or `None` if none has. The
    /// live connection isn't a request.
    pub(crate) fn answered_since(&self, since: Instant) -> Option<bool> {
        let last = *self.api.last.lock().unwrap_or_else(|e| e.into_inner());
        last.filter(|(at, _)| *at >= since)
            .map(|(_, is_answered)| is_answered)
    }

    /// Returns once a request has ended, or at once if one has since the last call.
    pub(crate) async fn request_ended(&self) {
        self.api.ended.notified().await;
    }

    /// Makes a request only to learn whether the server answers, for `answered_since`. A token that
    /// has expired will do, so it refreshes none.
    pub(crate) async fn check_server(&self) {
        let mut request = self.api.request(Method::Get, "/v1/me".into());
        request.timeout = Some(CHECK_TIMEOUT);
        let _ = self.api.send(signed(request, &self.current().0)).await;
    }

    /// Opens the live connection with this access token, or nothing if the
    /// transport has none. It doesn't refresh: a refusal comes back as
    /// `Unauthorized`.
    pub(crate) async fn live(&self, token: &str) -> Result<Option<LiveSocket>, Failure> {
        let request = self.api.request(Method::Get, "/v1/live".into());
        self.api.live(signed(request, token)).await
    }

    async fn get<T: DeserializeOwned>(
        &self,
        path: String,
        query: Vec<(String, String)>,
        stop: &Stop,
    ) -> Result<T, Failure> {
        let mut request = self.api.request(Method::Get, path);
        request.query = query;
        read(&self.send_until(request, stop).await?)
    }

    pub(crate) async fn me(&self, stop: &Stop) -> Result<Me, Failure> {
        let me: Me = self.get("/v1/me".into(), Vec::new(), stop).await?;
        *self.history.lock().unwrap_or_else(|e| e.into_inner()) = Some(me.history);
        Ok(me)
    }

    pub(crate) async fn labels(&self, mailbox_id: Uuid, stop: &Stop) -> Result<Labels, Failure> {
        self.get(
            format!("/v1/mailboxes/{mailbox_id}/labels"),
            Vec::new(),
            stop,
        )
        .await
    }

    pub(crate) async fn messages(
        &self,
        mailbox_id: Uuid,
        cursor: Option<String>,
        stop: &Stop,
    ) -> Result<Messages, Failure> {
        let query = cursor.map(|c| ("cursor".into(), c)).into_iter().collect();
        self.get(format!("/v1/mailboxes/{mailbox_id}/messages"), query, stop)
            .await
    }

    pub(crate) async fn changes(
        &self,
        mailbox_id: Uuid,
        since: i64,
        history: Uuid,
        cursor: Option<String>,
        stop: &Stop,
    ) -> Result<Changes, Failure> {
        let mut query = vec![
            ("since".into(), since.to_string()),
            ("history".into(), history.to_string()),
        ];
        query.extend(cursor.map(|c| ("cursor".into(), c)));
        self.get(format!("/v1/mailboxes/{mailbox_id}/changes"), query, stop)
            .await
    }

    /// Sends a batch from the Mailbox's outbox. If the server isn't in
    /// `history`, it refuses it with `ChangesExpired`. `may_go` is as for [`Session::send_with`].
    pub(crate) async fn act(
        &self,
        mailbox_id: Uuid,
        history: Uuid,
        actions: Vec<Action>,
        stop: &Stop,
        may_go: impl Fn() -> bool,
    ) -> Result<ActionResults, Failure> {
        let path = format!("/v1/mailboxes/{mailbox_id}/actions");
        let batch = Actions {
            history,
            actions,
            some_results: true,
        };
        let request = self.api.post(&path, &batch)?;
        read(&self.send_with(request, Some(stop), may_go).await?)
    }

    /// How much of an upload the server holds.
    pub(crate) async fn upload_held(
        &self,
        mailbox_id: Uuid,
        hash: &str,
        stop: &Stop,
    ) -> Result<Held, Failure> {
        let path = format!("/v1/mailboxes/{mailbox_id}/raw/{hash}");
        let request = self.api.request(Method::Head, path);
        Ok(held(&self.send_until(request, stop).await?, 200))
    }

    /// Uploads the part of a raw message of `total` bytes that begins at byte `from`. Returns how
    /// much the server holds by then, which may be more or less than it was sent.
    pub(crate) async fn upload_part(
        &self,
        mailbox_id: Uuid,
        hash: &str,
        from: u64,
        part: Vec<u8>,
        total: u64,
        stop: &Stop,
    ) -> Result<Held, Failure> {
        let path = format!("/v1/mailboxes/{mailbox_id}/raw/{hash}");
        let mut request = self.api.request(Method::Put, path);
        request.stall = Some(UPLOAD_STALL);
        let last = (from + part.len() as u64).saturating_sub(1);
        request.headers.extend([
            ("content-type".into(), "message/rfc822".into()),
            (
                "content-range".into(),
                format!("bytes {from}-{last}/{total}"),
            ),
        ]);
        request.body = Some(part);
        Ok(held(&self.send_until(request, stop).await?, 204))
    }

    /// The raw message with this hash, from byte `from` on, as [`Session::download`] gives it.
    pub(crate) async fn raw(
        &self,
        mailbox_id: Uuid,
        hash: &str,
        from: u64,
    ) -> Result<Streamed, Failure> {
        let path = format!("/v1/mailboxes/{mailbox_id}/raw/{hash}");
        self.download(path, from, &format!("\"{hash}\"")).await
    }

    /// What is at `path`, from byte `from` on. Past byte 0 it asks for a `Range`, if the bytes are
    /// still those `tag` names; the answer is `206` with the rest, or `200` with the whole.
    pub(crate) async fn download(
        &self,
        path: String,
        from: u64,
        tag: &str,
    ) -> Result<Streamed, Failure> {
        let mut request = self.api.request(Method::Get, path);
        request.timeout = Some(DOWNLOAD_TIMEOUT);
        if from > 0 {
            request
                .headers
                .push(("range".into(), format!("bytes={from}-")));
            request.headers.push(("if-range".into(), tag.into()));
        }
        // As `send`, but the answer comes as it is downloaded.
        self.retry_save_before_sending();
        let (mut token, expires) = self.current();
        if Instant::now() + REFRESH_MARGIN >= expires {
            self.refresh(&token).await?;
            token = self.current().0;
        }
        match self.api.download(signed(request.clone(), &token)).await {
            Err(Failure::Unauthorized) => {
                self.refresh(&token).await?;
                let token = self.current().0;
                self.api.download(signed(request, &token)).await
            }
            answer => answer,
        }
    }

    pub(crate) async fn sign_out(&self) -> Result<(), Failure> {
        let request = self.api.request(Method::Post, "/v1/auth/sign-out".into());
        self.send(request).await.map(|_| ())
    }
}

/// How much of a raw message the server holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Held {
    All,
    /// This many bytes, from the first on.
    Part(u64),
}

/// What an answer about an upload says of it, `whole` being the status that says it has it all. One
/// that doesn't say how much it has holds nothing that can be counted on.
fn held(answer: &Response, whole: u16) -> Held {
    if answer.status == whole {
        return Held::All;
    }
    let offset = answer.header("upload-offset");
    Held::Part(offset.and_then(|at| at.trim().parse().ok()).unwrap_or(0))
}

fn signed(mut request: Request, token: &str) -> Request {
    request
        .headers
        .push(("authorization".into(), format!("Bearer {token}")));
    request
}
