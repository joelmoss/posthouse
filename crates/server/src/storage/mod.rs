//! Stored mail (docs/adr/0018, docs/receiving-mail.md). Raw messages live
//! in object storage, behind the [`Blobs`] seam, each encrypted under a key
//! derived from its Workspace's key and named by an HMAC of its hash, so
//! whoever runs the storage can neither read them nor tell which messages
//! are there.
//!
//! A Workspace's key is 256 random bits, made the first time it receives
//! mail and kept in Postgres, encrypted under the master key. Deleting a
//! Workspace deletes its key first, so the server can't read its mail from
//! then on; a trigger on the Workspace then queues the `raw-delete` job,
//! which removes its objects. In production a removed object is only hidden
//! for its first 15 days (docs/deleted-mail.md).
//!
//! In a Workspace that stays, [`clean_up`] removes what nothing needs any more.
//!
//! What a Device has uploaded only part of is on the server's own disk instead ([`partials`]).

pub mod blobs;
pub mod clean_up;
pub mod partials;
pub mod sealed;

use bytes::Bytes;
use hkdf::Hkdf;
use hmac::{Hmac, KeyInit, Mac};
use serde_json::json;
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, PgPool};
use std::collections::HashSet;
use std::fmt;
use std::ops::Range;
use std::sync::Arc;
use uuid::Uuid;

pub use blobs::{BlobError, Blobs};
use partials::{Slot, Whose};
use sealed::{Layout, ObjectKey};

use crate::audit::{self, Actor};
use crate::jobs::{self, Job, Kinds, NewJob};
use crate::master_key::MasterKey;

/// The job that removes a Workspace's objects once its key is gone, queued
/// by a trigger on `workspace_keys`.
pub const DELETE_JOB: &str = "raw-delete";
/// How many objects one `raw-delete` job removes before queueing the next,
/// well within a job's time limit even when each delete is slow.
const DELETE_BATCH: usize = 100;

/// A message's SHA-256 hash, which names it in the sync API.
pub type Hash = [u8; 32];

/// The SHA-256 of a raw message.
pub fn hash(raw: &[u8]) -> Hash {
    Sha256::digest(raw).into()
}

/// A hash as the sync API writes it: 64 lowercase hex characters.
pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// A hash from 64 lowercase hex characters, as the sync API writes it.
pub fn parse_hash(text: &str) -> Option<Hash> {
    let digit = |byte: u8| match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        _ => None,
    };
    let text = text.as_bytes();
    if text.len() != 64 {
        return None;
    }
    let mut hash = [0u8; 32];
    for (i, pair) in text.chunks(2).enumerate() {
        hash[i] = digit(pair[0])? << 4 | digit(pair[1])?;
    }
    Some(hash)
}

/// A Workspace's key, decrypted.
pub struct WorkspaceKey {
    workspace_id: Uuid,
    key: [u8; 32],
}

/// Never shows the key.
impl fmt::Debug for WorkspaceKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "WorkspaceKey {{ {}, [secret] }}", self.workspace_id)
    }
}

/// Labels that keep the keys derived from a Workspace's key apart.
const NAME_LABEL: &[u8] = b"posthouse raw name";
const CONTENT_LABEL: &[u8] = b"posthouse raw content";
const PARTIAL_NAME_LABEL: &[u8] = b"posthouse partial name";
const PARTIAL_CONTENT_LABEL: &[u8] = b"posthouse partial content";

impl WorkspaceKey {
    fn derive(&self, info: &[&[u8]]) -> [u8; 32] {
        let mut key = [0u8; 32];
        Hkdf::<Sha256>::new(None, &self.key)
            .expand_multi_info(info, &mut key)
            .expect("HKDF gives 32 bytes");
        key
    }

    /// Where the message with this hash is stored:
    /// `workspaces/<workspace id>/raw/<name>`, the name being an HMAC of the
    /// hash under a key derived from the Workspace's.
    pub fn object_name(&self, hash: &Hash) -> String {
        format!(
            "{}{}",
            prefix(self.workspace_id),
            self.hidden(NAME_LABEL, hash)
        )
    }

    /// The hash as a name that hides it, a different one for each label.
    fn hidden(&self, label: &[u8], hash: &Hash) -> String {
        let mut mac =
            Hmac::<Sha256>::new_from_slice(&self.derive(&[label])).expect("HMAC takes any key");
        mac.update(hash);
        hex(&mac.finalize().into_bytes())
    }

    /// The key the message with this hash is sealed with, its own.
    fn object_key(&self, hash: &Hash) -> ObjectKey {
        ObjectKey(self.derive(&[CONTENT_LABEL, hash]))
    }

