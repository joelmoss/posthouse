//! Signing in with the sign-in address and a password, the fallback for a
//! Device without a passkey. Passwords are hashed with Argon2id at the
//! `argon2` crate's defaults (OWASP's current advice), off the request threads.

use argon2::Argon2;
use argon2::password_hash::{PasswordHasher, PasswordVerifier};
use axum::Json;
use axum::extract::State;
use serde::Deserialize;
use std::sync::OnceLock;
use tokio::sync::Semaphore;
use uuid::Uuid;

use super::limits::Key;
use super::tokens::{NewDevice, TokenPair};
use crate::audit::{self, Caller, FailedSignIn};
use crate::problem::{ApiJson, Problem};
use crate::state::AppState;

/// How many passwords may be hashed or checked at once. Each takes about
/// 19 MiB and a core for a moment, so a burst of sign-ins or sign-ups waits
/// its turn rather than exhausting the server.
const CHECKS_AT_ONCE: usize = 4;

/// Turns at hashing or checking a password, shared by every request.
static CHECKS: Semaphore = Semaphore::const_new(CHECKS_AT_ONCE);

/// The longest sign-in address the database allows.
const MAX_ADDRESS_LENGTH: usize = 254;

fn argon2_hash(password: &[u8]) -> String {
    Argon2::default()
        .hash_password(password)
        .expect("Argon2 hashes any password")
        .to_string()
}

/// Hashes a password, in PHC string form, for storing on a User.
pub async fn hash_password(password: &str) -> String {
    let turn = CHECKS
        .acquire()
        .await
        .expect("the semaphore is never closed");
    let password = password.to_owned();
    tokio::task::spawn_blocking(move || {
        // Held until the hash is made, even if the caller has gone.
        let _turn = turn;
        argon2_hash(password.as_bytes())
    })
    .await
    .expect("the hashing task")
}

/// What a password is checked against when there is no real hash.
static DUMMY: OnceLock<String> = OnceLock::new();

fn dummy() -> &'static str {
    DUMMY.get_or_init(|| argon2_hash(b"no password matches this"))
}

/// Makes the dummy hash before the server takes sign-ins, so the first one
/// for an unknown address isn't slower than the rest.
pub fn prepare() {
    dummy();
}

/// Checks a password against a stored hash. With no hash (no such User, or
/// one without a password) it checks against a dummy one, so the time taken
/// never tells a caller which sign-in addresses exist.
async fn verify_password(password: &str, stored: Option<String>) -> bool {
    let turn = CHECKS
        .acquire()
        .await
        .expect("the semaphore is never closed");
    let password = password.to_owned();
    tokio::task::spawn_blocking(move || {
        // Held until the check ends, even if the caller has gone.
        let _turn = turn;
        let (hash, real) = match stored {
            Some(hash) => (hash, true),
            None => (dummy().to_owned(), false),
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
    sign_in_address: String,
    password: String,
    device: NewDevice,
}

pub async fn sign_in(
    State(state): State<AppState>,
    caller: Caller,
    ApiJson(request): ApiJson<PasswordSignIn>,
) -> Result<Json<TokenPair>, Problem> {
    request.device.check()?;
    let user_id = check(&state, &caller, &request.sign_in_address, &request.password).await?;
    let mut tx = state.db.begin().await?;
    let pair = request
        .device
        .sign_in(&mut tx, user_id, Uuid::now_v7(), &caller)
        .await?;
    tx.commit().await?;
    Ok(Json(pair))
}

/// Checks a sign-in address and password, for the app or the website, and
/// counts a wrong guess against both the address and the caller, and in the
/// audit trail of the User with that address, if there is one. Returns the
/// User they belong to. Refuses with `sign-in-failed`, `rate-limited`, or
/// `bad-request` for an address too long to be anyone's.
pub(crate) async fn check(
    state: &AppState,
    caller: &Caller,
    typed_address: &str,
    password: &str,
) -> Result<Uuid, Problem> {
    // As sign-up stores it: only ASCII letters are lowercased.
    let address = typed_address.trim().to_ascii_lowercase();
    // No User's address is longer, and the limiter keeps what it is given.
    if address.chars().count() > MAX_ADDRESS_LENGTH {
        return Err(Problem::bad_request());
    }
    let keys = [Key::SignInAddress(address.clone()), Key::ip(caller.ip)];
    let attempt = state.limiter.attempt(&keys)?;

    let user = sqlx::query!(
        "SELECT id, password_hash FROM users WHERE sign_in_address = $1",
        address
    )
    .fetch_optional(&state.db)
    .await?;
    // Always verify, against a dummy hash if need be, before looking at
    // whether there is a User: the time taken must not say.
    let stored = user.as_ref().and_then(|user| user.password_hash.clone());
    let verified = verify_password(password, stored).await;
    match user {
        Some(user) if verified => Ok(user.id),
        _ => {
            attempt.keep();
            audit::record_failed_sign_in(&state.db, caller, FailedSignIn::Address(&address))
                .await?;
            Err(Problem::sign_in_failed())
        }
    }
}
