//! The ingest worker: stores, threads and files each message Postfix
//! delivers over LMTP (docs/receiving-mail.md).
//!
//! [`Ingest::deliver`] takes one message and its recipients and gives each
//! recipient its outcome: delivered only once the raw message is in object
//! storage and its Message committed, so Postfix keeps the message and
//! tries again on anything else. A retried delivery is byte for byte the
//! same, and merges with whatever an earlier try stored.

use bytes::Bytes;
use posthouse_mime::ParsedMessage;
use serde_json::json;
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, PgPool};
use std::time::Duration;
use uuid::Uuid;

use crate::address::BaseAddress;
use crate::audit::Actor;
use crate::delivery_report;
use crate::jobs;
use crate::mailbox::{HeldMailbox, MailboxWrite};
use crate::storage::{Hash, Storage};
use crate::uploads::Upload;

/// How long one Mailbox's delivery may take before it is rolled back and
/// Postfix is told to try again.
pub const TIME_LIMIT: Duration = Duration::from_secs(2 * 60);
/// How long a whole delivery may take, whatever its Mailboxes. Postfix
/// waits 10 minutes for the replies (`lmtp_data_done_timeout`), and then
/// tries every recipient again, so the replies must come well before.
pub const DEADLINE: Duration = Duration::from_secs(8 * 60);

/// What one recipient's delivery came to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Stored and committed.
    Delivered,
    /// No such Address, or its Domain isn't Verified or later: Postfix
    /// bounces it.
    NoSuchAddress,
    /// Anything that failed: Postfix keeps the message and tries again.
    TryLater,
}

impl Outcome {
    /// The LMTP reply for this recipient.
    pub fn reply(self) -> &'static str {
        match self {
            Self::Delivered => "250 2.0.0 Delivered",
            Self::NoSuchAddress => "550 5.1.1 No such address",
            Self::TryLater => "451 4.3.0 Try again later",
        }
    }

    fn code(self) -> u16 {
        match self {
            Self::Delivered => 250,
            Self::NoSuchAddress => 550,
            Self::TryLater => 451,
        }
    }
}

/// The ingest worker: where it stores what it receives.
#[derive(Clone)]
pub struct Ingest {
    db: PgPool,
    storage: Storage,
    time_limit: Duration,
    deadline: Duration,
}

/// A recipient, as Postfix gave it, and where its mail goes.
struct Recipient {
    /// As Postfix gave it, lower-cased, with any +tag kept.
    address: String,
    /// Its Workspace and Mailbox, if it has an Address mail is taken for.
    found: Option<(Uuid, Uuid)>,
}

/// The Label a message is filed under.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Filed {
    Inbox,
    Junk,
    /// One being written, which its writer has read.
    Drafts,
    /// One the Mailbox sent itself, so it is Read from the start.
    Sent,
}

impl Filed {
    fn role(self) -> &'static str {
        match self {
            Self::Inbox => "inbox",
            Self::Junk => "junk",
            Self::Drafts => "drafts",
            Self::Sent => "sent",
        }
    }
}

/// What a Mailbox's delivery did.
enum Done {
    /// A new Message.
    New(Uuid),
    /// A copy of a Message already there, which gained the recipients.
    Merged(Uuid),
}

impl Ingest {
    pub fn new(db: PgPool, storage: Storage) -> Self {
        Self {
            db,
            storage,
            time_limit: TIME_LIMIT,
            deadline: DEADLINE,
        }
    }

    /// The same, with another time limit for each Mailbox's delivery.
    pub fn time_limit(mut self, limit: Duration) -> Self {
        self.time_limit = limit;
        self
    }

    /// The same, with another deadline for the whole delivery.
    pub fn deadline(mut self, limit: Duration) -> Self {
        self.deadline = limit;
        self
    }