    /// Where a Mailbox's unfinished upload of the message with this hash is, and its own key.
    pub fn partial(&self, mailbox_id: Uuid, hash: &Hash) -> Slot {
        let key = self.derive(&[PARTIAL_CONTENT_LABEL, mailbox_id.as_bytes(), hash]);
        let name = self.hidden(PARTIAL_NAME_LABEL, hash);
        let whose = Whose {
            workspace_id: self.workspace_id,
            mailbox_id,
        };
        Slot::new(whose, &name, ObjectKey(key))
    }
}

/// Where a Workspace's objects are stored.
fn prefix(workspace_id: Uuid) -> String {
    format!("workspaces/{workspace_id}/raw/")
}

/// What a Workspace key's encryption is bound to: its Workspace.
fn bound(workspace_id: Uuid) -> Vec<u8> {
    format!("workspace-key:{workspace_id}").into_bytes()
}

/// A stored message, found, ready to read.
pub struct Stored {
    name: String,
    key: ObjectKey,
    layout: Layout,
}

impl Stored {
    /// The message's length in bytes.
    pub fn len(&self) -> u64 {
        self.layout.plain_len
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Stored mail: the objects, and the master key Workspace keys are
/// encrypted under.
#[derive(Clone)]
pub struct Storage {
    pub blobs: Arc<dyn Blobs>,
    pub master_key: MasterKey,
}

impl Storage {
    /// The Workspace's key, or nothing if it has none: it has never
    /// received mail, or is being deleted.
    pub async fn key(
        &self,
        conn: &mut PgConnection,
        workspace_id: Uuid,
    ) -> Result<Option<WorkspaceKey>, jobs::Error> {
        let Some(row) = sqlx::query!(
            "SELECT key, nonce, master_key_version FROM workspace_keys WHERE workspace_id = $1",
            workspace_id
        )
        .fetch_optional(&mut *conn)
        .await?
        else {
            return Ok(None);
        };
        if row.master_key_version != self.master_key.version() {
            return Err(format!(
                "Workspace {workspace_id}'s key is under master key version {}, not {}",
                row.master_key_version,
                self.master_key.version()
            )
            .into());
        }
        let key = self
            .master_key
            .open(&row.key, &row.nonce, &bound(workspace_id))?
            .try_into()
            .map_err(|_| format!("Workspace {workspace_id}'s key isn't 32 bytes"))?;
        Ok(Some(WorkspaceKey { workspace_id, key }))
    }

    /// The Workspace's key, made if it has none, for storing mail it
    /// receives. A key made here is committed, by `actor`, before it is
    /// returned, so an object stored under it outlives a delivery that then
    /// fails, and a retry finds the object under the same name. Deliveries
    /// that each make one at once all end with the one that was stored.
    pub async fn key_for_delivery(
        &self,
        db: &PgPool,
        actor: &Actor,
        workspace_id: Uuid,
    ) -> Result<WorkspaceKey, jobs::Error> {
        if let Some(key) = self.key(&mut *db.acquire().await?, workspace_id).await? {
            return Ok(key);
        }
        let mut key = [0u8; 32];
        getrandom::fill(&mut key).expect("the operating system's random source");
        let (sealed, nonce) = self.master_key.seal(&key, &bound(workspace_id));
        let mut tx = audit::begin(db, &actor.clone().into()).await?;
        // Another delivery's key, inserted first, wins: this waits for it
        // to commit, then inserts nothing.
        sqlx::query!(
            "INSERT INTO workspace_keys (workspace_id, key, nonce, master_key_version)
             VALUES ($1, $2, $3, $4)
             ON CONFLICT (workspace_id) DO NOTHING",
            workspace_id,
            sealed,
            &nonce[..],
            self.master_key.version()
        )
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        self.key(&mut *db.acquire().await?, workspace_id)
            .await?
            .ok_or_else(|| {
                format!("Workspace {workspace_id} was deleted while receiving mail").into()
            })
    }

    /// Stores a raw message, encrypted, under its Workspace's key, for a Message or a Delivery of
    /// this Mailbox to name, and returns its hash, or nothing if the Mailbox is gone. A message
    /// already stored isn't written again.
    ///
    /// It is held first ([`clean_up`]), so the clean-up keeps it for 24 hours, even if this stops
    /// part-way. Never call it with a Mailbox held.
    ///
    /// The Workspace may be deleted while its message is written, and its
    /// `raw-delete` job may have finished before the write lands. So once
    /// written, the key is looked up again: if it is gone, another
    /// `raw-delete` job is queued, the object is deleted here at once if it
    /// can be, and the delivery fails. If the key is still there, the
    /// deletion hasn't committed, so its job runs later and finds the object.
    pub async fn store(
        &self,
        db: &PgPool,
        key: &WorkspaceKey,
        mailbox_id: Uuid,
        raw: Bytes,
    ) -> Result<Option<Hash>, jobs::Error> {
        let hashed = raw.clone();
        let hash = tokio::task::spawn_blocking(move || hash(&hashed)).await?;
        self.store_hashed(db, key, mailbox_id, hash, raw).await
    }

    /// As [`Storage::store`], for a raw message whose hash has been worked out already.
    pub(crate) async fn store_hashed(
        &self,
        db: &PgPool,
        key: &WorkspaceKey,
        mailbox_id: Uuid,
        hash: Hash,
        raw: Bytes,
    ) -> Result<Option<Hash>, jobs::Error> {
        if !clean_up::hold(db, key.workspace_id, mailbox_id, &hash).await? {
            return Ok(None);
        }
        let name = key.object_name(&hash);
        if self.blobs.size(&name).await?.is_some() {
            return Ok(Some(hash));
        }
        let object_key = key.object_key(&hash);
        // Sealing 50 MB takes a moment: off the async threads.
        let sealed = tokio::task::spawn_blocking(move || sealed::seal(&object_key, &raw)).await?;
        self.blobs.put(&name, sealed.into()).await?;
        let kept = sqlx::query_scalar!(
            r#"SELECT EXISTS (SELECT 1 FROM workspace_keys WHERE workspace_id = $1) AS "kept!""#,
            key.workspace_id
        )
        .fetch_one(db)
        .await?;
        if !kept {
            jobs::queue(&mut *db.acquire().await?, delete_job(key.workspace_id)).await?;
            self.blobs.delete(&name).await?;
            return Err(format!(
                "Workspace {} was deleted while its mail was stored",
                key.workspace_id
            )
            .into());
        }
        Ok(Some(hash))
    }

    /// The stored message with this hash, or nothing if the Workspace has
    /// none.
    pub async fn find(
        &self,
        key: &WorkspaceKey,
        hash: &Hash,
    ) -> Result<Option<Stored>, jobs::Error> {
        let name = key.object_name(hash);
        let Some(size) = self.blobs.size(&name).await? else {
            return Ok(None);
        };
        let layout = Layout::of(size).ok_or(sealed::Broken)?;
        Ok(Some(Stored {
            name,
            key: key.object_key(hash),
            layout,
        }))
    }

    /// The names of the objects that Messages and unfinished Deliveries need and the object storage
    /// doesn't have, for bringing them back after a restore or a mistake (docs/deleted-mail.md).
    /// What they need is `needed_raw`, which [`clean_up`] keeps by too.
    ///
    /// Each Workspace's rows are read before its objects are listed. A
    /// delivery stores its object before its Message, so mail arriving
    /// meanwhile is never taken for missing.
    pub async fn missing(&self, db: &PgPool) -> Result<Vec<String>, jobs::Error> {
        let workspaces = sqlx::query_scalar!("SELECT id FROM workspaces ORDER BY id")
            .fetch_all(db)
            .await?;
        let mut missing = Vec::new();
        for workspace_id in workspaces {
            let hashes = sqlx::query_scalar!(
                r#"SELECT DISTINCT raw_hash AS "raw_hash!" FROM needed_raw
                   WHERE workspace_id = $1"#,
                workspace_id
            )
            .fetch_all(db)
            .await?;
            if hashes.is_empty() {
                continue;
            }
            let key = self
                .key(&mut *db.acquire().await?, workspace_id)
                .await?
                .ok_or_else(|| {
                    format!("Workspace {workspace_id} needs stored mail but has no key")
                })?;
            let stored: HashSet<String> = self
                .blobs
                .list(&prefix(workspace_id), usize::MAX)
                .await?
                .into_iter()
                .collect();
            for hash in hashes {
                let hash = hash.try_into().map_err(|_| "a hash isn't 32 bytes")?;
                let name = key.object_name(&hash);
                if !stored.contains(&name) {
                    missing.push(name);
                }
            }
        }
        Ok(missing)
    }

    /// The bytes in `range` of a stored message, decrypting only the chunks
    /// they are in. An empty range of a message that isn't empty reads
    /// nothing; an empty message's one chunk is always opened.
    pub async fn read(&self, stored: &Stored, range: Range<u64>) -> Result<Vec<u8>, jobs::Error> {
        if range.is_empty() && !stored.is_empty() {
            return Ok(Vec::new());
        }
        let span = stored.layout.span(range);
        let sealed = self.blobs.read(&stored.name, span.sealed.clone()).await?;
        let (layout, key) = (stored.layout, stored.key.clone());
        // Opening 25 MB takes a moment too.
        let opened = tokio::task::spawn_blocking(move || layout.open(&key, &span, &sealed));
        Ok(opened.await??)
    }
}

/// The `raw-delete` job, added to `kinds`.
pub fn kinds(kinds: Kinds, storage: &Storage) -> Kinds {
    let storage = storage.clone();
    kinds
        .add(DELETE_JOB, move |conn, job| {
            let storage = storage.clone();
            Box::pin(async move { delete_objects(conn, job, &storage).await })
        })
        .on_death(DELETE_JOB, |conn, job, _error| {
            Box::pin(gave_up_deleting(conn, job))
        })
}

/// The `raw-delete` job for a Workspace. The trigger on `workspaces`
/// queues the same.
fn delete_job(workspace_id: Uuid) -> NewJob {
    NewJob::new(DELETE_JOB)
        .payload(json!({ "workspace_id": workspace_id }))
        .key(format!("{DELETE_JOB}:{workspace_id}"))
}

/// The Workspace a `raw-delete` job is for, from its payload.
fn deleted_workspace(job: &Job) -> Result<Uuid, jobs::Error> {
    job.payload["workspace_id"]
        .as_str()
        .and_then(|id| id.parse().ok())
        .ok_or_else(|| format!("no workspace_id in {}", job.payload).into())
}

/// What a dead `raw-delete` job leaves: a fresh one a day later, so a long
/// outage at the object storage doesn't leave a deleted Workspace's mail
/// there for good.
async fn gave_up_deleting(conn: &mut PgConnection, job: &Job) -> Result<(), jobs::Error> {
    let workspace_id = deleted_workspace(job)?;
    jobs::queue(
        conn,
        delete_job(workspace_id).after(std::time::Duration::from_secs(24 * 60 * 60)),
    )
    .await?;
    Ok(())
}

/// The `raw-delete` job: removes a deleted Workspace's objects, a batch at
/// a time, queueing itself again while any are left. A job for a Workspace
/// that still exists, which only a job queued by hand can be, removes
/// nothing.
async fn delete_objects(
    conn: &mut PgConnection,
    job: &Job,
    storage: &Storage,
) -> Result<(), jobs::Error> {
    let workspace_id = deleted_workspace(job)?;
    let exists = sqlx::query_scalar!(
        r#"SELECT EXISTS (SELECT 1 FROM workspaces WHERE id = $1) AS "exists!""#,
        workspace_id
    )
    .fetch_one(&mut *conn)
    .await?;
    if exists {
        tracing::warn!(%workspace_id, "a raw-delete job for a Workspace that exists: its objects are kept");
        return Ok(());
    }
    let names = storage
        .blobs
        .list(&prefix(workspace_id), DELETE_BATCH)
        .await?;
    for name in &names {
        storage.blobs.delete(name).await?;
    }
    if names.len() == DELETE_BATCH {
        jobs::queue(conn, delete_job(workspace_id)).await?;
    }
    tracing::info!(%workspace_id, count = names.len(), "deleted a deleted Workspace's objects");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hashes_read_only_as_64_lowercase_hex_characters() {
        let hash = hash(b"a message");
        assert_eq!(parse_hash(&hex(&hash)), Some(hash));
        assert_eq!(parse_hash(&hex(&hash).to_uppercase()), None);
        assert_eq!(parse_hash(&hex(&hash)[1..]), None);
        assert_eq!(parse_hash(&format!("{}0", hex(&hash))), None);
        assert_eq!(parse_hash(&"g".repeat(64)), None);
    }

    #[test]
    fn names_hide_the_hash_and_differ_between_workspaces() {
        let one = WorkspaceKey {
            workspace_id: Uuid::nil(),
            key: [1; 32],
        };
        let two = WorkspaceKey {
            workspace_id: Uuid::nil(),
            key: [2; 32],
        };
        let hash = hash(b"a message");
        let name = one.object_name(&hash);
        assert!(name.starts_with("workspaces/00000000-0000-0000-0000-000000000000/raw/"));
        assert!(!name.contains(&hex(&hash)));
        assert_eq!(name, one.object_name(&hash));
        assert_ne!(name, two.object_name(&hash));
    }
}
