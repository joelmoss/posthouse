//! Signing in, before there is an engine: passkey or password, each ending
//! in a token pair (sync spec, section 2). `Auth` never keeps the tokens. It
//! also says whether a new sign-in may open the store an earlier one left, and
//! tells the store who signed in.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use posthouse_protocol::{
    Assertion, MailboxSummary, NewDevice, PasskeyOptions, PasskeySignIn, PasswordSignIn, TokenPair,
};
use tokio::runtime::Handle;
use uuid::Uuid;

use crate::engine::{EngineError, STORE_FILE, runtime, time_after};
use crate::store::{self, LastMe, Store};
use crate::sync::AppVersion;
use crate::sync::client::{Api, Failure};
use crate::sync::transport::{ReqwestTransport, Transport};

/// The wait a `429` with no `Retry-After` asks for.
const TRY_LATER: Duration = Duration::from_secs(60);

/// The store an earlier sign-in left, to the User who has just signed in,
/// `user_id`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KeptStore {
    /// The store is this User's, or was empty or missing. `Engine::open` may go
    /// ahead, with `EngineConfig::user_id` set to them.
    Usable { user_id: Uuid },
    /// It is another User's, and deleting it loses whatever the server
    /// hasn't got. These are its Mailboxes' primary addresses.
    SomeoneElses {
        user_id: Uuid,
        addresses: Vec<String>,
    },
    /// There is a store, but it can't be read, or doesn't say whose it is. It
    /// may be anyone's, and may read next time.
    Unreadable { user_id: Uuid },
}

/// A store an earlier sign-in left, open, and what it says of its owner.
struct Kept {
    store: Store,
    last: Option<LastMe>,
    mailboxes: Vec<MailboxSummary>,
}

impl Kept {
    fn read(path: &Path) -> store::Result<Kept> {
        let store = Store::open(path)?;
        Ok(Kept {
            last: store.last_me()?,
            mailboxes: store.mailboxes()?,
            store,
        })
    }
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
    /// own User may see it.
    ///
    /// A store that is theirs, or empty, or not there yet, is told their User and the server's
    /// History before this answers. If the server is restored before the store's first sync, the
    /// refresh can then name the History the tokens are from, and the store is kept.
    ///
    /// A store another connection has locked is waited for, for a few
    /// seconds. A store from a newer engine fails with `StoreTooNew`.
    pub async fn kept_store(
        &self,
        data_dir: &Path,
        tokens: &TokenPair,
    ) -> Result<KeptStore, EngineError> {
        let path = data_dir.join(STORE_FILE);
        let kept = self
            .blocking(move || {
                if !path.try_exists()? {
                    return Ok(None);
                }
                Kept::read(&path).map(Some)
            })
            .await?;
        if let Err(error @ store::Error::TooNew { .. }) = kept {
            return Err(error.into());
        }

        let api = Arc::clone(&self.api);
        let access_token = tokens.access_token.clone();
        let me = self.run(async move { api.me(&access_token).await }).await?;
        let user_id = me.user.id;
        let kept = match kept {
            Ok(Some(kept)) => kept,
            Ok(None) => {
                let data_dir = data_dir.to_owned();
                self.blocking(move || {
                    std::fs::create_dir_all(&data_dir)?;
                    Kept::read(&data_dir.join(STORE_FILE))
                })
                .await??
            }
            Err(_) => return Ok(KeptStore::Unreadable { user_id }),
        };
        let theirs = match kept.last {
            // Nobody's: everything a store holds is in a Mailbox. A sign-in that went no further
            // leaves one, with its User recorded.
            _ if kept.mailboxes.is_empty() => true,
            Some(last) if last.user_id == user_id => true,
            Some(_) => {
                return Ok(KeptStore::SomeoneElses {
                    user_id,
                    addresses: kept
                        .mailboxes
                        .into_iter()
                        .filter_map(|mailbox| mailbox.primary_address)
                        .collect(),
                });
            }
            // From before stores said whose they are. It is this User's only if they can open every
            // Mailbox in it.
            None => {
                let listed = |id| me.mailboxes.iter().any(|m| m.id == id);
                kept.mailboxes.iter().all(|kept| listed(kept.id))
            }
        };
        if !theirs {
            return Ok(KeptStore::Unreadable { user_id });
        }
        // Each Mailbox keeps the History it was synced in, so one from before a restore still
        // resyncs.
        let history = me.history;
        let store = kept.store;
        let told = self
            .blocking(move || store.write(move |w| w.set_last_me(LastMe { user_id, history })))
            .await?;
        match told {
            Ok(()) => Ok(KeptStore::Usable { user_id }),
            Err(_) => Ok(KeptStore::Unreadable { user_id }),
        }
    }

    /// Runs what waits on the store's files away from the runtime's tasks.
    async fn blocking<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> store::Result<T> + Send + 'static,
    ) -> Result<store::Result<T>, EngineError> {
        self.handle
            .spawn_blocking(work)
            .await
            .map_err(|_| EngineError::bug("reading the store panicked"))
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
