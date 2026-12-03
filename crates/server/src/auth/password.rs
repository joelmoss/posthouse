//! Signing in with the recovery address and a password, the fallback for a
//! Device without a passkey. Passwords are hashed with Argon2id at the
//! `argon2` crate's defaults (OWASP's current advice), off the request threads.

use argon2::Argon2;
use argon2::password_hash::{PasswordHasher, PasswordVerifier};
use axum::Json;
use axum::extract::State;
use serde::Deserialize;
use std::sync::OnceLock;
use tokio::sync::Semaphore;

use super::limits::{ClientIp, Key};
use super::tokens::{NewDevice, TokenPair, issue_pair};
use crate::problem::{ApiJson, Problem};
use crate::state::AppState;

/// How many password checks may run at once. Each takes about 19 MiB and a
/// core for a moment, so a burst of sign-ins waits its turn rather than
/// exhausting the server.
const CHECKS_AT_ONCE: usize = 4;

fn argon2_hash(password: &[u8]) -> String {
    Argon2::default()
        .hash_password(password)
        .expect("Argon2 hashes any password")
        .to_string()
}

/// Hashes a password, in PHC string form, for storing on a User.
pub async fn hash_password(password: &str) -> String {
    let password = password.to_owned();
    tokio::task::spawn_blocking(move || argon2_hash(password.as_bytes()))
        .await
        .expect("the hashing task")
}

/// Checks a password against a stored hash. With no hash (no such User, or
/// one without a password) it checks against a dummy one, so the time taken
/// never tells a caller which recovery addresses exist.
async fn verify_password(password: &str, stored: Option<String>) -> bool {
    static DUMMY: OnceLock<String> = OnceLock::new();
    static CHECKS: Semaphore = Semaphore::const_new(CHECKS_AT_ONCE);
    let _turn = CHECKS
        .acquire()
        .await
        .expect("the semaphore is never closed");
    let password = password.to_owned();
    tokio::task::spawn_blocking(move || {
        let (hash, real) = match stored {
            Some(hash) => (hash, true),
            None => {
                let dummy = DUMMY.get_or_init(|| argon2_hash(b"no password matches this"));
                (dummy.clone(), false)
            }
        };
        let matches = Argon2::default()
            .verify_password(password.as_bytes(), hash.as_str())
            .is_ok();
        real && matches
    })
    .await
    .expect("the verifying task")
}

#[derive(Deserialize)]
pub struct PasswordSignIn {
    recovery_address: String,
    password: String,
    device: NewDevice,
}

pub async fn sign_in(
    State(state): State<AppState>,
    ClientIp(ip): ClientIp,
    ApiJson(request): ApiJson<PasswordSignIn>,
) -> Result<Json<TokenPair>, Problem> {
    request.device.check()?;
    let address = request.recovery_address.trim().to_lowercase();
    let keys = [Key::Address(address.clone()), Key::Ip(ip)];
    state.limiter.check(&keys)?;

    let user = sqlx::query!(
        "SELECT id, password_hash FROM users WHERE recovery_address = $1",
        address
    )
    .fetch_optional(&state.db)
    .await?;
    // Always verify, against a dummy hash if need be, before looking at
    // whether there is a User: the time taken must not say.
    let stored = user.as_ref().and_then(|user| user.password_hash.clone());
    let verified = verify_password(&request.password, stored).await;
    let user = match user {
        Some(user) if verified => user,
        _ => {
            state.limiter.record_failure(&keys);
            return Err(Problem::sign_in_failed());
        }
    };

    let mut tx = state.db.begin().await?;
    let device_id = request.device.create(&mut tx, user.id).await?;
    let (pair, _) = issue_pair(&mut tx, device_id).await?;
    tx.commit().await?;
    Ok(Json(pair))
}
