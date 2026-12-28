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
use std::collections::HashMap;
use std::io;
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::Duration;
use tokio::sync::{AcquireError, OwnedSemaphorePermit, Semaphore, watch};
use tokio_util::task::TaskTracker;
use uuid::Uuid;

use crate::audit::Actor;
use crate::auth::guard::SignedIn;
use crate::deliver::Headers;
use crate::ingest;
use crate::problem::Problem;
use crate::state::AppState;
use crate::storage::clean_up;
use crate::storage::partials::{Added, Alone, Partials, Slot};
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
    // With no range the body is the whole, and its length must be known.
    let whole = said.map(|len| Part {
        start: 0,
        end: len,
        of: len,
    });
    let part = part.or(whole).ok_or_else(Problem::bad_request)?;
    if part.of > MAX_RAW_BYTES as u64 {
        return Err(Problem::too_large());
    }
    if said.is_some_and(|said| said != part.end - part.start) {
        return Err(Problem::bad_request());
    }
    let workspace_id = workspace(&state, mailbox_id).await?;
    let actor = Actor::device(signed_in.user_id, signed_in.device_id);
    let key = state
        .storage
        .key_for_delivery(&state.db, &actor, workspace_id)
        .await
        .map_err(Problem::internal)?;
    let arriving = Arriving {
        body,
        stopping: state.stopping.clone(),
    };
    let upload = Uploading {
        state,
        signed_in,
        mailbox,
        mailbox_id,
        hash,
        slot: Arc::new(key.partial(mailbox_id, &hash)),
        key,
    };
    upload.take(part, arriving).await
}

/// One `PUT`, let in.
struct Uploading {
    state: AppState,
    signed_in: SignedIn,
    /// The Mailbox, as the path names it.
    mailbox: String,
    mailbox_id: Uuid,
    hash: Hash,
    slot: Arc<Slot>,
    key: WorkspaceKey,
}

impl Uploading {
    /// Takes a part, keeping each chunk as it comes. The rest of the last one, which may be none of
    /// it, is let go unless it ends the message.
    ///
    /// The whole message is always taken, whatever is held of it, so that an app which knows
    /// nothing of parts is never stuck. If any is held, the whole is kept apart from it, and what
    /// is held stays until the whole is stored.
    async fn take(self, part: Part, mut arriving: Arriving) -> Result<Response, Problem> {
        let Part { start, end, of } = part;
        let is_whole = start == 0 && end == of;
        let held = on_disk(
            &self.state,
            &self.slot,
            move |partials, slot| match is_whole {
                true => partials.held(slot),
                false => partials.held_of(slot, of),
            },
        );
        let held = held.await?;
        if held != start && !is_whole {
            return self.go_on().await;
        }
        let mut alone = (held != start).then(|| self.state.partials.alone(&self.slot));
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
                    let full = Bytes::from(std::mem::replace(&mut chunk, next));
                    let mut added = self.add(alone.as_ref(), of, at, full.clone()).await?;
                    if added == Added::Elsewhere && is_whole && at == 0 && alone.is_none() {
                        // Another upload has begun since this one looked.
                        let apart = self.state.partials.alone(&self.slot);
                        added = self.add(Some(&apart), of, at, full).await?;
                        alone = Some(apart);
                    }
                    match added {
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
        // All of it has come. So it is stored even if the Device goes before it hears so.
        let finishing = self.state.finishing.clone();
        finishing.work(self.end(alone, of, at, chunk)).await?
    }

    /// Checks and stores the message, now that its last bytes have come: what is held up to `at`,
    /// then `chunk`.
    async fn end(
        self,
        alone: Option<Alone>,
        of: u64,
        at: u64,
        chunk: Vec<u8>,
    ) -> Result<Response, Problem> {
        let turns = &self.state.finishing;
        let _turn = turns.turn(self.signed_in.user_id, of).await?;
        let slot = alone.as_ref().map_or(&self.slot, |alone| &alone.slot);
        let whole = on_disk(&self.state, slot, move |partials, slot| {
            partials.whole(slot, of, at, chunk)
        });
        let Some(raw) = whole.await? else {
            return self.go_on().await;
        };
        if self.finish(raw).await? {
            return Ok(StatusCode::NO_CONTENT.into_response());
        }
        if alone.is_none() {
            self.forget().await?;
        }
        Err(Problem::hash_mismatch())
    }

    async fn add(
        &self,
        alone: Option<&Alone>,
        of: u64,
        at: u64,
        chunk: Bytes,
    ) -> Result<Added, Problem> {
        let slot = alone.map_or(&self.slot, |alone| &alone.slot);
        on_disk(&self.state, slot, move |partials, slot| {
            partials.add(slot, of, at, &chunk)
        })
        .await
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
        sync::open(&mut conn, &self.signed_in, &self.mailbox).await?;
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
        on_disk(&self.state, &self.slot, |partials, slot| {
            partials.remove(slot)
        })
        .await
    }

    /// Where to go on from. If another upload has finished it by now, that is all there is to do.
    async fn go_on(&self) -> Result<Response, Problem> {
        let offset = on_disk(&self.state, &self.slot, |partials, slot| {
            partials.held(slot)
        })
        .await?;
        if hold(&self.state, self.mailbox_id, &self.hash)
            .await?
            .is_some()
        {
            return Ok(StatusCode::NO_CONTENT.into_response());
        }
        let offset = [(UPLOAD_OFFSET, HeaderValue::from(offset))];
        Ok((StatusCode::ACCEPTED, offset).into_response())
    }
}

/// How many raw messages may be in memory whole at once, being checked and stored or read for an
/// Action. Each takes about twice its size: as it is, and encrypted.
#[derive(Clone)]
pub struct Finishing {
    large: Turns,
    small: Turns,
    /// How long one waits for its turn.
    wait: Duration,
    /// What goes on even if whoever asked for it has gone.
    under_way: TaskTracker,
}

/// What is no larger than this waits only for others like it, so a draft of a few words never waits
/// for someone's 25 MB.
const SMALL: u64 = 1024 * 1024;

#[derive(Clone)]
struct Turns {
    all: Arc<Semaphore>,
    /// The one place that each User has among those who wait for `all` or have a turn, while anyone
    /// holds or waits for it. So however much one asks for, others wait for one of theirs at most.
    places: Arc<Mutex<HashMap<Uuid, Weak<Semaphore>>>>,
}

/// A turn, until it is dropped.
pub struct Turn {
    _place: OwnedSemaphorePermit,
    _turn: OwnedSemaphorePermit,
}

impl Turns {
    fn new(count: usize) -> Self {
        Self {
            all: Arc::new(Semaphore::new(count)),
            places: Arc::default(),
        }
    }

