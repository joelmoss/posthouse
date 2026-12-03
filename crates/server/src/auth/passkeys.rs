//! Passkeys: registering them, and signing in with one without an address
//! first (docs/adr/0013-passkey-sign-in-without-an-address.md).
//!
//! The server's half of each ceremony waits in `auth_challenges` between its
//! two requests, so a restart can't break one half-way. A challenge is used
//! once, and expires after two minutes.

use axum::Json;
use axum::extract::State;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{Acquire, PgConnection};
use uuid::Uuid;
use webauthn_rs::prelude::{
    CreationChallengeResponse, DiscoverableAuthentication, Passkey, PasskeyRegistration,
    PublicKeyCredential, RegisterPublicKeyCredential,
};
use webauthn_rs_proto::{
    AuthenticationExtensionsClientOutputs, AuthenticatorAssertionResponseRaw,
    RequestRegistrationExtensions, ResidentKeyRequirement,
};

use super::limits::{ClientIp, Key};
use super::tokens::{NewDevice, TokenPair};
use crate::audit::{self, Actor, Caller, Via};
use crate::problem::{ApiJson, Problem};
use crate::state::AppState;

/// How long the phone or Mac has to answer, in milliseconds.
const TIMEOUT_MS: u32 = 120_000;

async fn store_challenge(conn: &mut PgConnection, state: Value) -> sqlx::Result<Uuid> {
    sqlx::query_scalar!(
        "INSERT INTO auth_challenges (state, expires_at)
         VALUES ($1, now() + make_interval(secs => $2)) RETURNING id",
        state,
        f64::from(TIMEOUT_MS) / 1000.0
    )
    .fetch_one(conn)
    .await
}

/// Takes a challenge, so it can't be used again. `None` if there is no such
/// challenge, it has expired, or its state isn't a `T`.
async fn take_challenge<T: DeserializeOwned>(
    conn: &mut PgConnection,
    id: Uuid,
) -> sqlx::Result<Option<T>> {
    let state = sqlx::query!(
        r#"DELETE FROM auth_challenges WHERE id = $1 RETURNING state, expires_at > now() AS "live!""#,
        id
    )
    .fetch_optional(conn)
    .await?;
    Ok(state
        .filter(|row| row.live)
        .and_then(|row| serde_json::from_value(row.state).ok()))
}

/// The User's stored passkeys.
async fn passkeys_of(conn: &mut PgConnection, user_id: Uuid) -> sqlx::Result<Vec<(Uuid, Passkey)>> {
    let rows = sqlx::query!(
        "SELECT id, credential FROM passkeys WHERE user_id = $1",
        user_id
    )
    .fetch_all(conn)
    .await?;
    Ok(rows
        .into_iter()
        .filter_map(|row| Some((row.id, serde_json::from_value(row.credential).ok()?)))
        .collect())
}

#[derive(Serialize, Deserialize)]
struct Registration {
    user_id: Uuid,
    registration: PasskeyRegistration,
}

#[derive(Debug)]
pub enum RegistrationError {
    /// The challenge is unknown, used or expired, or the answer didn't verify.
    Failed,
    /// The passkey can't sign in without an address first, so it would never
    /// work: hardware keys short of storage make these.
    NotDiscoverable,
    Database(sqlx::Error),
}

impl From<sqlx::Error> for RegistrationError {
    fn from(error: sqlx::Error) -> Self {
        Self::Database(error)
    }
}

/// Begins registering a passkey for the User: the options for the browser,
/// and the challenge to finish with. `name` is how the passkey sheet shows the
/// User, such as their sign-in address.
pub async fn begin_registration(
    state: &AppState,
    user_id: Uuid,
    name: &str,
) -> Result<(Uuid, CreationChallengeResponse), RegistrationError> {
    let mut conn = state.db.acquire().await?;
    let existing = passkeys_of(&mut conn, user_id)
        .await?
        .iter()
        .map(|(_, passkey)| passkey.cred_id().clone())
        .collect();
    let (mut options, registration) = state
        .webauthn
        .start_passkey_registration(user_id, name, name, Some(existing))
        .map_err(|_| RegistrationError::Failed)?;

    // Ask for a discoverable passkey, and for the browser to say whether it
    // made one (credProps), so one that isn't can be refused.
    if let Some(selection) = options.public_key.authenticator_selection.as_mut() {
        selection.require_resident_key = true;
        selection.resident_key = Some(ResidentKeyRequirement::Required);
    }
    let extensions = options
        .public_key
        .extensions
        .get_or_insert_with(RequestRegistrationExtensions::default);
    extensions.cred_props = Some(true);

    let stored = serde_json::to_value(Registration {
        user_id,
        registration,
    })
    .map_err(|_| RegistrationError::Failed)?;
    let challenge_id = store_challenge(&mut conn, stored).await?;
    Ok((challenge_id, options))
}

