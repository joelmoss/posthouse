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
//! What came of an upload that was cut off is kept in `storage::partials`, a chunk at a time as it
//! arrives, so there is nothing to do when a connection drops. However many requests an upload
//! took, it is checked and stored in one place, [`finish`].

use axum::body::{Body, HttpBody};
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::http::header::{self, HeaderMap, HeaderName, HeaderValue};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use http_body_util::BodyExt;
use posthouse_mime::ParsedMessage;
use posthouse_protocol::MAX_RAW_BYTES;
use sqlx::PgExecutor;
use std::io;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;
use uuid::Uuid;

use crate::audit::Actor;
use crate::auth::guard::SignedIn;
use crate::deliver::Headers;
use crate::ingest;
use crate::problem::Problem;
use crate::state::AppState;
use crate::storage::clean_up;
use crate::storage::partials::{Added, Partials, Slot};
use crate::storage::sealed::CHUNK;
use crate::storage::{self, Hash, Stored, WorkspaceKey};
use crate::sync;

const UPLOAD_OFFSET: HeaderName = HeaderName::from_static("upload-offset");

/// How long an upload may send nothing before it is taken to have been cut off. A connection that
/// has gone without saying so would otherwise be waited on for good.
pub const STALLED: Duration = Duration::from_secs(2 * 60);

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
    let workspace_id = workspace(&state, mailbox_id).await?;
    let key = state
        .storage
        .key(&mut *state.db.acquire().await?, workspace_id)
        .await
        .map_err(Problem::internal)?;
    // Before looking for the whole of it, so that one finished in between is found there.
    let offset = match key {
        Some(key) => {
            let slot = Arc::new(key.partial(mailbox_id, &hash));
            on_disk(&state, &slot, |partials, slot| partials.held(slot)).await?
        }
        None => 0,
    };
    if hold(&state, mailbox_id, &hash).await?.is_some() {
        return Ok(StatusCode::OK.into_response());
    }
    let mut response = Problem::not_found().into_response();
    response
        .headers_mut()
        .insert(UPLOAD_OFFSET, HeaderValue::from(offset));
    Ok(response)
}

/// `PUT /v1/mailboxes/{mailbox_id}/raw/{hash}`: takes the raw message, or the part of it that
/// follows what is held. It answers `204` once the whole is stored, or `422` if it isn't the one
/// with that hash. While any is missing it answers `202`, with where to go on from.
pub async fn upload(
    State(state): State<AppState>,
    signed_in: SignedIn,
    Path((mailbox, hash)): Path<(String, String)>,
    headers: HeaderMap,
    body: Body,
) -> Result<Response, Problem> {
    let hash = storage::parse_hash(&hash).ok_or_else(Problem::not_found)?;
    let mut conn = state.db.acquire().await?;
    let mailbox_id = sync::open(&mut conn, &signed_in, &mailbox).await?.id;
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
    let said = body.size_hint().exact();
    let whole = part.as_ref().map(|part| part.of).or(said);
    if whole.is_some_and(|whole| whole > MAX_RAW_BYTES as u64) {
        return Err(Problem::too_large());
    }
    if let (Some(part), Some(said)) = (&part, said)
        && part.len() != said
    {
        return Err(Problem::bad_request());
    }
    let workspace_id = workspace(&state, mailbox_id).await?;
    let actor = Actor::device(signed_in.user_id, signed_in.device_id);
    let key = state
        .storage
        .key_for_delivery(&state.db, &actor, workspace_id)
        .await
        .map_err(Problem::internal)?;
    let upload = Uploading {
        state: &state,
        signed_in: &signed_in,
        mailbox: &mailbox,
        mailbox_id,
        hash,
        slot: Arc::new(key.partial(mailbox_id, &hash)),
        key,
    };
    let arriving = Arriving {
        body,
        stopping: state.stopping.clone(),
    };
    match part {
        Some(part) => upload.part(part, arriving).await,
        None => upload.whole(arriving).await,
    }
}

