//! Uploading raw messages (docs/specs/sync-protocol.md, section 7): `HEAD` and `PUT
//! …/raw/{hash}`, and reading one for the Action that names it.
//!
//! A raw message is held for a Mailbox when a Message there has it, or the Mailbox's `uploads` say
//! that a Device sent it. Nothing here ever says that another Mailbox has it, even in the same
//! Workspace, whose object is then the same: the Device sends every byte before it hears more.
//!
//! Whatever is answered or loaded here is held first, so the clean-up job keeps it for 24 hours
//! (`storage::clean_up`).
//!
//! No part of an unfinished upload is kept yet, so `Upload-Offset` is always 0.

use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::http::header::{self, HeaderMap, HeaderName, HeaderValue};
use axum::response::{IntoResponse, Response};
use http_body_util::LengthLimitError;
use posthouse_mime::ParsedMessage;
use posthouse_protocol::MAX_RAW_BYTES;
use sqlx::PgExecutor;
use std::error::Error;
use uuid::Uuid;

use crate::audit::Actor;
use crate::auth::guard::SignedIn;
use crate::ingest;
use crate::problem::Problem;
use crate::state::AppState;
use crate::storage::clean_up;
use crate::storage::{self, Hash, Stored};
use crate::sync;

const UPLOAD_OFFSET: HeaderName = HeaderName::from_static("upload-offset");

/// `HEAD /v1/mailboxes/{mailbox_id}/raw/{hash}`: `200` if the Mailbox has the whole raw message,
/// which is then kept for another 24 hours. Otherwise `404`, and where to upload it from.
pub async fn held(
    State(state): State<AppState>,
    signed_in: SignedIn,
    Path((mailbox_id, hash)): Path<(String, String)>,
) -> Result<Response, Problem> {
    let hash = storage::parse_hash(&hash).ok_or_else(Problem::not_found)?;
    let mut conn = state.db.acquire().await?;
    let mailbox_id = sync::open(&mut conn, &signed_in, &mailbox_id).await?.id;
    drop(conn);
    if hold(&state, mailbox_id, &hash).await?.is_some() {
        return Ok(StatusCode::OK.into_response());
    }
    let mut response = Problem::not_found().into_response();
    response
        .headers_mut()
        .insert(UPLOAD_OFFSET, HeaderValue::from(0));
    Ok(response)
}