/// Finishes registering a passkey for the User, who must be the one it began
/// for, and is acting through `via`. Refuses a passkey the browser doesn't
/// report as discoverable.
pub async fn finish_registration(
    state: &AppState,
    caller: &Caller,
    challenge_id: Uuid,
    user_id: Uuid,
    via: Via,
    name: &str,
    credential: &RegisterPublicKeyCredential,
) -> Result<Uuid, RegistrationError> {
    // Before the challenge is used up, so the browser can try again.
    let discoverable = credential
        .extensions
        .cred_props
        .as_ref()
        .and_then(|props| props.rk);
    if discoverable != Some(true) {
        return Err(RegistrationError::NotDiscoverable);
    }
    let mut conn = state.db.acquire().await?;
    let Some(Registration {
        user_id: began_for,
        registration,
    }) = take_challenge::<Registration>(&mut conn, challenge_id).await?
    else {
        return Err(RegistrationError::Failed);
    };
    if began_for != user_id {
        return Err(RegistrationError::Failed);
    }
    let passkey = state
        .webauthn
        .finish_passkey_registration(credential, &registration)
        .map_err(|_| RegistrationError::Failed)?;
    let stored = serde_json::to_value(&passkey).map_err(|_| RegistrationError::Failed)?;
    let mut tx = conn.begin().await?;
    audit::act(&mut tx, &Actor::user(user_id, via).by(caller)).await?;
    let id = sqlx::query_scalar!(
        "INSERT INTO passkeys (user_id, credential_id, credential, name)
         VALUES ($1, $2, $3, $4) RETURNING id",
        user_id,
        passkey.cred_id().as_slice(),
        stored,
        name
    )
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(id)
}

#[derive(Serialize)]
pub struct SignInOptions {
    challenge_id: Uuid,
    public_key: PublicKeyOptions,
}

/// The WebAuthn request options the passkey sheet needs, as the sync spec
/// names them.
#[derive(Serialize)]
struct PublicKeyOptions {
    challenge: String,
    rp_id: String,
    timeout_ms: u32,
    user_verification: &'static str,
}

/// Begins a passkey sign-in. Nothing is asked for: the phone or Mac offers its
/// posthouse.email passkey, and the answer says whose it is.
pub async fn begin_sign_in(
    State(state): State<AppState>,
    ClientIp(ip): ClientIp,
) -> Result<Json<SignInOptions>, Problem> {
    // Each one stores a challenge, so they count whether they succeed or not.
    state.limiter.attempt(&[Key::passkey_begin(ip)])?.keep();
    let (options, authentication) = state
        .webauthn
        .start_discoverable_authentication()
        .map_err(Problem::internal)?;
    let stored = json!({ "authentication": authentication });
    let mut conn = state.db.acquire().await?;
    let challenge_id = store_challenge(&mut conn, stored).await?;
    Ok(Json(SignInOptions {
        challenge_id,
        public_key: PublicKeyOptions {
            challenge: URL_SAFE_NO_PAD.encode(&options.public_key.challenge),
            rp_id: options.public_key.rp_id,
            timeout_ms: TIMEOUT_MS,
            user_verification: "required",
        },
    }))
}

#[derive(Deserialize)]
struct SignInState {
    authentication: DiscoverableAuthentication,
}

/// A WebAuthn assertion, each field base64url without padding.
#[derive(Deserialize)]
pub struct Assertion {
    id: String,
    client_data_json: String,
    authenticator_data: String,
    signature: String,
    user_handle: String,
}

impl Assertion {
    fn into_credential(self) -> Option<PublicKeyCredential> {
        let decode = |field: &str| URL_SAFE_NO_PAD.decode(field).ok();
        Some(PublicKeyCredential {
            raw_id: decode(&self.id)?,
            response: AuthenticatorAssertionResponseRaw {
                authenticator_data: decode(&self.authenticator_data)?,
                client_data_json: decode(&self.client_data_json)?,
                signature: decode(&self.signature)?,
                user_handle: Some(decode(&self.user_handle)?),
            },
            extensions: AuthenticationExtensionsClientOutputs::default(),
            type_: "public-key".into(),
            id: self.id,
        })
    }
}

#[derive(Deserialize)]
pub struct PasskeySignIn {
    challenge_id: Uuid,
    credential: Assertion,
    device: NewDevice,
}

