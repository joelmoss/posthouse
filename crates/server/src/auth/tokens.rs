//! Devices and their token pairs (docs/specs/sync-protocol.md, section 2).
//!
//! Tokens are 32 random bytes behind a prefix that says which kind they are.
//! The server stores only their SHA-256: they are too random to need a slow
//! hash.

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use posthouse_protocol::Refresh;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::{Executor, PgConnection, Postgres, Transaction};
use uuid::Uuid;

use super::guard::SignedIn;
use crate::audit::{self, Actor, Caller, Event, Via};
use crate::history;
use crate::problem::{ApiJson, Problem};
use crate::state::AppState;

const ACCESS_PREFIX: &str = "pha_";
const REFRESH_PREFIX: &str = "phr_";

/// A new token, and the hash the server keeps of it.
pub(crate) struct Token {
    pub secret: String,
    pub hash: Vec<u8>,
}

impl Token {
    pub(crate) fn new(prefix: &str) -> Self {
        let mut bytes = [0u8; 32];
        getrandom::fill(&mut bytes).expect("the operating system's random source");
        let secret = format!("{prefix}{}", URL_SAFE_NO_PAD.encode(bytes));
        let hash = digest(&secret);
        Self { secret, hash }
    }
}

/// The SHA-256 the server keeps of a token.
pub(crate) fn digest(token: &str) -> Vec<u8> {
    Sha256::digest(token.as_bytes()).to_vec()
}

/// Whether the text has the shape of a token the server issued with that
/// prefix, so a garbled one isn't mistaken for one that was revoked.
fn is_well_formed(token: &str, prefix: &str) -> bool {
    token.strip_prefix(prefix).is_some_and(|secret| {
        URL_SAFE_NO_PAD
            .decode(secret)
            .is_ok_and(|bytes| bytes.len() == 32)
    })
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Platform {
    Mac,
    Ios,
}

impl Platform {
    fn as_str(self) -> &'static str {
        match self {
            Self::Mac => "mac",
            Self::Ios => "ios",
        }
    }
}

/// The Device a sign-in creates, as the app describes it.
#[derive(Debug, Deserialize)]
pub struct NewDevice {
    pub name: String,
    pub platform: Platform,
}

impl NewDevice {
    /// Checks the request's Device before anything else is done with it.
    pub fn check(&self) -> Result<(), Problem> {
        let length = self.name.chars().count();
        if self.name.trim().is_empty() || length > 100 {
            return Err(Problem::bad_request());
        }
        Ok(())
    }

    /// Creates the Device `device_id`, signed in as the User, issues its
    /// first pair, and records the sign-in, all in the transaction. The
    /// Device's ID is chosen first, so the User can act through it before it
    /// exists.
    pub(crate) async fn sign_in(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        user_id: Uuid,
        device_id: Uuid,
        caller: &Caller,
    ) -> sqlx::Result<TokenPair> {
        let via = Via::Device(device_id);
        let acting = Actor::user(user_id, via).by(caller);
        audit::act(tx, &acting).await?;
        sqlx::query!(
            "INSERT INTO devices (id, user_id, name, platform, last_seen_at)
             VALUES ($1, $2, $3, $4, now())",
            device_id,
            user_id,
            self.name,
            self.platform.as_str()
        )
        .execute(&mut **tx)
        .await?;
        let (pair, _) = issue_pair(tx, device_id).await?;
        audit::record(tx, &acting, Event::SignIn { user_id, via }).await?;
        Ok(pair)
    }
}

#[derive(Debug, Serialize)]
pub struct TokenPair {
    pub device_id: Uuid,
    pub access_token: String,
    pub access_expires_at: String,
    pub refresh_token: String,
    pub refresh_expires_at: String,
}

