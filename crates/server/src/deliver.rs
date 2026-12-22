//! Sending a message to the outside world (docs/sending-mail.md): [`send`]
//! files it in the sender's Mailbox and makes its Delivery, and the
//! `deliver` job hands that to the outbound Postfix.

use std::collections::HashSet;
use std::fmt;
use std::time::Duration;

use bytes::Bytes;
use serde_json::json;
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use crate::address::BaseAddress;
use crate::audit::Actor;
use crate::ingest::{self, Filed};
use crate::jobs::{self, Job, Kinds, NewJob};
use crate::mailbox::MailboxWrite;
use crate::outbound::Outbound;
use crate::storage::{Hash, Storage};

/// The job that hands a Delivery to the outbound Postfix.
pub const DELIVER_JOB: &str = "deliver";
/// How long a held Delivery waits before the job looks again. Allowing the
/// Workspace to send brings it forward.
const LOOK_AGAIN: Duration = Duration::from_secs(5 * 60);

/// Why a message wasn't sent. None of them holds an address.
#[derive(Debug)]
pub enum Refused {
    /// Its From header must name one Address, the one it is sent from.
    From,
    NoRecipients,
    /// This many of its recipients have an address mail can't be sent to.
    BadRecipients(usize),
    /// The From Address delivers into no Mailbox.
    NoSuchAddress,
    /// The From Address's Domain isn't Sending-ready or later.
    NotSendingReady,
    /// The Workspace hasn't been allowed to send, or was paused.
    NotAllowed,
    /// Something broke.
    Failed(jobs::Error),
}

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::From => f.write_str(
                "the message's From must name one person, at the Address it is sent from",
            ),
            Self::NoRecipients => f.write_str("the message names nobody in To, Cc or Bcc"),
            Self::BadRecipients(count) => write!(
                f,
                "mail can't be sent to {count} of the addresses in To, Cc and Bcc"
            ),
            Self::NoSuchAddress => {
                f.write_str("the From Address doesn't deliver into any Workspace's Mailbox")
            }
            Self::NotSendingReady => f.write_str("the From Address's Domain isn't Sending-ready"),
            Self::NotAllowed => {
                f.write_str("the Workspace isn't allowed to send, or its sending is paused")
            }
            Self::Failed(error) => write!(f, "couldn't send it: {error}"),
        }
    }
}

impl std::error::Error for Refused {}

impl From<sqlx::Error> for Refused {
    fn from(error: sqlx::Error) -> Self {
        Self::Failed(error.into())
    }
}

impl From<jobs::Error> for Refused {
    fn from(error: jobs::Error) -> Self {
        Self::Failed(error)
    }
}

