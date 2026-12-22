//! Signing in, before there is an engine: passkey or password, each ending
//! in a token pair (sync spec, section 2). `Auth` keeps nothing on disk. It
//! also says whether a new sign-in may open the store an earlier one left.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use posthouse_protocol::{
    Assertion, NewDevice, PasskeyOptions, PasskeySignIn, PasswordSignIn, TokenPair,
};
use tokio::runtime::Handle;
use uuid::Uuid;

use crate::engine::{EngineError, STORE_FILE, runtime, time_after};
use crate::store::{self, Store};
use crate::sync::AppVersion;
use crate::sync::client::{Api, Failure};
use crate::sync::transport::{ReqwestTransport, Transport};

/// The wait a `429` with no `Retry-After` asks for.
const TRY_LATER: Duration = Duration::from_secs(60);

/// The store an earlier sign-in left, to whoever has just signed in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KeptStore {
    /// `Engine::open` may go ahead: the store is this User's, or there is
    /// none. Or it can't be read, which `Engine::open` will say.
    Usable,
    /// It is another User's, and deleting it loses whatever the server
    /// hasn't got. These are its Mailboxes' primary addresses.
    SomeoneElses { addresses: Vec<String> },
}

pub struct Auth {
    api: Arc<Api>,
    handle: Handle,
    /// The challenge `passkey_begin` got, which `passkey_finish` answers.
    challenge: Mutex<Option<Uuid>>,
}

impl Auth {
    pub fn new(server_url: &str, app: AppVersion) -> Result<Auth, EngineError> {
        let transport = ReqwestTransport::new(server_url).map_err(EngineError::bug)?;
        Ok(Auth::with_transport(
            app,
            Arc::new(transport),
            runtime()?.handle().clone(),
        ))
    }

    /// `new`, with the transport and runtime given.
    pub fn with_transport(app: AppVersion, transport: Arc<dyn Transport>, runtime: Handle) -> Auth {
        Auth {
            api: Arc::new(Api::new(transport, &app)),
            handle: runtime,
            challenge: Mutex::new(None),
        }
    }

    /// The WebAuthn options the system's passkey sheet needs.
    pub async fn passkey_begin(&self) -> Result<PasskeyOptions, EngineError> {
        let api = Arc::clone(&self.api);
        let options = self.run(async move { api.passkey_begin().await }).await?;
        *self.challenge() = Some(options.challenge_id);
        Ok(options)
    }

    fn challenge(&self) -> std::sync::MutexGuard<'_, Option<Uuid>> {
        self.challenge.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Signs in with the assertion the passkey sheet returned for the last
    /// `passkey_begin`. The challenge is kept until the server accepts or
    /// refuses it, so a call that got no answer can be tried again.
    pub async fn passkey_finish(
        &self,
        assertion: Assertion,
        device: NewDevice,
    ) -> Result<TokenPair, EngineError> {
        let challenge_id = (*self.challenge())
            .ok_or_else(|| EngineError::bug("passkey_finish without passkey_begin"))?;
        let api = Arc::clone(&self.api);
        let body = PasskeySignIn {
            challenge_id,
            credential: assertion,
            device,
        };
        let answer = self
            .run(async move { api.passkey_finish(&body).await })
            .await;
        if matches!(answer, Ok(_) | Err(EngineError::SignedOut)) {
            let mut challenge = self.challenge();
            // Unless a new `passkey_begin` replaced it meanwhile.
            if *challenge == Some(challenge_id) {
                *challenge = None;
            }
        }
        answer
    }

    /// Signs in with a sign-in address and password. A wrong one fails with
    /// `SignedOut`; too many tries fail with `TryLater`.
    pub async fn sign_in_password(
        &self,
        sign_in_address: String,
        password: String,
        device: NewDevice,
    ) -> Result<TokenPair, EngineError> {
        let api = Arc::clone(&self.api);
        let body = PasswordSignIn {
            sign_in_address,
            password,
            device,
        };
        self.run(async move { api.sign_in_password(&body).await })
            .await
    }

    /// Whose store `data_dir` holds, for the User `tokens` has just signed
    /// in. The app asks before it opens an engine, and before it keeps the
    /// tokens: a store may hold work that exists nowhere else, and only its
    /// own User may see it. With no store there it sends nothing.
    ///
    /// A store from a newer engine fails with `StoreTooNew`.
    pub async fn kept_store(
        &self,
        data_dir: &Path,
        tokens: &TokenPair,
    ) -> Result<KeptStore, EngineError> {
        let path = data_dir.join(STORE_FILE);
        let read = move || -> store::Result<_> {
            if !path.try_exists()? {
                return Ok((None, Vec::new()));
            }
            let store = Store::open(&path)?;
            Ok((store.last_me()?, store.mailboxes()?))
        };
        let read = self.handle.spawn_blocking(read).await;
        let (last, mailboxes) = match read.map_err(|_| EngineError::bug("reading the store"))? {
            Ok(kept) => kept,
            Err(error @ store::Error::TooNew { .. }) => return Err(error.into()),
            Err(_) => return Ok(KeptStore::Usable),
        };
        if last.is_none() && mailboxes.is_empty() {
            return Ok(KeptStore::Usable);
        }

        let api = Arc::clone(&self.api);
        let access_token = tokens.access_token.clone();
        let me = self.run(async move { api.me(&access_token).await }).await?;
        let own = match last {
            Some(last) => last.user_id == me.user.id,
            // From before stores said whose they are: a Mailbox this User
            // can open too says it is theirs.
            None => mailboxes
                .iter()
                .any(|kept| me.mailboxes.iter().any(|m| m.id == kept.id)),
        };
        if own {
            return Ok(KeptStore::Usable);
        }
        Ok(KeptStore::SomeoneElses {
            addresses: mailboxes
                .into_iter()
                .filter_map(|mailbox| mailbox.primary_address)
                .collect(),
        })
    }

    /// Signs out a Device that signed in but never opened an engine, so it
    /// isn't left on the website's list. It touches no store.
    pub async fn sign_out(&self, tokens: &TokenPair) -> Result<(), EngineError> {
        let api = Arc::clone(&self.api);
        let access_token = tokens.access_token.clone();
        self.run(async move { api.sign_out(&access_token).await })
            .await
    }

    /// Runs a call on the engine's runtime, which `reqwest` needs, whatever
    /// runs the caller.
    async fn run<T: Send + 'static>(
        &self,
        call: impl Future<Output = Result<T, Failure>> + Send + 'static,
    ) -> Result<T, EngineError> {
        self.handle
            .spawn(call)
            .await
            .map_err(|_| EngineError::bug("the call's task failed"))?
            .map_err(|failure| match failure {
                // Too many tries, on a sign-in.
                Failure::Busy {
                    status: 429,
                    retry_after,
                } => EngineError::TryLater {
                    retry_at: time_after(SystemTime::now(), retry_after.unwrap_or(TRY_LATER)),
                },
                failure => EngineError::from(failure),
            })
    }
}