/// `PUT /v1/mailboxes/{mailbox_id}/raw/{hash}`: takes the raw message, and answers `204` once it is
/// stored, or `422` if it isn't the one with that hash. A part of one is answered `202`, with where
/// to go on from.
pub async fn upload(
    State(state): State<AppState>,
    signed_in: SignedIn,
    Path((mailbox_id, hash)): Path<(String, String)>,
    headers: HeaderMap,
    body: Body,
) -> Result<Response, Problem> {
    let hash = storage::parse_hash(&hash).ok_or_else(Problem::not_found)?;
    let mut conn = state.db.acquire().await?;
    let mailbox_id = sync::open(&mut conn, &signed_in, &mailbox_id).await?.id;
    drop(conn);
    let part = match headers.get(header::CONTENT_RANGE) {
        None => None,
        Some(range) => Some(
            range
                .to_str()
                .ok()
                .and_then(Part::read)
                .ok_or_else(Problem::bad_request)?,
        ),
    };
    if part.as_ref().is_some_and(|part| part.of > MAX_RAW_BYTES) {
        return Err(Problem::too_large());
    }
    let raw = axum::body::to_bytes(body, MAX_RAW_BYTES)
        .await
        .map_err(|error| match error.source() {
            Some(source) if source.is::<LengthLimitError>() => Problem::too_large(),
            // Cut off, and nobody is there to hear.
            _ => Problem::bad_request(),
        })?;
    if let Some(part) = part {
        if raw.len() != part.len {
            return Err(Problem::bad_request());
        }
        if part.len != part.of {
            return Ok((StatusCode::ACCEPTED, [(UPLOAD_OFFSET, "0")]).into_response());
        }
    }
    if storage::hash(&raw) != hash {
        return Err(Problem::hash_mismatch());
    }
    let workspace_id = workspace(&state, mailbox_id).await?;
    let actor = Actor::device(signed_in.user_id, signed_in.device_id);
    let key = state
        .storage
        .key_for_delivery(&state.db, &actor, workspace_id)
        .await
        .map_err(Problem::internal)?;
    state
        .storage
        .store(&state.db, &key, mailbox_id, raw)
        .await
        .map_err(Problem::internal)?
        .ok_or_else(Problem::not_found)?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// Notes that the Mailbox needs the raw message for 24 hours more, after which the clean-up job may
/// remove it if nothing names it. Whatever stops naming one does this, in the same transaction and
/// with the Mailbox held. It isn't enough before naming one, which needs `clean_up::hold`.
pub(crate) async fn note(
    db: impl PgExecutor<'_>,
    mailbox_id: Uuid,
    hash: &Hash,
) -> sqlx::Result<()> {
    sqlx::query!(
        "INSERT INTO uploads (mailbox_id, raw_hash) VALUES ($1, $2)
         ON CONFLICT (mailbox_id, raw_hash) DO UPDATE SET held_at = now()",
        mailbox_id,
        &hash[..]
    )
    .execute(db)
    .await?;
    Ok(())
}

/// What a `Content-Range` says a body is: `len` bytes, of `of` in all.
struct Part {
    len: usize,
    of: usize,
}

impl Part {
    /// Reads `bytes 0-99/200`.
    fn read(range: &str) -> Option<Part> {
        let number = |text: &str| {
            let digits = !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
            digits.then(|| text.parse::<usize>().ok()).flatten()
        };
        let (range, of) = range.strip_prefix("bytes ")?.split_once('/')?;
        let (first, last) = range.split_once('-')?;
        let (first, last, of) = (number(first)?, number(last)?, number(of)?);
        (first <= last && last < of).then(|| Part {
            len: last - first + 1,
            of,
        })
    }
}

async fn workspace(state: &AppState, mailbox_id: Uuid) -> Result<Uuid, Problem> {
    sqlx::query_scalar!(
        "SELECT workspace_id FROM mailboxes WHERE id = $1",
        mailbox_id
    )
    .fetch_optional(&state.db)
    .await?
    .ok_or_else(Problem::not_found)
}

/// The raw message with this hash, if the Mailbox has it, which is then kept for another 24 hours.
async fn hold(state: &AppState, mailbox_id: Uuid, hash: &Hash) -> Result<Option<Stored>, Problem> {
    let known = sqlx::query_scalar!(
        r#"SELECT EXISTS (SELECT 1 FROM uploads WHERE mailbox_id = $1 AND raw_hash = $2)
               OR EXISTS (SELECT 1 FROM messages WHERE mailbox_id = $1 AND raw_hash = $2)
               AS "known!""#,
        mailbox_id,
        &hash[..]
    )
    .fetch_one(&state.db)
    .await?;
    if !known {
        return Ok(None);
    }
    let workspace_id = workspace(state, mailbox_id).await?;
    // Before the object is looked for, so that nothing removes it between that and the Action.
    if !clean_up::hold(&state.db, workspace_id, mailbox_id, hash).await? {
        return Ok(None);
    }
    let mut conn = state.db.acquire().await?;
    let key = state
        .storage
        .key(&mut conn, workspace_id)
        .await
        .map_err(Problem::internal)?;
    drop(conn);
    match key {
        // It may have been removed just before, or before the database was restored.
        Some(key) => state
            .storage
            .find(&key, hash)
            .await
            .map_err(Problem::internal),
        None => Ok(None),
    }
}

/// A raw message the Mailbox holds, for an Action that names it.
pub struct Upload {
    pub hash: Hash,
    pub size: usize,
    pub parsed: ParsedMessage,
    /// Whether every line before its text belongs to a header, without which it is never sent.
    pub only_headers: bool,
}

/// Reads the raw message with this hash, or nothing if the Mailbox doesn't have it.
pub(crate) async fn load(
    state: &AppState,
    mailbox_id: Uuid,
    hash: &str,
) -> Result<Option<Upload>, Problem> {
    let Some(hash) = storage::parse_hash(hash) else {
        return Ok(None);
    };
    let Some(stored) = hold(state, mailbox_id, &hash).await? else {
        return Ok(None);
    };
    let raw = state
        .storage
        .read(&stored, 0..stored.len())
        .await
        .map_err(Problem::internal)?;
    let size = raw.len();
    let (parsed, only_headers) = tokio::task::spawn_blocking(move || {
        let only_headers = posthouse_mime::only_headers_before_the_body(&raw);
        (ingest::read(&raw), only_headers)
    })
    .await
    .map_err(Problem::internal)?;
    Ok(Some(Upload {
        hash,
        size,
        parsed,
        only_headers,
    }))
}
