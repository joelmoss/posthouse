//! What every request handler shares, and the settings it is built from.

use crate::auth::limits::{Limiter, Limits};
use sqlx::PgPool;
use std::sync::Arc;
use url::Url;
use webauthn_rs::prelude::{Webauthn, WebauthnBuilder, WebauthnError};

/// Settings that differ between the local stack and production.
#[derive(Clone, Debug)]
pub struct Settings {
    /// The passkey domain: `posthouse.email` in production.
    pub rp_id: String,
    /// The website's own address, which passkeys made in a browser carry.
    pub origin: Url,
    /// How many failed sign-ins are allowed before the server makes callers wait.
    pub limits: Limits,
}

impl Default for Settings {
    /// The local stack.
    fn default() -> Self {
        Self {
            rp_id: "localhost".into(),
            origin: Url::parse("http://localhost:8080").expect("a valid URL"),
            limits: Limits::default(),
        }
    }
}

impl Settings {
    /// `POSTHOUSE_RP_ID`, `POSTHOUSE_ORIGIN`, and the failed sign-ins allowed
    /// in 15 minutes, `POSTHOUSE_GUESSES_PER_ADDRESS` and
    /// `POSTHOUSE_GUESSES_PER_IP`. Each falls back to the local stack's value.
    pub fn from_env() -> Result<Self, Box<dyn std::error::Error>> {
        let mut settings = Self::default();
        if let Ok(rp_id) = std::env::var("POSTHOUSE_RP_ID") {
            settings.rp_id = rp_id;
        }
        if let Ok(origin) = std::env::var("POSTHOUSE_ORIGIN") {
            settings.origin = Url::parse(&origin)?;
        }
        if let Ok(count) = std::env::var("POSTHOUSE_GUESSES_PER_ADDRESS") {
            settings.limits.per_address = count.parse()?;
        }
        if let Ok(count) = std::env::var("POSTHOUSE_GUESSES_PER_IP") {
            settings.limits.per_ip = count.parse()?;
        }
        Ok(settings)
    }
}

#[derive(Clone)]
pub struct AppState {
    pub db: PgPool,
    pub webauthn: Arc<Webauthn>,
    pub limiter: Arc<Limiter>,
}

impl AppState {
    pub fn new(db: PgPool, settings: Settings) -> Result<Self, WebauthnError> {
        let webauthn = WebauthnBuilder::new(&settings.rp_id, &settings.origin)?
            .rp_name("Posthouse")
            .build()?;
        Ok(Self {
            db,
            webauthn: Arc::new(webauthn),
            limiter: Arc::new(Limiter::new(settings.limits)),
        })
    }
}