    /// Delivers `raw` to each of `recipients`, giving each its outcome, in
    /// the same order. Recipients that deliver into one Mailbox make one
    /// Message there, and share its outcome.
    pub async fn deliver(&self, raw: Bytes, recipients: &[String]) -> Vec<Outcome> {
        let deadline = tokio::time::Instant::now() + self.deadline;
        let top_headers = headers::all(&raw);
        let queue_id = headers::queue_id(&top_headers);
        let actor = Actor::ingest(queue_id.as_deref());
        // The lookup counts against the deadline too: a lock on the
        // Addresses mustn't hold the delivery past Postfix's wait.
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        let recipients = match tokio::time::timeout(left, self.find(recipients)).await {
            Ok(Ok(found)) => found,
            Ok(Err(error)) => {
                tracing::warn!(queue_id, %error, outcome = 451, "couldn't look up a delivery's recipients");
                return vec![Outcome::TryLater; recipients.len()];
            }
            Err(_) => {
                tracing::warn!(
                    queue_id,
                    outcome = 451,
                    "looking up a delivery's recipients took too long"
                );
                return vec![Outcome::TryLater; recipients.len()];
            }
        };
        let mut outcomes: Vec<Option<Outcome>> = recipients
            .iter()
            .map(|r| r.found.is_none().then_some(Outcome::NoSuchAddress))
            .collect();
        for _ in recipients.iter().filter(|r| r.found.is_none()) {
            tracing::info!(queue_id, outcome = 550, "no such address");
        }
        if outcomes.iter().all(Option::is_some) {
            return outcomes.into_iter().flatten().collect();
        }

        let parsed = {
            let raw = raw.clone();
            match tokio::task::spawn_blocking(move || read(&raw)).await {
                Ok(parsed) => parsed,
                // Every retry would fail the same way, so the message is
                // stored with no fields, as bytes that aren't a message are.
                Err(error) => {
                    tracing::error!(queue_id, %error, "couldn't parse a message: storing it unread");
                    ParsedMessage::default()
                }
            }
        };
        let filed = match headers::verdict(&top_headers) {
            Some(filed) => filed,
            None => {
                // Postfix tempfails mail while Rspamd is down, so this is
                // mail that came round it.
                tracing::warn!(queue_id, "a message arrived without Rspamd's verdict");
                Filed::Inbox
            }
        };

        // Each Mailbox once, in the order its first recipient came.
        let mut mailboxes: Vec<(Uuid, Uuid)> = Vec::new();
        for (workspace, mailbox) in recipients.iter().filter_map(|r| r.found) {
            if !mailboxes.iter().any(|(_, m)| *m == mailbox) {
                mailboxes.push((workspace, mailbox));
            }
        }
        for (workspace_id, mailbox_id) in mailboxes {
            let delivered_to: Vec<String> = recipients
                .iter()
                .filter(|r| r.found.is_some_and(|(_, m)| m == mailbox_id))
                .map(|r| r.address.clone())
                .collect();
            let delivery = self.deliver_to(
                &actor,
                workspace_id,
                mailbox_id,
                &raw,
                &parsed,
                filed,
                &delivered_to,
            );
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            let outcome = match tokio::time::timeout(self.time_limit.min(left), delivery).await {
                Ok(Ok(Some(done))) => {
                    let (kind, message_id) = match done {
                        Done::New(id) => ("new", id),
                        Done::Merged(id) => ("merged", id),
                    };
                    tracing::info!(
                        queue_id,
                        %mailbox_id,
                        %message_id,
                        kind,
                        label = filed.role(),
                        outcome = Outcome::Delivered.code(),
                        "delivered"
                    );
                    Outcome::Delivered
                }
                Ok(Ok(None)) => {
                    tracing::info!(queue_id, %mailbox_id, outcome = 550, "the Mailbox is gone");
                    Outcome::NoSuchAddress
                }
                Ok(Err(error)) => {
                    tracing::warn!(queue_id, %mailbox_id, %error, outcome = 451, "couldn't deliver");
                    Outcome::TryLater
                }
                Err(_) => {
                    tracing::warn!(queue_id, %mailbox_id, outcome = 451, "a delivery took too long");
                    Outcome::TryLater
                }
            };
            for (recipient, slot) in recipients.iter().zip(outcomes.iter_mut()) {
                if recipient.found.is_some_and(|(_, m)| m == mailbox_id) {
                    *slot = Some(outcome);
                }
            }
        }
        outcomes
            .into_iter()
            .map(|o| o.unwrap_or(Outcome::TryLater))
            .collect()
    }