/// One `PUT`, let in.
struct Uploading<'a> {
    state: &'a AppState,
    signed_in: &'a SignedIn,
    /// The Mailbox, as the path names it.
    mailbox: &'a str,
    mailbox_id: Uuid,
    hash: Hash,
    slot: Arc<Slot>,
    key: WorkspaceKey,
}

impl Uploading<'_> {
    /// Takes a part, keeping each chunk as it comes. The rest of the last one, which may be none of
    /// it, is let go unless it ends the message.
    async fn part(self, part: Part, mut arriving: Arriving) -> Result<Response, Problem> {
        let Part { start, end, of } = part;
        let held = on_disk(self.state, &self.slot, move |partials, slot| {
            partials.held_of(slot, of)
        });
        if held.await? != start {
            return self.go_on().await;
        }
        // Where the chunk being gathered begins.
        let mut at = start;
        let mut chunk = Vec::with_capacity(CHUNK.min(end - at) as usize);
        loop {
            let mut bytes = match arriving.next().await {
                Arrived::Bytes(bytes) => bytes,
                Arrived::End => break,
                Arrived::CutOff => return self.go_on().await,
            };
            if at + chunk.len() as u64 + bytes.len() as u64 > end {
                return Err(Problem::bad_request());
            }
            while !bytes.is_empty() {
                let room = CHUNK as usize - chunk.len();
                chunk.extend_from_slice(&bytes.split_to(room.min(bytes.len())));
                if chunk.len() as u64 == CHUNK && at + CHUNK < of {
                    let next = Vec::with_capacity(CHUNK.min(end - at - CHUNK) as usize);
                    let full = std::mem::replace(&mut chunk, next);
                    let added = on_disk(self.state, &self.slot, move |partials, slot| {
                        partials.add(slot, of, at, &full)
                    });
                    match added.await? {
                        Added::Added => at += CHUNK,
                        Added::Elsewhere => return self.go_on().await,
                        Added::Full => return Err(Problem::unavailable()),
                    }
                }
            }
        }
        if at + chunk.len() as u64 != end {
            return Err(Problem::bad_request());
        }
        if end != of {
            return self.go_on().await;
        }
        let whole = on_disk(self.state, &self.slot, move |partials, slot| {
            partials.whole(slot, of, at, chunk)
        });
        let Some(raw) = whole.await? else {
            return self.go_on().await;
        };
        match self.finish(raw).await? {
            true => Ok(StatusCode::NO_CONTENT.into_response()),
            false => {
                self.forget().await?;
                Err(Problem::hash_mismatch())
            }
        }
    }

    /// Takes the whole message from a body that doesn't say which part it is. None of it is kept if
    /// it is cut off, nor does it touch what is held.
    async fn whole(self, mut arriving: Arriving) -> Result<Response, Problem> {
        let mut raw = Vec::with_capacity(arriving.body.size_hint().lower() as usize);
        loop {
            match arriving.next().await {
                Arrived::Bytes(bytes) if raw.len() + bytes.len() > MAX_RAW_BYTES => {
                    return Err(Problem::too_large());
                }
                Arrived::Bytes(bytes) => raw.extend_from_slice(&bytes),
                Arrived::End => break,
                Arrived::CutOff => return Err(Problem::unavailable()),
            }
        }
        match self.finish(raw).await? {
            true => Ok(StatusCode::NO_CONTENT.into_response()),
            false => Err(Problem::hash_mismatch()),
        }
    }

    /// Stores the message, whichever way it came. Returns false if it isn't the one with the hash.
    async fn finish(&self, raw: Vec<u8>) -> Result<bool, Problem> {
        let raw = Bytes::from(raw);
        let hashed = raw.clone();
        let hash = tokio::task::spawn_blocking(move || storage::hash(&hashed));
        if hash.await.map_err(Problem::internal)? != self.hash {
            return Ok(false);
        }
        // It may have taken hours to come, and the User have lost the Mailbox meanwhile.
        let mut conn = self.state.db.acquire().await?;
        sync::open(&mut conn, self.signed_in, self.mailbox).await?;
        drop(conn);
        self.state
            .storage
            .store_hashed(&self.state.db, &self.key, self.mailbox_id, self.hash, raw)
            .await
            .map_err(Problem::internal)?
            .ok_or_else(Problem::not_found)?;
        // It is stored, whatever becomes of this, which goes within a day by itself.
        let _ = self.forget().await;
        Ok(true)
    }

    async fn forget(&self) -> Result<(), Problem> {
        on_disk(self.state, &self.slot, |partials, slot| {
            partials.remove(slot)
        })
        .await
    }

    /// Where to go on from. If another upload has finished it by now, that is all there is to do.
    async fn go_on(&self) -> Result<Response, Problem> {
        let offset = on_disk(self.state, &self.slot, |partials, slot| partials.held(slot)).await?;
        if hold(self.state, self.mailbox_id, &self.hash)
            .await?
            .is_some()
        {
            return Ok(StatusCode::NO_CONTENT.into_response());
        }
        let offset = [(UPLOAD_OFFSET, HeaderValue::from(offset))];
        Ok((StatusCode::ACCEPTED, offset).into_response())
    }
}