    fn place(&self, user_id: Uuid) -> Arc<Semaphore> {
        let mut places = self.places.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(place) = places.get(&user_id).and_then(Weak::upgrade) {
            return place;
        }
        places.retain(|_, place| place.strong_count() > 0);
        let place = Arc::new(Semaphore::new(1));
        places.insert(user_id, Arc::downgrade(&place));
        place
    }

    async fn next(&self, user_id: Uuid) -> Result<Turn, AcquireError> {
        Ok(Turn {
            _place: self.place(user_id).acquire_owned().await?,
            _turn: self.all.clone().acquire_owned().await?,
        })
    }
}

impl Default for Finishing {
    fn default() -> Self {
        Self::new(3, 32, Duration::from_secs(30))
    }
}

impl Finishing {
    pub fn new(large: usize, small: usize, wait: Duration) -> Self {
        Self {
            large: Turns::new(large),
            small: Turns::new(small),
            wait,
            under_way: TaskTracker::new(),
        }
    }

    /// Waits until a message of this length may be in memory for this User, for as long as what
    /// this returns is kept. After too long, the Device is told to try again later.
    pub async fn turn(&self, user_id: Uuid, len: u64) -> Result<Turn, Problem> {
        let turns = if len > SMALL {
            &self.large
        } else {
            &self.small
        };
        match tokio::time::timeout(self.wait, turns.next(user_id)).await {
            Ok(turn) => turn.map_err(Problem::internal),
            Err(_) => Err(Problem::unavailable()),
        }
    }

    /// Does work that owns its turn, to its end, even if whoever waits for it here has gone. What
    /// runs off the async threads can't be stopped, so a turn given back sooner would let others in
    /// while its message is still in memory.
    async fn work<T: Send + 'static>(
        &self,
        work: impl Future<Output = T> + Send + 'static,
    ) -> Result<T, Problem> {
        self.under_way.spawn(work).await.map_err(Problem::internal)
    }

    /// Waits for the work that is left once the server takes no more requests. Each waits only so
    /// long for its turn. If the server is killed first, what was held is held still.
    pub async fn finished(&self) {
        self.under_way.close();
        self.under_way.wait().await;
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
    user_id: Uuid,
    mailbox_id: Uuid,
    hash: &str,
) -> Result<Option<Upload>, Problem> {
    let Some(hash) = storage::parse_hash(hash) else {
        return Ok(None);
    };
    let Some(stored) = hold(state, mailbox_id, &hash).await? else {
        return Ok(None);
    };
    let turn = state.finishing.turn(user_id, stored.len()).await?;
    let storage = state.storage.clone();
    let read = async move {
        let _turn = turn;
        let raw = storage.read(&stored, 0..stored.len()).await?;
        let read = tokio::task::spawn_blocking(move || Upload {
            hash,
            size: raw.len(),
            parsed: ingest::read(&raw),
            headers: Headers::of(&raw),
        });
        Ok::<_, crate::jobs::Error>(read.await?)
    };
    let upload = state.finishing.work(read).await?;
    upload.map(Some).map_err(Problem::internal)
}