    /// Where each recipient's mail goes: its base Address
    /// ([`BaseAddress`]), at a Domain that is Verified or later.
    async fn find(&self, recipients: &[String]) -> sqlx::Result<Vec<Recipient>> {
        let addresses: Vec<String> = recipients.iter().map(|r| r.to_lowercase()).collect();
        let (local_parts, domains): (Vec<String>, Vec<String>) = addresses
            .iter()
            .map(|address| match BaseAddress::of(address) {
                Some(base) => (base.local_part, base.domain),
                None => (String::new(), String::new()),
            })
            .unzip();
        let rows = sqlx::query!(
            r#"SELECT r.i AS "i!", a.workspace_id AS "workspace_id?", a.mailbox_id AS "mailbox_id?"
               FROM unnest($1::text[], $2::text[]) WITH ORDINALITY AS r(local_part, domain, i)
               LEFT JOIN domains d ON d.name = r.domain AND d.stage <> 'unverified'
               LEFT JOIN addresses a ON a.domain_id = d.id AND a.local_part = r.local_part
               ORDER BY r.i"#,
            &local_parts,
            &domains
        )
        .fetch_all(&self.db)
        .await?;
        Ok(addresses
            .into_iter()
            .zip(rows)
            .map(|(address, row)| Recipient {
                address,
                found: row.workspace_id.zip(row.mailbox_id),
            })
            .collect())
    }

    /// Stores the message and gives one Mailbox its Message, or adds the
    /// recipients to the copy already there. Nothing if the Mailbox is gone.
    #[allow(clippy::too_many_arguments)]
    async fn deliver_to(
        &self,
        actor: &Actor,
        workspace_id: Uuid,
        mailbox_id: Uuid,
        raw: &Bytes,
        parsed: &ParsedMessage,
        filed: Filed,
        delivered_to: &[String],
    ) -> Result<Option<Done>, jobs::Error> {
        let key = self
            .storage
            .key_for_delivery(&self.db, actor, workspace_id)
            .await?;
        let stored = self
            .storage
            .store(&self.db, &key, mailbox_id, raw.clone())
            .await?;
        let Some(hash) = stored else {
            return Ok(None);
        };
        if let Some(id) = self.merge(mailbox_id, &hash, delivered_to).await? {
            return Ok(Some(Done::Merged(id)));
        }
        let Some(mut write) = MailboxWrite::begin(&self.db, mailbox_id, actor).await? else {
            return Ok(None);
        };
        // The Mailbox is locked now, so no other delivery can add the copy.
        // One may have just before.
        let there = sqlx::query_scalar!(
            "SELECT id FROM messages WHERE mailbox_id = $1 AND raw_hash = $2",
            mailbox_id,
            &hash[..]
        )
        .fetch_optional(&mut *write)
        .await?;
        if there.is_some() {
            drop(write);
            // If the copy went meanwhile, Postfix tries again and stores it
            // afresh: a 550 here would bounce mail that was delivered.
            let id = self
                .merge(mailbox_id, &hash, delivered_to)
                .await?
                .ok_or("the copy to merge with went while merging")?;
            return Ok(Some(Done::Merged(id)));
        }
        let message_id = file(
            &mut write,
            parsed,
            &hash,
            raw.len(),
            filed,
            delivered_to,
            None,
        )
        .await?;
        write.commit().await?;
        Ok(Some(Done::New(message_id)))
    }

    /// Adds the recipients to the Mailbox's copy of the message, if it has
    /// one. That changes nothing a Device sees, so it takes no version.
    async fn merge(
        &self,
        mailbox_id: Uuid,
        hash: &Hash,
        delivered_to: &[String],
    ) -> sqlx::Result<Option<Uuid>> {
        sqlx::query_scalar!(
            "UPDATE messages
             SET delivered_to = ARRAY(SELECT DISTINCT a FROM unnest(delivered_to || $3::text[]) AS a
                                      ORDER BY a)
             WHERE mailbox_id = $1 AND raw_hash = $2
             RETURNING id",
            mailbox_id,
            &hash[..],
            delivered_to
        )
        .fetch_optional(&self.db)
        .await
    }
}

