//! Signing in, before there is an engine: passkey or password, each ending
//! in a token pair (sync spec, section 2). `Auth` keeps nothing on disk.

use std::sync::{Arc, Mutex};

use posthouse_protocol::{
    Assertion, NewDevice, PasskeyOptions, PasskeySignIn, PasswordSignIn, TokenPair,
};
use tokio::runtime::Handle;
use uuid::Uuid;

use crate::engine::{EngineError, runtime};
use crate::sync::AppVersion;
use crate::sync::client::{Api, Failure};
use crate::sync::transport::{ReqwestTransport, Transport};

pub struct Auth {
    api: Arc<Api>,
    handle: Handle,
    /// The challenge `passkey_begin` got, which `passkey_finish` answers.
    challenge: Mutex<Option<Uuid>>,
}

impl Auth {
    pub fn new(server_url: &str, app: AppVersion) -> Result<Auth, EngineError> {
        let transport = ReqwestTransport::new(server_url).map_err(|e| EngineError::Bug {
            reason: e.to_string(),
        })?;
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
        *self.challenge.lock().unwrap_or_else(|e| e.into_inner()) = Some(options.challenge_id);
        Ok(options)
    }

    /// Signs in with the assertion the passkey sheet returned for the last
    /// `passkey_begin`.
    pub async fn passkey_finish(
        &self,
        assertion: Assertion,
        device: NewDevice,
    ) -> Result<TokenPair, EngineError> {
        let challenge_id = self
            .challenge
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            .ok_or_else(|| EngineError::Bug {
                reason: "passkey_finish without passkey_begin".into(),
            })?;
        let api = Arc::clone(&self.api);
        let body = PasskeySignIn {
            challenge_id,
            credential: assertion,
            device,
        };
        self.run(async move { api.passkey_finish(&body).await })
            .await
    }

    /// Signs in with a sign-in address and password. A wrong one, or too
    /// many tries, fails with `SignedOut`.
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

    /// Runs a call on the engine's runtime, which `reqwest` needs, whatever
    /// runs the caller.
    async fn run<T: Send + 'static>(
        &self,
        call: impl Future<Output = Result<T, Failure>> + Send + 'static,
    ) -> Result<T, EngineError> {
        self.handle
            .spawn(call)
            .await
            .map_err(|_| EngineError::Bug {
                reason: "the call's task failed".into(),
            })?
            .map_err(EngineError::from)
    }
}