/// Does something with an unfinished upload, off the async threads.
async fn on_disk<T: Send + 'static>(
    state: &AppState,
    slot: &Arc<Slot>,
    act: impl FnOnce(&Partials, &Slot) -> io::Result<T> + Send + 'static,
) -> Result<T, Problem> {
    let (partials, slot) = (state.partials.clone(), slot.clone());
    tokio::task::spawn_blocking(move || act(&partials, &slot))
        .await
        .map_err(Problem::internal)?
        .map_err(|error| Problem::internal(format!("an unfinished upload: {error}")))
}

/// The body of a `PUT`, as it comes.
struct Arriving {
    body: Body,
    stopping: watch::Receiver<bool>,
}

enum Arrived {
    Bytes(Bytes),
    End,
    /// The connection failed or went quiet, or the server is stopping, which a slow upload mustn't
    /// hold up.
    CutOff,
}

impl Arriving {
    async fn next(&mut self) -> Arrived {
        loop {
            let frame = tokio::select! {
                biased;
                Ok(_) = self.stopping.wait_for(|stop| *stop) => return Arrived::CutOff,
                frame = tokio::time::timeout(STALLED, self.body.frame()) => frame,
            };
            match frame {
                Ok(Some(Ok(frame))) => {
                    if let Ok(bytes) = frame.into_data() {
                        return Arrived::Bytes(bytes);
                    }
                }
                Ok(None) => return Arrived::End,
                Ok(Some(Err(_))) | Err(_) => return Arrived::CutOff,
            }
        }
    }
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

/// What a `Content-Range` says a body is: the bytes from `start` to just before `end`, of `of`.
struct Part {
    start: u64,
    end: u64,
    of: u64,
}

impl Part {
    /// Reads `bytes 0-99/200`.
    fn read(range: &str) -> Option<Part> {
        let number = |text: &str| {
            let digits = !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
            digits.then(|| text.parse::<u64>().ok()).flatten()
        };
        let (range, of) = range.strip_prefix("bytes ")?.split_once('/')?;
        let (first, last) = range.split_once('-')?;
        let (first, last, of) = (number(first)?, number(last)?, number(of)?);
        (first <= last && last < of).then(|| Part {
            start: first,
            end: last + 1,
            of,
        })
    }

    fn len(&self) -> u64 {
        self.end - self.start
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
    pub headers: Headers,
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
    let (parsed, headers) =
        tokio::task::spawn_blocking(move || (ingest::read(&raw), Headers::of(&raw)))
            .await
            .map_err(Problem::internal)?;
    Ok(Some(Upload {
        hash,
        size,
        parsed,
        headers,
    }))
}