/// Adds a message the Mailbox doesn't have yet: its Message, in this Thread or
/// the one it joins by [`thread`], under its Label, at the write's version. The
/// raw message is in object storage already.
pub(crate) async fn file(
    write: &mut MailboxWrite,
    parsed: &ParsedMessage,
    hash: &Hash,
    size: usize,
    filed: Filed,
    delivered_to: &[String],
    thread_id: Option<Uuid>,
) -> Result<Uuid, jobs::Error> {
    let mailbox_id = write.mailbox_id();
    let label_id = label(write, mailbox_id, filed).await?;
    let thread_id = match thread_id {
        Some(id) => id,
        None => {
            let references = references(parsed);
            let keys = Keys {
                subject_key: &parsed.subject_key,
                message_id: parsed.message_id.as_deref(),
                references: &references,
            };
            let version = write.version();
            thread(write, mailbox_id, version, &keys, filed == Filed::Junk).await?
        }
    };
    let mut delivered_to = delivered_to.to_vec();
    delivered_to.sort();
    delivered_to.dedup();
    let new = NewMessage {
        id: None,
        thread_id,
        delivered_to: &delivered_to,
        read: filed == Filed::Sent,
        was_sent: false,
    };
    let version = write.version();
    let message_id = insert(write, mailbox_id, version, parsed, hash, size, new).await?;
    sqlx::query!(
        "INSERT INTO message_labels (mailbox_id, message_id, label_id) VALUES ($1, $2, $3)",
        mailbox_id,
        message_id,
        label_id
    )
    .execute(&mut **write)
    .await?;
    Ok(message_id)
}

/// What a new Message has that its raw message doesn't say.
pub(crate) struct NewMessage<'a> {
    /// Its ID, if a Device chose it.
    pub(crate) id: Option<Uuid>,
    pub(crate) thread_id: Uuid,
    pub(crate) delivered_to: &'a [String],
    pub(crate) read: bool,
    /// Whether it is a draft whose message went already.
    pub(crate) was_sent: bool,
}

/// Adds a Message with no Labels, and what it refers to.
pub(crate) async fn insert(
    held: &mut PgConnection,
    mailbox_id: Uuid,
    version: i64,
    parsed: &ParsedMessage,
    hash: &Hash,
    size: usize,
    new: NewMessage<'_>,
) -> sqlx::Result<Uuid> {
    let message_id = sqlx::query_scalar!(
        "INSERT INTO messages (mailbox_id, thread_id, version, raw_hash, size, received_at,
                               date, from_addresses, to_addresses, cc_addresses,
                               reply_to_addresses, subject, message_id_header, snippet,
                               attachments, attachment_spans, delivered_to, read, id, was_sent)
         VALUES ($1, $2, $3, $4, $5, now(), $6::text::timestamptz, $7, $8, $9, $10, $11, $12,
                 $13, $14, $15, $16, $17, coalesce($18, uuidv7()), $19)
         RETURNING id",
        mailbox_id,
        new.thread_id,
        version,
        &hash[..],
        i64::try_from(size).unwrap_or(i64::MAX),
        date(parsed.date.as_deref()),
        json!(parsed.from),
        json!(parsed.to),
        json!(parsed.cc),
        json!(parsed.reply_to),
        parsed.subject,
        parsed.message_id,
        parsed.snippet,
        json!(parsed.attachments),
        spans(parsed),
        new.delivered_to,
        new.read,
        new.id,
        new.was_sent
    )
    .fetch_one(&mut *held)
    .await?;
    refer(held, mailbox_id, message_id, parsed).await?;
    Ok(message_id)
}

/// Puts what a new raw message says in the place of what a Message's last one did. It counts as
/// received now, so the last draft saved is the first listed.
pub(crate) async fn replace_raw(
    held: &mut PgConnection,
    mailbox_id: Uuid,
    message_id: Uuid,
    version: i64,
    Upload {
        hash, size, parsed, ..
    }: &Upload,
) -> sqlx::Result<()> {
    sqlx::query!(
        "UPDATE messages
         SET version = $3, raw_hash = $4, size = $5, received_at = now(),
             date = $6::text::timestamptz, from_addresses = $7, to_addresses = $8,
             cc_addresses = $9, reply_to_addresses = $10, subject = $11, message_id_header = $12,
             snippet = $13, attachments = $14, attachment_spans = $15
         WHERE mailbox_id = $1 AND id = $2",
        mailbox_id,
        message_id,
        version,
        &hash[..],
        i64::try_from(*size).unwrap_or(i64::MAX),
        date(parsed.date.as_deref()),
        json!(parsed.from),
        json!(parsed.to),
        json!(parsed.cc),
        json!(parsed.reply_to),
        parsed.subject,
        parsed.message_id,
        parsed.snippet,
        json!(parsed.attachments),
        spans(parsed)
    )
    .execute(&mut *held)
    .await?;
    sqlx::query!(
        "DELETE FROM message_references WHERE mailbox_id = $1 AND message_id = $2",
        mailbox_id,
        message_id
    )
    .execute(&mut *held)
    .await?;
    refer(held, mailbox_id, message_id, parsed).await
}

