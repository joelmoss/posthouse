//! DKIM keys (docs/build-plan.md, step 6). Each Domain gets two 2048-bit
//! RSA keys when it becomes Verified, made by the `dkim-publish` job, so
//! making them never holds up a request. `ph1` signs, and `ph2` is the next
//! key, already published for the first rotation.
//!
//! The private keys are kept in Postgres, encrypted with AES-256-GCM under
//! the master key ([`MasterKey`]). The public keys are published at
//! `<selector>.<domain id>.dkim.posthousemail.net`, through a [`Publisher`]:
//! Cloudflare's API in production, a log locally, and memory in tests. The
//! customer's CNAMEs at `<selector>._domainkey.<domain>` point there.
//!
//! Keys are made with the pure-Rust `rsa` crate. Its known timing weakness
//! (RUSTSEC-2023-0071) is in decrypting and signing, which it isn't used
//! for: [`signing`] signs with AWS-LC.

pub mod cloudflare;
pub mod signing;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use futures_util::future::BoxFuture;
use rsa::PrivateKey;
use rsa::pkcs8::{EncodePrivateKey, EncodePublicKey};
use serde_json::json;
use sqlx::{PgConnection, PgPool};
use std::fmt;
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

pub use crate::master_key::MasterKey;

use crate::checks::checker;
use crate::jobs::{self, Job, Kinds, NewJob};

/// The job that makes a Domain's keys, if it has none, and publishes them.
pub const PUBLISH_JOB: &str = "dkim-publish";
/// The job that removes a deleted key's published record, queued by a
/// trigger on `dkim_keys`.
pub const UNPUBLISH_JOB: &str = "dkim-unpublish";

/// Each Domain's selectors: `ph1` signs, `ph2` is the next key.
pub const SELECTORS: [&str; 2] = ["ph1", "ph2"];
/// The zone the keys are published under, in `posthousemail.net`.
pub const ZONE: &str = "dkim.posthousemail.net";
/// The size of each key, in bits.
pub const KEY_BITS: usize = 2048;

/// Where a Domain's key for `selector` is published, which its CNAME points
/// to.
pub fn target(selector: &str, domain_id: Uuid) -> String {
    format!("{selector}.{domain_id}.{ZONE}")
}

/// The name of a Domain's CNAME for `selector`.
pub fn cname(selector: &str, domain: &str) -> String {
    format!("{selector}._domainkey.{domain}")
}

/// A key's DKIM record, from its public key in base64.
pub fn record(public_key: &str) -> String {
    format!("v=DKIM1; k=rsa; p={public_key}")
}

/// What a key's encryption is bound to: its Domain and selector.
fn bound(domain_id: Uuid, selector: &str) -> Vec<u8> {
    format!("dkim:{domain_id}:{selector}").into_bytes()
}

/// Why publishing or removing a record failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PublishFailed(pub String);

impl fmt::Display for PublishFailed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for PublishFailed {}

/// Where DKIM keys are published.
pub trait Publisher: Send + Sync {
    /// Makes `name` hold exactly one TXT record, `value`, replacing any it
    /// held, so publishing again after a failed try leaves one record.
    fn publish<'a>(
        &'a self,
        name: &'a str,
        value: &'a str,
    ) -> BoxFuture<'a, Result<(), PublishFailed>>;

    /// Removes every TXT record at `name`. A name with none is already
    /// removed.
    fn remove<'a>(&'a self, name: &'a str) -> BoxFuture<'a, Result<(), PublishFailed>>;
}

/// The local stack's publisher: it only logs.
pub struct Logged;

impl Publisher for Logged {
    fn publish<'a>(
        &'a self,
        name: &'a str,
        value: &'a str,
    ) -> BoxFuture<'a, Result<(), PublishFailed>> {
        tracing::info!(name, value, "would publish a DKIM key");
        Box::pin(async { Ok(()) })
    }

    fn remove<'a>(&'a self, name: &'a str) -> BoxFuture<'a, Result<(), PublishFailed>> {
        tracing::info!(name, "would remove a DKIM key");
        Box::pin(async { Ok(()) })
    }
}

/// What the DKIM jobs need.
#[derive(Clone)]
pub struct Dkim {
    pub publisher: Arc<dyn Publisher>,
    pub master_key: MasterKey,
}