/// Sends a raw message, whose lines end in CRLF, from this Address: files it
/// in the Mailbox the Address delivers into, under Sent, and makes the
/// Delivery that takes it to everyone in its To, Cc and Bcc. What is stored
/// keeps its Bcc header. Returns the Delivery's ID.
pub async fn send(
    db: &PgPool,
    storage: &Storage,
    actor: &Actor,
    address: &str,
    raw: Vec<u8>,
) -> Result<Uuid, Refused> {
    let parsed = ingest::read(&raw);
    let sender = match &parsed.from[..] {
        [from] if from.address.eq_ignore_ascii_case(address) => from.address.clone(),
        _ => return Err(Refused::From),
    };
    let base = BaseAddress::of(&sender)
        .filter(|_| sendable(&sender))
        .ok_or(Refused::From)?;
    let recipients = recipients(&parsed)?;

    let from = sqlx::query!(
        r#"SELECT a.workspace_id, a.mailbox_id, w.sending_allowed,
                  d.stage IN ('sending_ready', 'receiving') AS "sending_ready!"
           FROM addresses a
           JOIN domains d ON d.id = a.domain_id
           JOIN workspaces w ON w.id = a.workspace_id
           WHERE d.name = $1 AND d.stage <> 'unverified' AND a.local_part = $2"#,
        base.domain,
        base.local_part
    )
    .fetch_optional(db)
    .await?
    .ok_or(Refused::NoSuchAddress)?;
    if !from.sending_ready {
        return Err(Refused::NotSendingReady);
    }
    if !from.sending_allowed {
        return Err(Refused::NotAllowed);
    }

    let raw = Bytes::from(raw);
    let key = storage
        .key_for_delivery(db, actor, from.workspace_id)
        .await?;
    let hash = storage.store(db, &key, raw.clone()).await?;
    let mut write = MailboxWrite::begin(db, from.mailbox_id, actor)
        .await?
        .ok_or(Refused::NoSuchAddress)?;
    // The same file sent again is the same Message, with another Delivery.
    let there = sqlx::query_scalar!(
        "SELECT id FROM messages WHERE mailbox_id = $1 AND raw_hash = $2",
        from.mailbox_id,
        &hash[..]
    )
    .fetch_optional(&mut *write)
    .await?;
    let message_id = match there {
        Some(id) => id,
        None => ingest::file(&mut write, &parsed, &hash, raw.len(), Filed::Sent, &[]).await?,
    };
    let delivery_id = sqlx::query_scalar!(
        "INSERT INTO deliveries (workspace_id, mailbox_id, message_id, raw_hash, sender, recipients)
         VALUES ($1, $2, $3, $4, $5, $6)
         RETURNING id",
        from.workspace_id,
        from.mailbox_id,
        message_id,
        &hash[..],
        sender,
        &recipients
    )
    .fetch_one(&mut *write)
    .await?;
    jobs::queue(&mut write, job(delivery_id, Duration::ZERO)).await?;
    write.commit().await?;
    tracing::info!(
        %delivery_id,
        mailbox_id = %from.mailbox_id,
        %message_id,
        recipients = recipients.len(),
        "a Delivery is waiting"
    );
    Ok(delivery_id)
}

/// Everyone in the message's To, Cc and Bcc, each once whatever its case.
fn recipients(parsed: &posthouse_mime::ParsedMessage) -> Result<Vec<String>, Refused> {
    let mut seen = HashSet::new();
    let recipients: Vec<String> = parsed
        .to
        .iter()
        .chain(&parsed.cc)
        .chain(&parsed.bcc)
        .filter(|person| seen.insert(person.address.to_lowercase()))
        .map(|person| person.address.clone())
        .collect();
    let bad = recipients.iter().filter(|a| !sendable(a)).count();
    match (recipients.len(), bad) {
        (0, _) => Err(Refused::NoRecipients),
        (_, 0) => Ok(recipients),
        (_, bad) => Err(Refused::BadRecipients(bad)),
    }
}

/// Whether an address from a header can go on the envelope as it is. A
/// header can hold anything, so nothing that could end the address early,
/// such as a space, a line ending or a `>`, is let through. That refuses a
/// quoted local part too, which hardly anyone has.
fn sendable(address: &str) -> bool {
    let Some((local_part, domain)) = address.split_once('@') else {
        return false;
    };
    !local_part.is_empty()
        && domain.split('.').count() > 1
        && domain.split('.').all(|label| !label.is_empty())
        && !address
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || "<>()[]\\,;:\"".contains(c))
        && !domain.contains('@')
}

/// The `deliver` job for a Delivery, due this long from now.
pub(crate) fn job(delivery_id: Uuid, after: Duration) -> NewJob {
    NewJob::new(DELIVER_JOB)
        .payload(json!({ "delivery_id": delivery_id }))
        .key(format!("{DELIVER_JOB}:{delivery_id}"))
        .after(after)
}

/// The Delivery a `deliver` job is for, from its payload.
fn delivery_of(job: &Job) -> Result<Uuid, jobs::Error> {
    job.payload["delivery_id"]
        .as_str()
        .and_then(|id| id.parse().ok())
        .ok_or_else(|| format!("no delivery_id in {}", job.payload).into())
}