/// Where each attachment lies in the raw message, by its part.
fn spans(parsed: &ParsedMessage) -> serde_json::Value {
    let spans: std::collections::BTreeMap<&str, &posthouse_mime::AttachmentSpan> = parsed
        .attachment_spans
        .iter()
        .map(|span| (span.part.as_str(), span))
        .collect();
    json!(spans)
}

async fn refer(
    held: &mut PgConnection,
    mailbox_id: Uuid,
    message_id: Uuid,
    parsed: &ParsedMessage,
) -> sqlx::Result<()> {
    sqlx::query!(
        "INSERT INTO message_references (mailbox_id, message_id, referenced)
         SELECT $1, $2, unnest($3::bytea[])",
        mailbox_id,
        message_id,
        &references(parsed) as &[Vec<u8>]
    )
    .execute(held)
    .await?;
    Ok(())
}

/// The Thread a new draft joins: that of what it replies to, or one of its own. That one has the
/// draft's ID if it can, so that a Device can show the draft in it before the server has answered.
pub(crate) async fn thread_draft(
    held: &mut PgConnection,
    mailbox_id: Uuid,
    version: i64,
    parsed: &ParsedMessage,
    draft_id: Uuid,
) -> sqlx::Result<Uuid> {
    let references = references(parsed);
    if !references.is_empty() {
        let keys = Keys {
            subject_key: &parsed.subject_key,
            // A copy of a draft has the Message-ID of the one it was made from, and isn't in its
            // Thread for that.
            message_id: None,
            references: &references,
        };
        return thread(held, mailbox_id, version, &keys, false).await;
    }
    sqlx::query_scalar!(
        "INSERT INTO threads (mailbox_id, subject_key, id)
         SELECT $1, $2, CASE WHEN EXISTS (SELECT 1 FROM threads WHERE mailbox_id = $1 AND id = $3)
                             THEN uuidv7() ELSE $3 END
         RETURNING id",
        mailbox_id,
        parsed.subject_key,
        draft_id
    )
    .fetch_one(held)
    .await
}

/// Puts a Message the Mailbox has already under Sent and makes it Read. It is a
/// draft no more, nor one whose message went already, and keeps its other Labels. One that all this
/// is so of already takes no new version, so no Device fetches it again.
pub(crate) async fn file_under_sent(
    held: &mut PgConnection,
    mailbox_id: Uuid,
    version: i64,
    message_id: Uuid,
) -> sqlx::Result<()> {
    let label_id = label(held, mailbox_id, Filed::Sent).await?;
    let added = sqlx::query!(
        "INSERT INTO message_labels (mailbox_id, message_id, label_id) VALUES ($1, $2, $3)
         ON CONFLICT DO NOTHING",
        mailbox_id,
        message_id,
        label_id
    )
    .execute(&mut *held)
    .await?
    .rows_affected()
        > 0;
    let removed = sqlx::query!(
        "DELETE FROM message_labels c USING labels l
         WHERE c.mailbox_id = $1 AND c.message_id = $2
           AND l.mailbox_id = c.mailbox_id AND l.id = c.label_id AND l.role = 'drafts'",
        mailbox_id,
        message_id
    )
    .execute(&mut *held)
    .await?
    .rows_affected()
        > 0;
    sqlx::query!(
        "UPDATE messages SET read = true, was_sent = false, version = $3
         WHERE mailbox_id = $1 AND id = $2 AND ($4 OR NOT read)",
        mailbox_id,
        message_id,
        version,
        added || removed
    )
    .execute(held)
    .await?;
    Ok(())
}

/// The Mailbox's Label that a message filed this way goes under.
pub(crate) async fn label(
    held: &mut PgConnection,
    mailbox_id: Uuid,
    filed: Filed,
) -> sqlx::Result<Uuid> {
    sqlx::query_scalar!(
        "SELECT id FROM labels WHERE mailbox_id = $1 AND role = $2",
        mailbox_id,
        filed.role()
    )
    .fetch_optional(held)
    .await?
    .ok_or_else(|| {
        let missing = format!("Mailbox {mailbox_id} has no {} label", filed.role());
        sqlx::Error::Decode(missing.into())
    })
}