/// The DKIM jobs, added to `kinds`.
pub fn kinds(kinds: Kinds, dkim: &Dkim) -> Kinds {
    let publish = dkim.clone();
    let unpublish = dkim.clone();
    kinds
        .add(PUBLISH_JOB, move |conn, job| {
            let dkim = publish.clone();
            Box::pin(async move { self::publish(conn, job, &dkim).await })
        })
        .add(UNPUBLISH_JOB, move |_conn, job| {
            let dkim = unpublish.clone();
            Box::pin(async move { self::unpublish(job, &dkim).await })
        })
        .on_death(PUBLISH_JOB, |conn, job, _error| {
            Box::pin(gave_up(conn, job))
        })
        .on_death(UNPUBLISH_JOB, |conn, job, _error| {
            Box::pin(gave_up_removing(conn, job))
        })
}

/// The Domain's `dkim-publish` job.
pub fn publish_job(domain_id: Uuid) -> NewJob {
    NewJob::new(PUBLISH_JOB)
        .payload(json!({ "domain_id": domain_id }))
        .key(format!("{PUBLISH_JOB}:{domain_id}"))
}

/// The `dkim-unpublish` job for the record at `name`. The trigger on
/// `dkim_keys` queues the same.
fn unpublish_job(name: &str) -> NewJob {
    NewJob::new(UNPUBLISH_JOB)
        .payload(json!({ "name": name }))
        .key(format!("{UNPUBLISH_JOB}:{name}"))
}

/// Queues a `dkim-publish` job for every Domain past Unverified that has no
/// keys and none waiting, such as one made Verified by a server from before
/// DKIM keys, or by hand. Run by the hourly clean-up, outside any other
/// transaction, since it waits for a running job with the same key.
pub async fn queue_missing(db: &PgPool) -> sqlx::Result<()> {
    sqlx::query!(
        "INSERT INTO jobs (kind, payload, key)
         SELECT $1, jsonb_build_object('domain_id', d.id), $1 || ':' || d.id
         FROM domains d
         WHERE d.stage <> 'unverified'
           AND NOT EXISTS (SELECT 1 FROM dkim_keys k WHERE k.domain_id = d.id)
         ON CONFLICT (key) WHERE dead_at IS NULL DO NOTHING",
        PUBLISH_JOB
    )
    .execute(db)
    .await?;
    Ok(())
}

/// Removes both of a Domain's records, which a try that failed part-way,
/// or a Domain deleted while its keys were made, can leave.
async fn remove_both(dkim: &Dkim, domain_id: Uuid) -> Result<(), jobs::Error> {
    for selector in SELECTORS {
        dkim.publisher.remove(&target(selector, domain_id)).await?;
    }
    Ok(())
}

/// A Domain's key, encrypted.
pub struct Sealed {
    domain_id: Uuid,
    selector: &'static str,
    public_key: String,
    private_key: Vec<u8>,
    nonce: [u8; 12],
    master_key_version: i32,
}

impl Sealed {
    pub fn new(
        master: &MasterKey,
        domain_id: Uuid,
        selector: &'static str,
        key: &PrivateKey,
    ) -> Result<Self, jobs::Error> {
        let public = key.to_public_key().to_public_key_der()?;
        let (private_key, nonce) =
            master.seal(key.to_pkcs8_der()?.as_bytes(), &bound(domain_id, selector));
        Ok(Self {
            domain_id,
            selector,
            public_key: STANDARD.encode(public.as_bytes()),
            private_key,
            nonce,
            master_key_version: master.version(),
        })
    }

    /// Stores it, which must come after it is published. Returns whether its
    /// Domain was still there to have it.
    pub async fn store(&self, conn: &mut PgConnection) -> sqlx::Result<bool> {
        let stored = sqlx::query!(
            "INSERT INTO dkim_keys
                 (workspace_id, domain_id, selector, public_key, private_key, nonce, master_key_version)
             SELECT workspace_id, id, $2, $3, $4, $5, $6 FROM domains WHERE id = $1",
            self.domain_id,
            self.selector,
            self.public_key,
            self.private_key,
            &self.nonce[..],
            self.master_key_version
        )
        .execute(conn)
        .await?;
        Ok(stored.rows_affected() > 0)
    }
}

/// Makes a 2048-bit key for each selector, off the async threads: it takes
/// a while.
async fn make(master: &MasterKey, domain_id: Uuid) -> Result<Vec<Sealed>, jobs::Error> {
    let master = master.clone();
    tokio::task::spawn_blocking(move || {
        SELECTORS
            .into_iter()
            .map(|selector| {
                let key = PrivateKey::new(&mut getrandom::SysRng, KEY_BITS)?;
                Sealed::new(&master, domain_id, selector, &key)
            })
            .collect::<Result<Vec<_>, jobs::Error>>()
    })
    .await?
}