/// The `deliver` job, added to `kinds`. Its results are written through
/// `db`, outside the job's own transaction.
pub fn kinds(kinds: Kinds, db: &PgPool, storage: &Storage, outbound: &Outbound) -> Kinds {
    let (db, storage, outbound) = (db.clone(), storage.clone(), outbound.clone());
    kinds
        .add(DELIVER_JOB, move |conn, job| {
            let (db, storage, outbound) = (db.clone(), storage.clone(), outbound.clone());
            Box::pin(async move { deliver(conn, job, &db, &storage, &outbound).await })
        })
        .on_death(DELIVER_JOB, |conn, job, _error| {
            Box::pin(async move {
                settle(conn, delivery_of(job)?, "failed").await?;
                Ok(())
            })
        })
}

/// Hands one Delivery to the outbound Postfix, if it is still waiting. It is
/// held while its Workspace may not send, or its Domain isn't Sending-ready:
/// the job finishes, having queued itself to look again, so holding one uses
/// up no tries.
async fn deliver(
    conn: &mut PgConnection,
    job: &Job,
    db: &PgPool,
    storage: &Storage,
    outbound: &Outbound,
) -> Result<(), jobs::Error> {
    let delivery_id = delivery_of(job)?;
    // Read without locking the row: its state is written on another
    // connection, which would wait for this one.
    let Some(delivery) = sqlx::query!(
        r#"SELECT d.workspace_id, d.raw_hash, d.sender, d.recipients, d.state,
                  w.sending_allowed AND EXISTS (
                      SELECT 1 FROM domains
                      WHERE workspace_id = d.workspace_id
                        AND name = lower(split_part(d.sender, '@', 2))
                        AND stage IN ('sending_ready', 'receiving')
                  ) AS "may_go!"
           FROM deliveries d JOIN workspaces w ON w.id = d.workspace_id
           WHERE d.id = $1"#,
        delivery_id
    )
    .fetch_optional(&mut *conn)
    .await?
    else {
        // Its Mailbox was deleted, and the Delivery with it.
        tracing::info!(%delivery_id, "a Delivery is gone");
        return Ok(());
    };
    if delivery.state != "waiting" {
        return Ok(());
    }
    if !delivery.may_go {
        tracing::debug!(%delivery_id, "a Delivery is held");
        jobs::queue(conn, self::job(delivery_id, LOOK_AGAIN)).await?;
        return Ok(());
    }

    let hash: Hash = delivery
        .raw_hash
        .try_into()
        .map_err(|_| "the Delivery's hash isn't 32 bytes")?;
    let key = storage
        .key(conn, delivery.workspace_id)
        .await?
        .ok_or("the Workspace has no key")?;
    let stored = storage
        .find(&key, &hash)
        .await?
        .ok_or("the Delivery's message isn't in storage")?;
    let mut message = storage.read(&stored, 0..stored.len()).await?;
    posthouse_mime::strip_bcc(&mut message);

    let accepted = outbound
        .open(&delivery.sender, &delivery.recipients, &message)
        .await?;
    let queue_id = accepted.give(&message).await?;
    settle(&mut *db.acquire().await?, delivery_id, "handed_over").await?;
    tracing::info!(
        %delivery_id,
        queue_id,
        recipients = delivery.recipients.len(),
        "handed over a Delivery"
    );
    Ok(())
}

/// Moves a Delivery that is waiting to `state`.
async fn settle(conn: &mut PgConnection, delivery_id: Uuid, state: &str) -> sqlx::Result<()> {
    sqlx::query!(
        "UPDATE deliveries SET state = $2, state_changed_at = now()
         WHERE id = $1 AND state = 'waiting'",
        delivery_id,
        state
    )
    .execute(conn)
    .await?;
    Ok(())
}