/// The most `References` IDs followed: the nearest ancestors.
const MAX_REFERENCES: usize = 100;
/// The longest Message-ID followed, a header line's limit.
const MAX_ID_LENGTH: usize = 998;

/// The Message-IDs a message refers to, as their `utf8_sha256` in Postgres:
/// its `In-Reply-To`, and the last 100 of its `References`, skipping any
/// too long to be real. Each once, and never its own.
fn references(parsed: &ParsedMessage) -> Vec<Vec<u8>> {
    let last = parsed.references.len().saturating_sub(MAX_REFERENCES);
    let mut hashes: Vec<Vec<u8>> = Vec::new();
    for id in parsed.in_reply_to.iter().chain(&parsed.references[last..]) {
        if id.len() > MAX_ID_LENGTH || Some(id) == parsed.message_id.as_ref() {
            continue;
        }
        let hash = id_hash(id);
        if !hashes.contains(&hash) {
            hashes.push(hash);
        }
    }
    hashes
}

/// A Message-ID as Postgres's `utf8_sha256` hashes it.
fn id_hash(id: &str) -> Vec<u8> {
    Sha256::digest(id.as_bytes()).to_vec()
}

/// What a Message is threaded by.
struct Keys<'a> {
    subject_key: &'a str,
    /// Its own Message-ID.
    message_id: Option<&'a str>,
    /// The Message-IDs it refers to, as [`references`] gives them.
    references: &'a [Vec<u8>],
}

/// The Thread a new Message joins, or one taken out of Junk, at the version of the write that
/// holds the Mailbox.
///
/// Junk starts a Thread of its own, which nothing else joins. Other mail
/// joins the Threads it is linked to, whose subject key matches its own: the
/// Threads of the Messages it refers to or shares its Message-ID with, and
/// of those that refer to it, which arrived before it. When it links more
/// than one, the later Threads' Messages move into the earliest, at the new
/// version. With none, it starts a Thread.
///
/// `infra/recovery/paste-message.sql` follows the same rule for a Message
/// brought back by hand (docs/adr/0032): change both.
async fn thread(
    held: &mut PgConnection,
    mailbox_id: Uuid,
    version: i64,
    keys: &Keys<'_>,
    junk: bool,
) -> sqlx::Result<Uuid> {
    let own = keys
        .message_id
        .filter(|id| id.len() <= MAX_ID_LENGTH)
        .map(id_hash);
    let linked = if junk {
        Vec::new()
    } else {
        let mut ids = keys.references.to_vec();
        ids.extend(own.clone());
        sqlx::query_scalar!(
            "SELECT t.id FROM threads t
             WHERE t.mailbox_id = $1 AND NOT t.junk AND t.subject_key = $2
               AND t.id IN (
                   SELECT m.thread_id FROM messages m
                   WHERE m.mailbox_id = $1 AND utf8_sha256(m.message_id_header) = ANY($3)
                   UNION
                   SELECT m.thread_id FROM message_references r
                   JOIN messages m ON m.mailbox_id = r.mailbox_id AND m.id = r.message_id
                   WHERE r.mailbox_id = $1 AND r.referenced = $4)
             ORDER BY t.created_at, t.id",
            mailbox_id,
            keys.subject_key,
            &ids as &[Vec<u8>],
            own
        )
        .fetch_all(&mut *held)
        .await?
    };
    let Some((&earliest, later)) = linked.split_first() else {
        return start_thread(held, mailbox_id, keys.subject_key, junk).await;
    };
    if !later.is_empty() {
        sqlx::query!(
            "UPDATE messages SET thread_id = $2, version = $3
             WHERE mailbox_id = $1 AND thread_id = ANY($4)",
            mailbox_id,
            earliest,
            version,
            later
        )
        .execute(&mut *held)
        .await?;
        sqlx::query!(
            "DELETE FROM threads WHERE mailbox_id = $1 AND id = ANY($2)",
            mailbox_id,
            later
        )
        .execute(&mut *held)
        .await?;
    }
    Ok(earliest)
}

/// Starts a Thread for a Message. Nothing joins one that is `junk`.
pub(crate) async fn start_thread(
    held: &mut PgConnection,
    mailbox_id: Uuid,
    subject_key: &str,
    junk: bool,
) -> sqlx::Result<Uuid> {
    sqlx::query_scalar!(
        "INSERT INTO threads (mailbox_id, subject_key, junk) VALUES ($1, $2, $3) RETURNING id",
        mailbox_id,
        subject_key,
        junk
    )
    .fetch_one(held)
    .await
}