pub async fn finish_sign_in(
    State(state): State<AppState>,
    caller: Caller,
    ApiJson(request): ApiJson<PasskeySignIn>,
) -> Result<Json<TokenPair>, Problem> {
    request.device.check()?;
    let device_id = Uuid::now_v7();
    let user_id = sign_in(
        &state,
        &caller,
        Via::Device(device_id),
        request.challenge_id,
        request.credential,
    )
    .await?;
    let mut tx = state.db.begin().await?;
    let pair = request
        .device
        .sign_in(&mut tx, user_id, device_id, &caller)
        .await?;
    tx.commit().await?;
    Ok(Json(pair))
}

/// Checks a passkey sign-in, for the app or the website, and records the
/// passkey's use, by the User acting through `via`, the Device or Website
/// session the sign-in is about to make. Returns the User it signs in.
/// Refuses with `sign-in-failed`, or with `rate-limited` after too many
/// failures from the caller.
pub(crate) async fn sign_in(
    state: &AppState,
    caller: &Caller,
    via: Via,
    challenge_id: Uuid,
    assertion: Assertion,
) -> Result<Uuid, Problem> {
    let attempt = state.limiter.attempt(&[Key::ip(caller.ip)])?;
    let (user_id, passkey_id, passkey) =
        match verify_assertion(state, challenge_id, assertion).await? {
            Verified::Yes {
                user_id,
                passkey_id,
                passkey,
            } => (user_id, passkey_id, *passkey),
            Verified::No { passkey_of } => {
                attempt.keep();
                if let Some(user_id) = passkey_of {
                    audit::record_failed_sign_in(&state.db, caller, user_id);
                }
                return Err(Problem::sign_in_failed());
            }
        };
    let stored = serde_json::to_value(&passkey).map_err(Problem::internal)?;
    let mut tx = audit::begin(&state.db, &Actor::user(user_id, via).by(caller)).await?;
    sqlx::query!(
        "UPDATE passkeys SET credential = $2, last_used_at = now() WHERE id = $1",
        passkey_id,
        stored
    )
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(user_id)
}

/// Whether a sign-in answer verified.
enum Verified {
    /// It did: the User, and their passkey with its use recorded.
    Yes {
        user_id: Uuid,
        passkey_id: Uuid,
        passkey: Box<Passkey>,
    },
    /// It didn't. `passkey_of` is the User whose passkey it named, if it
    /// named a real one.
    No { passkey_of: Option<Uuid> },
}

impl Verified {
    /// It didn't, and named no real passkey.
    const UNKNOWN: Self = Self::No { passkey_of: None };
}

/// Checks a sign-in answer against its challenge. The challenge is used up at
/// once, outside any transaction, so nothing that fails later can bring it
/// back for a replay.
async fn verify_assertion(
    state: &AppState,
    challenge_id: Uuid,
    assertion: Assertion,
) -> Result<Verified, Problem> {
    let mut conn = state.db.acquire().await?;
    let Some(SignInState { authentication }) = take_challenge(&mut conn, challenge_id).await?
    else {
        return Ok(Verified::UNKNOWN);
    };
    let Some(credential) = assertion.into_credential() else {
        return Ok(Verified::UNKNOWN);
    };
    let Ok((user_id, credential_id)) = state
        .webauthn
        .identify_discoverable_authentication(&credential)
    else {
        return Ok(Verified::UNKNOWN);
    };
    let Some((passkey_id, passkey)) = passkeys_of(&mut conn, user_id)
        .await?
        .into_iter()
        .find(|(_, passkey)| passkey.cred_id().as_slice() == credential_id)
    else {
        return Ok(Verified::UNKNOWN);
    };
    let failed = Verified::No {
        passkey_of: Some(user_id),
    };
    // webauthn-rs refuses a use count that hasn't gone up, which a synced
    // passkey's copies can't promise. It has no setting to stop that, so the
    // count it checks against is zeroed: the signature is still checked.
    let Some(mut passkey) = with_use_count_zeroed(&passkey) else {
        return Ok(failed);
    };
    let Ok(result) =
        state
            .webauthn
            .finish_discoverable_authentication_v2(&credential, authentication, &passkey)
    else {
        return Ok(failed);
    };
    passkey.update_credential(&result);
    Ok(Verified::Yes {
        user_id,
        passkey_id,
        passkey: Box::new(passkey),
    })
}

fn with_use_count_zeroed(passkey: &Passkey) -> Option<Passkey> {
    let mut stored = serde_json::to_value(passkey).ok()?;
    *stored.pointer_mut("/cred/counter")? = json!(0);
    serde_json::from_value(stored).ok()
}