/// The `dkim-publish` job: makes the Domain's keys if it has none,
/// publishes them, stores them, and has the Domain checked straight away. If
/// publishing fails, the job's writes roll back, and its next try makes new
/// keys, which is harmless: publishing replaces what a name held.
///
/// The keys are stored only after they are published, so the lock their
/// rows take on the Domain isn't held while the publisher answers, which
/// would hold up a Check from the website. A Domain gone by then, or before
/// the job ran, has its records removed: an earlier try may have published
/// one.
async fn publish(conn: &mut PgConnection, job: &Job, dkim: &Dkim) -> Result<(), jobs::Error> {
    let domain_id = crate::checks::domain_id(job)?;
    if crate::checks::domain(conn, job).await?.is_none() {
        return remove_both(dkim, domain_id).await;
    }
    let has_keys = sqlx::query_scalar!(
        r#"SELECT EXISTS (SELECT 1 FROM dkim_keys WHERE domain_id = $1) AS "has!""#,
        domain_id
    )
    .fetch_one(&mut *conn)
    .await?;
    if has_keys {
        return Ok(());
    }
    // First: inserting the keys locks the Domain's row against a Check
    // applying its result, so queueing the Check after them could deadlock
    // with a running one (see `jobs::queue`). It can't run before this job
    // commits: the row it adds or brings forward is this transaction's.
    jobs::queue_or_bring_forward(conn, checker::now(domain_id)).await?;
    let made = make(&dkim.master_key, domain_id).await?;
    for key in &made {
        dkim.publisher
            .publish(&target(key.selector, domain_id), &record(&key.public_key))
            .await?;
    }
    for key in &made {
        if !key.store(conn).await? {
            // Deleted while its keys were made.
            return remove_both(dkim, domain_id).await;
        }
    }
    tracing::info!(%domain_id, "published a domain's DKIM keys");
    Ok(())
}

/// What a dead `dkim-publish` job leaves: a fresh one a day later, so a long
/// outage at the publisher doesn't leave the Domain without keys for good.
async fn gave_up(conn: &mut PgConnection, job: &Job) -> Result<(), jobs::Error> {
    let domain_id = crate::checks::domain_id(job)?;
    jobs::queue(
        conn,
        publish_job(domain_id).after(Duration::from_secs(24 * 60 * 60)),
    )
    .await?;
    Ok(())
}

/// What a dead `dkim-unpublish` job leaves: a fresh one a day later, so a
/// long outage at the publisher doesn't leave the record published for good.
async fn gave_up_removing(conn: &mut PgConnection, job: &Job) -> Result<(), jobs::Error> {
    let name = record_name(job)?;
    jobs::queue(
        conn,
        unpublish_job(name).after(Duration::from_secs(24 * 60 * 60)),
    )
    .await?;
    Ok(())
}

/// The record a `dkim-unpublish` job removes, from its payload.
fn record_name(job: &Job) -> Result<&str, jobs::Error> {
    job.payload["name"]
        .as_str()
        .filter(|name| name.ends_with(&format!(".{ZONE}")))
        .ok_or_else(|| format!("no DKIM record name in {}", job.payload).into())
}

/// The `dkim-unpublish` job: removes a deleted key's record.
async fn unpublish(job: &Job, dkim: &Dkim) -> Result<(), jobs::Error> {
    let name = record_name(job)?;
    dkim.publisher.remove(name).await?;
    tracing::info!(name, "removed a deleted DKIM key's record");
    Ok(())
}

/// A Domain's key, decrypted. It has no `Debug`, so it can't be logged.
pub struct Key {
    /// As its DKIM record has it, in base64.
    pub public_key: String,
    /// The private key, as PKCS#8 DER.
    pub pkcs8: Vec<u8>,
}

/// The Domain's key for `selector`, decrypted, or nothing if it has none.
pub async fn private_key(
    conn: &mut PgConnection,
    master: &MasterKey,
    domain_id: Uuid,
    selector: &str,
) -> Result<Option<Key>, jobs::Error> {
    let Some(row) = sqlx::query!(
        "SELECT public_key, private_key, nonce, master_key_version FROM dkim_keys
         WHERE domain_id = $1 AND selector = $2",
        domain_id,
        selector
    )
    .fetch_optional(conn)
    .await?
    else {
        return Ok(None);
    };
    if row.master_key_version != master.version() {
        return Err(format!(
            "the key is under master key version {}, not {}",
            row.master_key_version,
            master.version()
        )
        .into());
    }
    let pkcs8 = master.open(&row.private_key, &row.nonce, &bound(domain_id, selector))?;
    Ok(Some(Key {
        public_key: row.public_key,
        pkcs8,
    }))
}