/// Threads Messages again that have just gained Junk, or lost it, as if they had just arrived with
/// it or without it, in the order they came. A report goes back to the Thread of the message it is
/// about. A Thread left with no Messages goes.
pub(crate) async fn thread_again(
    held: &mut HeldMailbox,
    message_ids: &[Uuid],
    junk: bool,
) -> sqlx::Result<()> {
    let mailbox_id = held.mailbox_id();
    let version = held.take_version().await?;
    let messages = sqlx::query!(
        r#"SELECT m.id, m.thread_id, m.raw_hash, m.subject, m.message_id_header,
                  ARRAY(SELECT r.referenced FROM message_references r
                        WHERE r.mailbox_id = m.mailbox_id AND r.message_id = m.id) AS "references!"
           FROM messages m
           WHERE m.mailbox_id = $1 AND m.id = ANY($2)
           ORDER BY m.received_at, m.id"#,
        mailbox_id,
        message_ids
    )
    .fetch_all(&mut **held)
    .await?;
    for message in &messages {
        // Not the Thread's key: a report may have been in the Thread of the message it is about,
        // whose subject isn't its own.
        let keys = Keys {
            subject_key: &posthouse_mime::subject_key(&message.subject),
            message_id: message.message_id_header.as_deref(),
            references: &message.references,
        };
        let about = if junk {
            None
        } else {
            delivery_report::thread_of_report(held, mailbox_id, &message.raw_hash).await?
        };
        let thread_id = match about {
            Some(id) => id,
            None => thread(held, mailbox_id, version, &keys, junk).await?,
        };
        sqlx::query!(
            "UPDATE messages SET thread_id = $3, version = $4 WHERE mailbox_id = $1 AND id = $2",
            mailbox_id,
            message.id,
            thread_id,
            version
        )
        .execute(&mut **held)
        .await?;
    }
    let left: Vec<Uuid> = messages.iter().map(|message| message.thread_id).collect();
    remove_empty_threads(held, &left).await
}

/// Removes those of the Threads that have no Messages left.
pub(crate) async fn remove_empty_threads(
    held: &mut HeldMailbox,
    thread_ids: &[Uuid],
) -> sqlx::Result<()> {
    let mailbox_id = held.mailbox_id();
    sqlx::query!(
        "DELETE FROM threads t WHERE t.mailbox_id = $1 AND t.id = ANY($2)
           AND NOT EXISTS (SELECT 1 FROM messages m
                           WHERE m.mailbox_id = t.mailbox_id AND m.thread_id = t.id)",
        mailbox_id,
        thread_ids
    )
    .execute(&mut **held)
    .await?;
    Ok(())
}

/// The `Date` header for Postgres: only a time it can hold, with a year from
/// 1 to 9999, so no sender's date can stop a message being stored.
fn date(date: Option<&str>) -> Option<String> {
    let timestamp: jiff::Timestamp = date?.parse().ok()?;
    // 0001-01-01T00:00:00Z to 9999-12-31T23:59:59Z.
    (-62_135_596_800..=253_402_300_799)
        .contains(&timestamp.as_second())
        .then(|| timestamp.to_string())
}

/// The message, parsed, with nothing in it Postgres can't store.
pub(crate) fn read(raw: &[u8]) -> ParsedMessage {
    clean(posthouse_mime::parse(raw))
}