/// Issues a new pair to the Device: an access token for an hour, and a
/// refresh token for 90 days.
pub(crate) async fn issue_pair(
    conn: &mut PgConnection,
    device_id: Uuid,
) -> sqlx::Result<(TokenPair, Vec<u8>)> {
    let access = Token::new(ACCESS_PREFIX);
    let refresh = Token::new(REFRESH_PREFIX);
    let times = sqlx::query!(
        r#"WITH refresh AS (
               INSERT INTO refresh_tokens (hash, device_id, expires_at)
               VALUES ($2, $1, now() + interval '90 days')
               RETURNING hash, expires_at
           ),
           access AS (
               INSERT INTO access_tokens (hash, device_id, refresh_token_hash, expires_at)
               SELECT $3, $1, hash, now() + interval '1 hour' FROM refresh
               RETURNING expires_at
           )
           SELECT to_char(access.expires_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS"Z"') AS "access_expires_at!",
                  to_char(refresh.expires_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS"Z"') AS "refresh_expires_at!"
           FROM access, refresh"#,
        device_id,
        refresh.hash,
        access.hash
    )
    .fetch_one(conn)
    .await?;
    let pair = TokenPair {
        device_id,
        access_token: access.secret,
        access_expires_at: times.access_expires_at,
        refresh_token: refresh.secret,
        refresh_expires_at: times.refresh_expires_at,
    };
    Ok((pair, refresh.hash))
}

/// Marks the Device as just seen, writing at most once an hour. The
/// transaction must name who is acting.
pub(crate) async fn mark_seen(
    conn: impl Executor<'_, Database = Postgres>,
    device_id: Uuid,
) -> sqlx::Result<()> {
    sqlx::query!(
        "UPDATE devices SET last_seen_at = now()
         WHERE id = $1 AND (last_seen_at IS NULL OR last_seen_at < now() - interval '1 hour')",
        device_id
    )
    .execute(conn)
    .await?;
    Ok(())
}

/// Revokes a Device. Its tokens go with it. Whether it was still there to
/// revoke.
async fn revoke(
    conn: impl Executor<'_, Database = Postgres>,
    device_id: Uuid,
) -> sqlx::Result<bool> {
    let revoked = sqlx::query!("DELETE FROM devices WHERE id = $1", device_id)
        .execute(conn)
        .await?;
    Ok(revoked.rows_affected() > 0)
}

/// Revokes the Device that sent the request.
pub async fn sign_out(
    State(state): State<AppState>,
    caller: Caller,
    signed_in: SignedIn,
) -> Result<StatusCode, Problem> {
    let (user_id, via) = (signed_in.user_id, Via::Device(signed_in.device_id));
    let acting = Actor::user(user_id, via).by(&caller);
    let mut tx = audit::begin(&state.db, &acting).await?;
    // Another request may have signed it out first, and recorded that.
    if revoke(&mut *tx, signed_in.device_id).await? {
        let event = Event::SignOut { user_id, via };
        audit::record(&mut tx, &acting, event).await?;
    }
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Why a refresh token the server doesn't know is refused. In the history the
/// Device last heard of, its token went when it was revoked. In another, a
/// restore may have lost the token, and the Device may hold work that exists
/// nowhere else, so it is only asked to sign in. An app that names no history
/// may hold such work too, but the server can't tell which happened to its
/// token. It says revoked, and the app keeps its mail all the same (ADR 0030).
async fn unknown_token(
    state: &AppState,
    conn: &mut PgConnection,
    history: Option<Uuid>,
) -> Result<Problem, Problem> {
    match history {
        Some(history) if history != history::current(conn, &state.db).await? => {
            Ok(Problem::sign_in_again())
        }
        _ => Ok(Problem::device_revoked()),
    }
}

/// Swaps a refresh token for a new pair. Each refresh token is used once: one
/// that comes back has been copied, and the Device is revoked, unless it is a
/// retry of a refresh whose answer was lost: first used under a minute ago,
/// and the refresh token it produced still unused. Then the lost pair is
/// discarded and a fresh one issued, and the discarded refresh token counts as
/// used.
pub async fn refresh(
    State(state): State<AppState>,
    caller: Caller,
    ApiJson(request): ApiJson<Refresh>,
) -> Result<Json<TokenPair>, Problem> {
    if !is_well_formed(&request.refresh_token, REFRESH_PREFIX) {
        return Err(Problem::bad_request());
    }
    let hash = digest(&request.refresh_token);
    let mut tx = state.db.begin().await?;
    // The Device first, then its refresh token, in the order signing out
    // takes them, so the two can't each wait for the other.
    let device = sqlx::query!(
        "SELECT d.id, d.user_id FROM devices d JOIN refresh_tokens r ON r.device_id = d.id
         WHERE r.hash = $1 FOR UPDATE OF d",
        hash
    )
    .fetch_optional(&mut *tx)
    .await?;
    let Some(device) = device else {
        return Err(unknown_token(&state, &mut tx, request.history).await?);
    };
    // A reused token revokes the Device, as if it had signed out.
    let acting = Actor::device(device.user_id, device.id).by(&caller);
    audit::act(&mut tx, &acting).await?;
    // Locked, so two refreshes with one token can't both find it unused.
    let old = sqlx::query!(
        r#"SELECT device_id, used_at IS NOT NULL AS "used!",
                  coalesce(used_at > now() - interval '60 seconds', false) AS "in_grace!",
                  replaced_by
           FROM refresh_tokens
           WHERE hash = $1 AND expires_at > now()
           FOR UPDATE"#,
        hash
    )
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(Problem::device_revoked)?;

    if old.used {
        let lost = match (old.in_grace, old.replaced_by) {
            (true, Some(successor)) => sqlx::query_scalar!(
                "SELECT hash FROM refresh_tokens WHERE hash = $1 AND used_at IS NULL FOR UPDATE",
                successor
            )
            .fetch_optional(&mut *tx)
            .await?,
            _ => None,
        };
        let Some(lost) = lost else {
            revoke(&mut *tx, old.device_id).await?;
            let event = Event::SignOut {
                user_id: device.user_id,
                via: Via::Device(device.id),
            };
            audit::record(&mut tx, &acting, event).await?;
            tx.commit().await?;
            tracing::warn!(device_id = %old.device_id, "refresh token reused: device revoked");
            return Err(Problem::device_revoked());
        };
        // The lost pair is discarded: its access token goes, and its refresh
        // token is kept as used, so if it ever comes back, from the app or a
        // thief, the Device is revoked.
        sqlx::query!(
            "DELETE FROM access_tokens WHERE refresh_token_hash = $1",
            lost
        )
        .execute(&mut *tx)
        .await?;
        sqlx::query!(
            "UPDATE refresh_tokens SET used_at = now() WHERE hash = $1",
            lost
        )
        .execute(&mut *tx)
        .await?;
    }

    let (pair, new_hash) = issue_pair(&mut tx, old.device_id).await?;
    sqlx::query!(
        "UPDATE refresh_tokens SET used_at = coalesce(used_at, now()), replaced_by = $2
         WHERE hash = $1",
        hash,
        new_hash
    )
    .execute(&mut *tx)
    .await?;
    mark_seen(&mut *tx, old.device_id).await?;
    tx.commit().await?;
    Ok(Json(pair))
}
