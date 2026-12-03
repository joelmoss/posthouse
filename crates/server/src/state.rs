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
    /// The local stack, behind the Mac's Caddy at `posthouse.localhost`.
    fn default() -> Self {
        Self {
            rp_id: "posthouse.localhost".into(),
            origin: Url::parse("https://posthouse.localhost").expect("a valid URL"),
            limits: Limits::default(),
        }
    }
}

impl Settings {
    /// `POSTHOUSE_RP_ID`, `POSTHOUSE_ORIGIN`, and the failed sign-ins allowed
    /// in 15 minutes, `POSTHOUSE_GUESSES_PER_SIGN_IN_ADDRESS` and
    /// `POSTHOUSE_GUESSES_PER_IP`. Each falls back to the local stack's value.
    pub fn from_env() -> Result<Self, Box<dyn std::error::Error>> {
        let mut settings = Self::default();
        match std::env::var("POSTHOUSE_RP_ID") {
            Ok(rp_id) => settings.rp_id = rp_id,
            Err(_) => tracing::warn!(
                "POSTHOUSE_RP_ID is not set: using {}, so passkeys only work locally",
                settings.rp_id
            ),
        }
        match std::env::var("POSTHOUSE_ORIGIN") {
            Ok(origin) => settings.origin = Url::parse(&origin)?,
            Err(_) => tracing::warn!(
                "POSTHOUSE_ORIGIN is not set: using {}, so passkeys only work locally",
                settings.origin
            ),
        }
        if let Ok(count) = std::env::var("POSTHOUSE_GUESSES_PER_SIGN_IN_ADDRESS") {
            settings.limits.per_sign_in_address = count.parse()?;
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
    /// Signed in as `posthouse_audit_prune`, the only role that may add and
    /// drop the audit trail's month partitions. The same as `db` on the local
    /// stack, whose role is a superuser.
    pub audit_db: PgPool,
    pub webauthn: Arc<Webauthn>,
    pub limiter: Arc<Limiter>,
    /// The website's origin, such as `https://posthouse.email`, which its own
    /// pages send with every post.
    pub website_origin: Arc<str>,
}

impl AppState {
    pub fn new(db: PgPool, settings: Settings) -> Result<Self, WebauthnError> {
        crate::auth::password::prepare();
        let webauthn = WebauthnBuilder::new(&settings.rp_id, &settings.origin)?
            .rp_name("Posthouse")
            .build()?;
        Ok(Self {
            audit_db: db.clone(),
            db,
            webauthn: Arc::new(webauthn),
            limiter: Arc::new(Limiter::new(settings.limits)),
            website_origin: settings.origin.origin().ascii_serialization().into(),
        })
    }
}