/// The parsed message without NUL characters, which Postgres's `text` and
/// `jsonb` refuse: a malformed message is still stored.
fn clean(mut parsed: ParsedMessage) -> ParsedMessage {
    fn strip(text: &mut String) {
        if text.contains('\0') {
            text.retain(|c| c != '\0');
        }
    }
    for person in parsed
        .from
        .iter_mut()
        .chain(&mut parsed.to)
        .chain(&mut parsed.cc)
        .chain(&mut parsed.bcc)
        .chain(&mut parsed.reply_to)
    {
        strip(&mut person.address);
        if let Some(name) = &mut person.name {
            strip(name);
        }
    }
    if parsed.subject.contains('\0') {
        strip(&mut parsed.subject);
        // From the subject as it is stored, which a Message taken out of Junk is threaded by.
        parsed.subject_key = posthouse_mime::subject_key(&parsed.subject);
    }
    strip(&mut parsed.snippet);
    if let Some(id) = &mut parsed.message_id {
        strip(id);
    }
    // As the stored Message-ID is, so replies find it.
    for id in parsed.in_reply_to.iter_mut().chain(&mut parsed.references) {
        strip(id);
    }
    for attachment in &mut parsed.attachments {
        strip(&mut attachment.part);
        strip(&mut attachment.content_type);
        if let Some(filename) = &mut attachment.filename {
            strip(filename);
        }
    }
    // A span whose type holds a NUL isn't kept: stripped, it would differ
    // from the type parsing the whole message gives, so a download of that
    // part parses the whole message instead.
    parsed.attachment_spans.retain(|span| {
        !span.content_type.contains('\0')
            && !span.charset.as_ref().is_some_and(|c| c.contains('\0'))
    });
    for span in &mut parsed.attachment_spans {
        strip(&mut span.part);
    }
    parsed
}

/// Reading the few headers ingest needs straight from the raw message.
mod headers {
    use super::Filed;

    /// Where Rspamd's verdict files the message, or nothing if Rspamd
    /// added neither of its headers.
    ///
    /// Rspamd removes every incoming copy of its headers and adds its own,
    /// and only the top copy of each is read. The message is Junk when the
    /// action in `X-Rspamd-Action` is `add header` or `rewrite subject`, or
    /// when `X-Spamd-Result` lists the symbol `DMARC_POLICY_QUARANTINE`.
    /// Rspamd's `reject` never arrives here, since it refuses that mail
    /// during SMTP.
    pub fn verdict(headers: &[(String, String)]) -> Option<Filed> {
        let result = top(headers, "x-spamd-result");
        let action = top(headers, "x-rspamd-action");
        if result.is_none() && action.is_none() {
            return None;
        }
        // Each is read on its own: either is a verdict.
        let (result, action) = (result.unwrap_or_default(), action.unwrap_or_default());
        let spam = matches!(
            action.to_ascii_lowercase().as_str(),
            "add header" | "rewrite subject"
        );
        // `default: False [0.40 / 15.00]; SYMBOL(score)[options]; …`. An
        // entry's options can hold the sender's text, so only the name
        // before its score counts.
        let quarantined = result.split(';').skip(1).any(|entry| {
            entry.trim().split_once('(').map(|(name, _)| name) == Some("DMARC_POLICY_QUARANTINE")
        });
        Some(if spam || quarantined {
            Filed::Junk
        } else {
            Filed::Inbox
        })
    }

    /// The headers before the first blank line, unfolded, as name and
    /// value, in order.
    pub fn all(raw: &[u8]) -> Vec<(String, String)> {
        let mut headers: Vec<(String, String)> = Vec::new();
        for line in raw.split(|&b| b == b'\n') {
            let line = line.strip_suffix(b"\r").unwrap_or(line);
            if line.is_empty() {
                break;
            }
            let line = String::from_utf8_lossy(line);
            if line.starts_with([' ', '\t']) {
                if let Some((_, value)) = headers.last_mut() {
                    value.push(' ');
                    value.push_str(line.trim());
                }
                continue;
            }
            // A name is taken only as written, with nothing before the
            // colon: Rspamd strips only its headers' exact names, so a
            // forged `X-Rspamd-Action :` must never read as its own.
            if let Some((name, value)) = line.split_once(':') {
                headers.push((name.to_ascii_lowercase(), value.trim().to_owned()));
            }
        }
        headers
    }

    /// The first header with this name, in lower case.
    pub fn top<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
        headers
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, value)| value.as_str())
    }

    /// Postfix's queue ID, from the `Received` header it adds on top:
    /// `… by mx (Postfix) with ESMTP id 17B40C6D19 …`.
    pub fn queue_id(headers: &[(String, String)]) -> Option<String> {
        let received = top(headers, "received")?;
        let words: Vec<&str> = received.split_whitespace().collect();
        let with = words.iter().position(|w| *w == "with")?;
        let id = words[with..].iter().position(|w| *w == "id")? + with;
        let id = words.get(id + 1)?.trim_end_matches(';');
        // Only one Postfix could have written, since it is logged and goes
        // to Sentry: letters and digits.
        (!id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric())).then(|| id.to_owned())
    }
}
