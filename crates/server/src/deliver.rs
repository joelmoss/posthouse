//! Sending a message to the outside world (docs/sending-mail.md): [`send`]
//! files a message file in the sender's Mailbox and makes its Delivery, and the
//! `deliver` job hands that to the outbound Postfix. A Device's send
//! (`drafts::send`) goes by the same checks, and makes its Delivery here too.

use std::collections::HashSet;
use std::fmt;
use std::time::Duration;

use bytes::Bytes;
use posthouse_protocol::Addresses;
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use crate::address::{self, BaseAddress};
use crate::audit::{self, Acting, Actor};
use crate::checks::reviews::Hold;
use crate::daily_limit::{self, DailyLimits};
use crate::db;
use crate::delivery_report;
use crate::dkim::signing::{SIGNING, Signer};
use crate::history;
use crate::ingest::{self, Filed};
use crate::jobs::{self, Job, Kinds, NewJob};
use crate::mailbox::MailboxWrite;
use crate::outbound::{self, Outbound};
use crate::rspamd::Rspamd;
use crate::storage::{BlobError, Hash, Storage};
use crate::suppressed;

/// The job that hands a Delivery to the outbound Postfix.
pub const DELIVER_JOB: &str = "deliver";
/// How long a held Delivery waits before the job looks again. Allowing the
/// Workspace to send brings it forward, and so does clearing its Domain's
/// Reviews.
const LOOK_AGAIN: Duration = Duration::from_secs(5 * 60);

/// How long a Delivery is tried for, as Postfix's own queue does. Time held
/// because its Domain isn't Sending-ready counts, so old mail doesn't go out
/// weeks later. Time its Workspace was paused, or its Domain in review,
/// doesn't.
const TRY_FOR: Duration = Duration::from_secs(5 * 24 * 60 * 60);
/// How long it may fail to go before Joel is told.
const LATE: Duration = Duration::from_secs(60 * 60);
/// The waits between tries: a minute at first, then longer.
const SHORTEST_WAIT: Duration = Duration::from_secs(60);
const LONGEST_WAIT: Duration = Duration::from_secs(30 * 60);

/// The most recipients a message may have. Postfix takes no more in one
/// transaction (its `smtpd_recipient_limit`), however often it is asked.
pub const MAX_RECIPIENTS: usize = 1000;

/// The header that starts every message sent, holding `<Delivery ID>:<which
/// handover>`. Postfix logs it, and a bounce gives it back.
pub const ID_HEADER: &str = "X-Posthouse-Delivery";

const UNCERTAIN: &str = "a Delivery is uncertain: Postfix may or may not have it";
/// Told apart by its text, so that nobody takes a log without its name for proof that it never
/// went.
const DOUBTFUL: &str = "a Delivery is uncertain: a Device first tried it before a restore, so it \
                        may have gone under another ID, and Postfix's log can't rule that out by \
                        this one";

/// The headers that name a sender other than From. Nothing is ever sent with one, since it would be
/// signed as if the Domain vouched for it.
const OTHER_SENDERS: &[&str] = &["Sender", "Resent-*"];

/// Why a message wasn't sent. None of them says an address, printed either way.
#[derive(Debug)]
pub enum Refused {
    /// Its From header must name one Address, the one it is sent from.
    From,
    /// A line among its headers is no header, or has a name mail can't hold.
    /// It may be the start of its text.
    NotAHeader,
    /// It has a Sender header, or one that begins with Resent-, which names somebody From doesn't.
    AnotherSender,
    NoRecipients,
    /// These headers, of its To, Cc and Bcc, name somebody with no address,
    /// who wouldn't be sent it.
    WithoutAddress(Vec<&'static str>),
    /// It has this many recipients, more than [`MAX_RECIPIENTS`].
    TooManyRecipients(usize),
    /// This many of its recipients have an address mail can't be sent to.
    BadRecipients(usize),
    /// The From Address delivers into no Mailbox, or not into the one it is sent from.
    NoSuchAddress,
    /// The From Address's Domain isn't Sending-ready or later.
    NotSendingReady,
    /// The Workspace hasn't been allowed to send, or was paused.
    NotAllowed,
    /// The From Address's Domain has an open Review.
    InReview,
    /// A person decided against the From Address's Domain.
    DomainRefused,
    /// These of its recipients are Suppressed addresses of the Workspace.
    Suppressed(Addresses),
    /// It would take the Workspace past its limit for today.
    DailyLimit {
        recipients: i64,
        /// How many more can be sent to today.
        left: i64,
        limit: i64,
        /// The earliest it could go, in Unix seconds. Nothing if it is to more than any day allows.
        retry_at: Option<i64>,
    },
    /// Something broke.
    Failed(jobs::Error),
}

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::From => f.write_str(
                "the message must have one From header, naming one person, at the Address it is \
                 sent from",
            ),
            Self::AnotherSender => {
                f.write_str("the message has a Sender header, or one that begins with Resent-")
            }
            Self::NotAHeader => f.write_str(
                "a line among the message's headers isn't a header. Put an empty line before its \
                 text, and only letters, digits and hyphens in a header's name",
            ),
            Self::NoRecipients => f.write_str("the message names nobody in To, Cc or Bcc"),
            Self::WithoutAddress(headers) => write!(
                f,
                "somebody has no address in the message's {}",
                headers.join(" and ")
            ),
            Self::TooManyRecipients(count) => write!(
                f,
                "the message has {count} recipients, and may have at most {MAX_RECIPIENTS}"
            ),
            Self::BadRecipients(count) => write!(
                f,
                "mail can't be sent to {count} of the addresses in To, Cc and Bcc"
            ),
            Self::NoSuchAddress => {
                f.write_str("the From Address doesn't deliver into a Mailbox this can be sent from")
            }
            Self::NotSendingReady => f.write_str("the From Address's Domain isn't Sending-ready"),
            Self::NotAllowed => {
                f.write_str("the Workspace isn't allowed to send, or its sending is paused")
            }
            Self::InReview => f.write_str(
                "the From Address's Domain is being looked at, and can send once that is done",
            ),
            Self::DomainRefused => f.write_str(
                "it was decided that the From Address's Domain can't send mail with Posthouse",
            ),
            Self::Suppressed(Addresses(addresses)) => write!(
                f,
                "earlier mail to {} of its recipients was refused since the address doesn't exist, \
                 so it was sent to nobody",
                addresses.len()
            ),
            Self::DailyLimit {
                recipients,
                left,
                limit,
                retry_at,
            } => {
                write!(
                    f,
                    "the message has {recipients} recipients, and the Workspace has {left} left of \
                     its {limit} for today (UTC)"
                )?;
                match retry_at.and_then(|at| jiff::Timestamp::from_second(at).ok()) {
                    Some(at) => write!(f, ". The earliest it can go is {at}"),
                    None => f.write_str(". It is more than any day's limit"),
                }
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

/// What a raw message's headers say that decides whether it may be sent, beside who they name.
pub struct Headers {
    /// Whether every line before its text belongs to one.
    only: bool,
    /// Whether From is one header, holding one person and nothing else.
    from_one_person: bool,
    pub(crate) name_another_sender: bool,
}

impl Headers {
    pub(crate) fn of(raw: &[u8]) -> Self {
        Self {
            only: posthouse_mime::only_headers_before_the_body(raw),
            from_one_person: posthouse_mime::is_from_one_person(raw),
            name_another_sender: posthouse_mime::has_header(raw, OTHER_SENDERS),
        }
    }
}

/// What a message says of who sends it and who gets it. There is none for a message that could
/// never be sent, whoever may send.
pub(crate) struct Envelope {
    /// The From Address, as the message has it.
    sender: String,
    /// The Address whose Mailbox and Domain it is sent from.
    base: BaseAddress,
    pub(crate) recipients: Vec<String>,
}

impl Envelope {
    /// The message's, or why it can't be sent.
    pub(crate) fn of(
        parsed: &posthouse_mime::ParsedMessage,
        headers: &Headers,
    ) -> Result<Self, Refused> {
        let from = match &parsed.from[..] {
            [from] if headers.from_one_person => from,
            _ => return Err(Refused::From),
        };
        let sender = from.address.clone();
        let base = BaseAddress::of(&sender)
            .filter(|_| sendable(&sender))
            .ok_or(Refused::From)?;
        let recipients = recipients(parsed)?;
        if !headers.only {
            return Err(Refused::NotAHeader);
        }
        Ok(Self {
            sender,
            base,
            recipients,
        })
    }
}

/// Where a From Address delivers, and so whose mail is sent from it.
pub(crate) struct SentFrom {
    workspace_id: Uuid,
    mailbox_id: Uuid,
}

/// Checks that the message may be sent now, from this Mailbox if one is given, and says where it is
/// sent from. Whatever makes a Delivery asks this in the transaction that makes it, so that a pause,
/// a Review or a Domain dropping back that came first counts. One that comes later holds the
/// Delivery.
///
/// It takes the Workspace's row for itself, even if it then refuses. Filing a report that suppresses
/// an address does too, so one that came first counts, whichever Mailbox it is for. And the
/// Workspace's sends take turns to be counted (`daily_limit::count`). So does deciding a Review, so
/// one decided against meanwhile fails this Delivery with the others.
pub(crate) async fn may_send(
    conn: &mut PgConnection,
    envelope: &Envelope,
    mailbox_id: Option<Uuid>,
) -> Result<SentFrom, Refused> {
    // Asked again once the row is held: what is so may have changed while this waited for it.
    sqlx::query!(
        "SELECT w.id FROM addresses a
         JOIN domains d ON d.id = a.domain_id
         JOIN workspaces w ON w.id = a.workspace_id
         WHERE d.name = $1 AND a.local_part = $2
           AND CASE WHEN $3::uuid IS NULL THEN d.stage <> 'unverified'
                    ELSE a.mailbox_id = $3 END
         FOR NO KEY UPDATE OF w",
        envelope.base.domain,
        envelope.base.local_part,
        mailbox_id
    )
    .fetch_optional(&mut *conn)
    .await?;
    // Several Workspaces can have one Unverified Domain, so without a Mailbox it is nobody's.
    let from = sqlx::query!(
        r#"SELECT a.workspace_id, a.mailbox_id, w.sending_allowed,
                  d.stage IN ('sending_ready', 'receiving') AS "sending_ready!",
                  held_by_review(d.id) AS hold
           FROM addresses a
           JOIN domains d ON d.id = a.domain_id
           JOIN workspaces w ON w.id = a.workspace_id
           WHERE d.name = $1 AND a.local_part = $2
             AND CASE WHEN $3::uuid IS NULL THEN d.stage <> 'unverified'
                      ELSE a.mailbox_id = $3 END"#,
        envelope.base.domain,
        envelope.base.local_part,
        mailbox_id
    )
    .fetch_optional(&mut *conn)
    .await?
    .ok_or(Refused::NoSuchAddress)?;
    if !from.sending_allowed {
        return Err(Refused::NotAllowed);
    }
    match Hold::parse(from.hold.as_deref()) {
        Some(Hold::Refused) => return Err(Refused::DomainRefused),
        Some(Hold::InReview) => return Err(Refused::InReview),
        None => {}
    }
    if !from.sending_ready {
        return Err(Refused::NotSendingReady);
    }
    let suppressed = suppressed::among(conn, from.workspace_id, &envelope.recipients).await?;
    if !suppressed.is_empty() {
        return Err(Refused::Suppressed(Addresses(suppressed)));
    }
    Ok(SentFrom {
        workspace_id: from.workspace_id,
        mailbox_id: from.mailbox_id,
    })
}

/// A Delivery just made. It is announced only once it is committed.
pub(crate) struct Made {
    id: Uuid,
    mailbox_id: Uuid,
    message_id: Uuid,
    recipients: usize,
    lost_history: Option<Uuid>,
}

impl Made {
    /// Logs it, or tells Joel if only he can have it sent.
    pub(crate) async fn announce(&self, db: &PgPool) {
        let Self {
            id: delivery_id,
            mailbox_id,
            message_id,
            recipients,
            lost_history,
        } = self;
        let Some(first_tried_in) = *lost_history else {
            tracing::info!(
                %delivery_id, %mailbox_id, %message_id, recipients,
                "a Delivery is waiting"
            );
            return;
        };
        if let Err(error) = tell_of_doubtful(db, *delivery_id, first_tried_in).await {
            // It is accepted all the same, and the clean-up tells him again.
            tracing::warn!(%delivery_id, %error, "couldn't record that Joel was told");
        }
    }
}

const FIRST_HANDOVER: i32 = 1;

/// Tells Joel of a Delivery that a Device first tried before a restore, and then records that he
/// was. In that order, since stopping between the two then tells him twice and not never.
async fn tell_of_doubtful(
    db: &PgPool,
    delivery_id: Uuid,
    first_tried_in: Uuid,
) -> sqlx::Result<()> {
    tracing::error!(%delivery_id, handover = FIRST_HANDOVER, %first_tried_in, "{DOUBTFUL}");
    sqlx::query!(
        "UPDATE deliveries SET doubt_alerted_at = now() WHERE id = $1",
        delivery_id
    )
    .execute(db)
    .await?;
    Ok(())
}

/// Tells Joel of every Delivery first tried before a restore that he has yet to settle, if nobody
/// told him, as when the server stopped just after it was made, or if that was a day ago. No job
/// comes back to one, and its sender sees it as sent. Run by the hourly clean-up.
pub async fn remind_of_doubtful(db: &PgPool) -> sqlx::Result<()> {
    let doubtful = sqlx::query!(
        r#"SELECT id, first_tried_in AS "first_tried_in!" FROM deliveries
           WHERE state = 'uncertain' AND first_tried_in IS NOT NULL AND handovers = $1
             AND (doubt_alerted_at IS NULL OR doubt_alerted_at <= now() - interval '1 day')
           ORDER BY id"#,
        FIRST_HANDOVER
    )
    .fetch_all(db)
    .await?;
    for delivery in doubtful {
        tell_of_doubtful(db, delivery.id, delivery.first_tried_in).await?;
    }
    Ok(())
}

/// Makes the Delivery that takes a Message to its recipients, and queues its job. The Mailbox must
/// be held.
///
/// One first tried in a `lost_history`, which a restore ended, may have gone already. It is
/// uncertain from the start and has no job, so only Joel can have it sent. The handover in doubt is
/// its first, and it keeps that history, which says that its own ID proves nothing.
pub(crate) async fn make(
    conn: &mut PgConnection,
    mailbox_id: Uuid,
    message_id: Uuid,
    raw_hash: &Hash,
    envelope: &Envelope,
    lost_history: Option<Uuid>,
) -> sqlx::Result<Made> {
    let (state, handovers) = match lost_history {
        Some(_) => ("uncertain", FIRST_HANDOVER),
        None => ("waiting", 0),
    };
    let id = sqlx::query_scalar!(
        "INSERT INTO deliveries (workspace_id, mailbox_id, message_id, raw_hash, sender,
                                 recipients, state, handovers, first_tried_in)
         SELECT workspace_id, id, $2, $3, $4, $5, $6, $7, $8 FROM mailboxes WHERE id = $1
         RETURNING id",
        mailbox_id,
        message_id,
        &raw_hash[..],
        envelope.sender,
        &envelope.recipients,
        state,
        handovers,
        lost_history
    )
    .fetch_one(&mut *conn)
    .await?;
    if lost_history.is_none() {
        jobs::queue(conn, job(id, Duration::ZERO)).await?;
    }
    Ok(Made {
        id,
        mailbox_id,
        message_id,
        recipients: envelope.recipients.len(),
        lost_history,
    })
}

/// Sends a raw message, whose lines end in CRLF, from this Address: files it
/// in the Mailbox the Address delivers into, under Sent, and makes the
/// Delivery that takes it to everyone in its To, Cc and Bcc. What is stored
/// keeps its Bcc header. Returns the Delivery's ID.
pub async fn send(
    db: &PgPool,
    storage: &Storage,
    limits: DailyLimits,
    actor: &Actor,
    address: &str,
    raw: Vec<u8>,
) -> Result<Uuid, Refused> {
    let parsed = ingest::read(&raw);
    let envelope = Envelope::of(&parsed, &Headers::of(&raw))?;
    if !envelope.sender.eq_ignore_ascii_case(address) {
        return Err(Refused::From);
    }
    // Before anything is stored, and again once the Mailbox is held.
    let from = may_send(&mut *db.acquire().await?, &envelope, None).await?;

    // If the database was just restored, this makes its older Deliveries
    // uncertain, before there is a new one among them.
    history::current(&mut *db.acquire().await?).await?;
    let raw = Bytes::from(raw);
    let key = storage
        .key_for_delivery(db, actor, from.workspace_id)
        .await?;
    let hash = storage
        .store(db, &key, from.mailbox_id, raw.clone())
        .await?
        .ok_or(Refused::NoSuchAddress)?;
    let mut write = MailboxWrite::begin(db, from.mailbox_id, actor)
        .await?
        .ok_or(Refused::NoSuchAddress)?;
    may_send(&mut write, &envelope, Some(from.mailbox_id)).await?;
    let recipients = envelope.recipients.len();
    daily_limit::count(&mut write, from.mailbox_id, recipients, limits, false).await?;
    // A file the Mailbox has already, sent before or received, is the same
    // Message, with another Delivery.
    let there = sqlx::query_scalar!(
        "SELECT id FROM messages WHERE mailbox_id = $1 AND raw_hash = $2",
        from.mailbox_id,
        &hash[..]
    )
    .fetch_optional(&mut *write)
    .await?;
    let message_id = match there {
        Some(id) => {
            let version = write.version();
            ingest::file_under_sent(&mut write, from.mailbox_id, version, id).await?;
            id
        }
        None => {
            let size = raw.len();
            ingest::file(&mut write, &parsed, &hash, size, Filed::Sent, &[], None).await?
        }
    };
    let made = make(
        &mut write,
        from.mailbox_id,
        message_id,
        &hash,
        &envelope,
        None,
    )
    .await?;
    write.commit().await?;
    made.announce(db).await;
    Ok(made.id)
}

/// Everyone in the message's To, Cc and Bcc, each once whatever its case. It
/// is refused if anyone there couldn't be sent it, rather than sent to the rest.
fn recipients(parsed: &posthouse_mime::ParsedMessage) -> Result<Vec<String>, Refused> {
    if !parsed.without_address.is_empty() {
        return Err(Refused::WithoutAddress(parsed.without_address.clone()));
    }
    let mut seen = HashSet::new();
    let recipients: Vec<String> = parsed
        .to
        .iter()
        .chain(&parsed.cc)
        .chain(&parsed.bcc)
        .filter(|person| seen.insert(address::ignoring_case(&person.address)))
        .map(|person| person.address.clone())
        .collect();
    let bad = recipients.iter().filter(|a| !sendable(a)).count();
    match (recipients.len(), bad) {
        (0, _) => Err(Refused::NoRecipients),
        (count, _) if count > MAX_RECIPIENTS => Err(Refused::TooManyRecipients(count)),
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

/// The Delivery a `deliver` or `report-failure` job is for, from its payload.
pub(crate) fn delivery_of(job: &Job) -> Result<Uuid, jobs::Error> {
    delivery_id(&job.payload).ok_or_else(|| format!("no delivery_id in {}", job.payload).into())
}

fn delivery_id(payload: &Value) -> Option<Uuid> {
    payload["delivery_id"].as_str()?.parse().ok()
}

/// The Delivery a job is for, as it is now. It holds nothing from mail.
pub(crate) struct Subject {
    id: Uuid,
    handovers: i32,
    /// Nothing once the Delivery is gone, with its Mailbox.
    pub(crate) state: Option<String>,
    /// Whether it may have gone under another ID too, so that a log without this one proves
    /// nothing.
    pub(crate) first_tried_before_a_restore: bool,
}

impl Subject {
    /// Its ID and its latest handover, as `list-uncertain` and Postfix's log name it. Only its ID,
    /// if it was never handed over.
    pub(crate) fn name(&self) -> String {
        match self.handovers {
            0 => self.id.to_string(),
            handover => format!("{}:{handover}", self.id),
        }
    }

    /// Whether Postfix was never given the message, so a failed one certainly wasn't sent.
    pub(crate) fn never_handed_over(&self) -> bool {
        self.handovers == 0
    }
}

/// The Delivery a `deliver` job with this payload is for.
pub(crate) async fn subject(
    conn: &mut PgConnection,
    payload: &Value,
) -> sqlx::Result<Option<Subject>> {
    let Some(id) = delivery_id(payload) else {
        return Ok(None);
    };
    let now = sqlx::query!(
        r#"SELECT state, handovers, first_tried_in IS NOT NULL AS "first_tried_before_a_restore!"
           FROM deliveries WHERE id = $1"#,
        id
    )
    .fetch_optional(conn)
    .await?;
    Ok(Some(match now {
        Some(now) => Subject {
            id,
            handovers: now.handovers,
            state: Some(now.state),
            first_tried_before_a_restore: now.first_tried_before_a_restore,
        },
        None => Subject {
            id,
            handovers: 0,
            state: None,
            first_tried_before_a_restore: false,
        },
    }))
}

/// The parts of the mail edge a Delivery goes through.
#[derive(Clone, Debug)]
pub struct Edge {
    pub outbound: Outbound,
    pub rspamd: Rspamd,
}

/// The `deliver` job, and the one that tells the sender when a Delivery fails,
/// added to `kinds`. A Delivery's state is written through `db`, outside the
/// job's own transaction, which rolls back if it fails.
pub fn kinds(kinds: Kinds, db: &PgPool, storage: &Storage, edge: &Edge) -> Kinds {
    let (db, storage, edge) = (db.clone(), storage.clone(), edge.clone());
    let (reports_db, reports_storage) = (db.clone(), storage.clone());
    kinds
        .add(delivery_report::REPORT_JOB, move |conn, job| {
            let (db, storage) = (reports_db.clone(), reports_storage.clone());
            Box::pin(async move { delivery_report::run(conn, job, &db, &storage).await })
        })
        .add(DELIVER_JOB, move |conn, job| {
            let (db, storage, edge) = (db.clone(), storage.clone(), edge.clone());
            Box::pin(async move { deliver(conn, job, &db, &storage, &edge).await })
        })
        .on_death(DELIVER_JOB, |conn, job, _error| Box::pin(died(conn, job)))
}

/// A Delivery that is waiting, as the job read it.
struct Waiting {
    id: Uuid,
    workspace_id: Uuid,
    raw_hash: Vec<u8>,
    sender: String,
    recipients: Vec<String>,
    /// How many times it has been handed over before.
    handovers: i32,
}

/// What came of trying to hand a Delivery over, when nothing broke.
enum Tried {
    /// Postfix has it, or its state says why nobody should try again.
    Settled,
    /// It couldn't be marked, since something changed: look again.
    Changed,
    /// It wasn't taken, for a reason that may pass.
    NotYet(jobs::Error),
}

/// Runs the job: hands its Delivery to the outbound Postfix, if it is waiting
/// and may go.
///
/// It returns an error, which uses up one of the job's tries, only when trying
/// again won't help by itself, such as a permanent refusal. Whatever may pass,
/// and every hold, ends with the job finished and its next run queued.
async fn deliver(
    conn: &mut PgConnection,
    job: &Job,
    db: &PgPool,
    storage: &Storage,
    edge: &Edge,
) -> Result<(), jobs::Error> {
    let delivery_id = delivery_of(job)?;
    // Read without locking the row: its state is written on another
    // connection, which would wait for this one.
    let Some(row) = sqlx::query!(
        r#"SELECT d.workspace_id, d.raw_hash, d.sender, d.recipients, d.state, d.handovers,
                  extract(epoch FROM now() - d.trying_since)::float8 AS "waited!",
                  sending_is_on() AS "sending_on!", w.sending_allowed,
                  EXISTS (
                      SELECT 1 FROM domains
                      WHERE workspace_id = d.workspace_id
                        AND name = lower(split_part(d.sender, '@', 2))
                        AND stage IN ('sending_ready', 'receiving')
                  ) AS "sending_ready!",
                  (SELECT held_by_review(id) FROM domains
                   WHERE workspace_id = d.workspace_id
                     AND name = lower(split_part(d.sender, '@', 2))) AS hold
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
    match row.state.as_str() {
        "waiting" => {}
        // An earlier run began to hand it over, and never said how that went.
        "handing_over" => return uncertain(db, delivery_id, row.handovers).await,
        _ => return Ok(()),
    }

    if !row.sending_on {
        // `sending::turn_on` begins its 5 days.
        tracing::debug!(%delivery_id, "a Delivery is held: sending is off");
        jobs::queue(conn, self::job(delivery_id, LOOK_AGAIN)).await?;
        return Ok(());
    }
    let hold = Hold::parse(row.hold.as_deref());
    if hold == Some(Hold::Refused) {
        // `reviews::decide` fails those that wait. This one came back to waiting since, as when
        // Postfix refused it for now, or Joel resent it.
        return refuse(db, delivery_id).await;
    }
    if hold == Some(Hold::InReview) {
        // `reviews::decide` takes the time it was held off its 5 days.
        tracing::debug!(%delivery_id, "a Delivery is held: its Domain is in review");
        jobs::queue(conn, self::job(delivery_id, LOOK_AGAIN)).await?;
        return Ok(());
    }
    if !row.sending_allowed {
        // `sending::allow` takes the time it was held off its 5 days.
        tracing::debug!(%delivery_id, "a Delivery is held");
        jobs::queue(conn, self::job(delivery_id, LOOK_AGAIN)).await?;
        return Ok(());
    }
    let waited = Duration::from_secs_f64(row.waited.max(0.0));
    if waited >= TRY_FOR {
        return give_up(db, delivery_id).await;
    }
    if !row.sending_ready {
        tracing::debug!(%delivery_id, "a Delivery is held: its Domain isn't Sending-ready");
        // This hold counts towards its 5 days, so Joel hears while he can
        // still put the Domain right.
        if waited >= LATE {
            late(db, delivery_id, &"its Domain isn't Sending-ready".into()).await?;
        }
        jobs::queue(conn, self::job(delivery_id, LOOK_AGAIN)).await?;
        return Ok(());
    }

    let delivery = Waiting {
        id: delivery_id,
        workspace_id: row.workspace_id,
        raw_hash: row.raw_hash,
        sender: row.sender,
        recipients: row.recipients,
        handovers: row.handovers,
    };
    let next = match hand_over(conn, &delivery, db, storage, edge).await? {
        Tried::Settled => return Ok(()),
        Tried::Changed => LOOK_AGAIN,
        Tried::NotYet(error) => {
            tracing::info!(%delivery_id, %error, "a Delivery hasn't gone, and will be tried again");
            if waited >= LATE {
                late(db, delivery_id, &error).await?;
            }
            // As long again as it has waited, within limits.
            waited
                .clamp(SHORTEST_WAIT, LONGEST_WAIT)
                .min(TRY_FOR - waited)
        }
    };
    jobs::queue(conn, self::job(delivery_id, next)).await?;
    Ok(())
}

/// Hands a waiting Delivery over, once.
///
/// Postfix is asked first whether it takes every recipient. Then, before it
/// is given any of the message, the Delivery is marked as handing over, and
/// that is committed. A crash from there on leaves the mark, and a run that
/// finds it never sends.
async fn hand_over(
    conn: &mut PgConnection,
    delivery: &Waiting,
    db: &PgPool,
    storage: &Storage,
    edge: &Edge,
) -> Result<Tried, jobs::Error> {
    let delivery_id = delivery.id;
    let handover = delivery.handovers + 1;
    let message = match stored(conn, delivery, storage).await {
        Ok(message) => message,
        // Object storage out of reach is like Postfix out of reach.
        Err(error) if error.is::<BlobError>() => return Ok(Tried::NotYet(error)),
        Err(error) => return Err(error),
    };
    let (_, domain) = delivery.sender.rsplit_once('@').unwrap_or_default();
    let domain = domain.to_lowercase();
    let signer = Signer::of(conn, &storage.master_key, delivery.workspace_id, &domain);
    // It never goes unsigned. A key may yet be made, or come to be readable.
    let signer = match signer.await {
        Ok(Some(signer)) => signer,
        Ok(None) => return Ok(Tried::NotYet("its Domain has no published DKIM key".into())),
        Err(error) => {
            return Ok(Tried::NotYet(
                format!("its Domain's DKIM key can't be used: {error}").into(),
            ));
        }
    };
    let name = format!("{delivery_id}:{handover}");
    let named = name.clone();
    // Signing 25 MB takes a moment: off the async threads.
    let signing = tokio::task::spawn_blocking(move || {
        as_sent(message, &named, &signer).map(|message| (Bytes::from(message), signer.public_key))
    });
    let (message, public_key) = signing.await??;

    let accepted = match edge
        .outbound
        .open(&delivery.sender, &delivery.recipients, &name, &message)
        .await
    {
        Ok(accepted) => accepted,
        Err(error) if error.is_permanent() => return Err(error.into()),
        Err(error) => return Ok(Tried::NotYet(error.into())),
    };
    if !mark(db, delivery_id, handover, &public_key).await? {
        return Ok(Tried::Changed);
    }
    match accepted.give(&message).await {
        Ok(queue_id) => {
            handed_over(db, delivery_id, handover)
                .await
                // The mark is still there, so the next run won't send it.
                .map_err(|error| {
                    format!("the outbound Postfix took it, and that couldn't be recorded: {error}")
                })?;
            tracing::info!(
                %delivery_id,
                queue_id,
                recipients = delivery.recipients.len(),
                "handed over a Delivery"
            );
            score(&edge.rspamd, delivery_id, &name, message).await;
            Ok(Tried::Settled)
        }
        Err(error @ outbound::Error::Lost(_)) => {
            tracing::info!(%delivery_id, handover, %error, "a Delivery's answer was lost");
            uncertain(db, delivery_id, handover).await?;
            Ok(Tried::Settled)
        }
        Err(error) => {
            if !unmark(db, delivery_id, handover).await? {
                // Another run found the mark meanwhile, and Joel settles it, or
                // Postfix's report of another handover has.
                tracing::warn!(
                    %delivery_id, handover, %error,
                    "a Delivery wasn't taken, and its state had changed meanwhile"
                );
                return Ok(Tried::Settled);
            }
            if error.is_permanent() {
                return Err(error.into());
            }
            Ok(Tried::NotYet(error.into()))
        }
    }
}

/// The message as Postfix is given it, and as it must arrive: with no `Bcc`,
/// nor a sender beside its From, with the name of this handover on top, and
/// signed. It is laid out properly first, or Postfix would do that after it was
/// signed.
fn as_sent(mut message: Vec<u8>, name: &str, signer: &Signer) -> Result<Vec<u8>, jobs::Error> {
    posthouse_mime::strip_headers(&mut message, &["Bcc", ID_HEADER]);
    posthouse_mime::strip_headers(&mut message, OTHER_SENDERS);
    posthouse_mime::lay_out(&mut message);
    if !message.ends_with(b"\r\n") {
        message.extend(b"\r\n");
    }
    // Postfix logs it (edge/postfix-outbound/main.cf).
    let id_header = format!("{ID_HEADER}: {name}\r\n").into_bytes();
    let signed_from = id_header.len();
    message.splice(0..0, id_header);
    let signature = signer.sign(&message)?;
    message.splice(signed_from..signed_from, signature.into_bytes());
    Ok(message)
}

/// Has Rspamd score a message Postfix has taken. It only informs, so a
/// failure changes nothing.
async fn score(rspamd: &Rspamd, delivery_id: Uuid, name: &str, message: Bytes) {
    match rspamd.score(name, message).await {
        Ok(verdict) => tracing::info!(
            %delivery_id,
            score = verdict.score,
            action = verdict.action,
            "Rspamd scored a Delivery"
        ),
        Err(error) => tracing::warn!(%delivery_id, %error, "Rspamd couldn't score a Delivery"),
    }
}

/// The Delivery's raw message, from storage.
async fn stored(
    conn: &mut PgConnection,
    delivery: &Waiting,
    storage: &Storage,
) -> Result<Vec<u8>, jobs::Error> {
    let hash = Hash::try_from(&delivery.raw_hash[..])?;
    let key = storage
        .key(conn, delivery.workspace_id)
        .await?
        .ok_or("the Workspace has no key")?;
    let stored = storage
        .find(&key, &hash)
        .await?
        .ok_or("the Delivery's message isn't in storage")?;
    storage.read(&stored, 0..stored.len()).await
}

/// Marks a waiting Delivery as being handed over, for the `handover`th time.
/// Nothing is marked if it isn't waiting any more, if another run has marked
/// it since this one read it, or if its Workspace was paused, or its Domain
/// dropped back, came to be in review or lost the key the message is signed
/// with, meanwhile. Nor is anything marked unless sending is on in the history
/// the database is in, so nothing goes from one that was restored.
///
/// It shares the Domain's row, which opening a Review takes (`reviews::raise`),
/// and looks for one only then. A single statement would look as it began: a
/// Review that committed while it waited for the Delivery would go unseen.
async fn mark(
    db: &PgPool,
    delivery_id: Uuid,
    handover: i32,
    public_key: &str,
) -> sqlx::Result<bool> {
    let mut tx = db.begin().await?;
    sqlx::query!(
        "SELECT m.id FROM domains m
         JOIN deliveries d ON d.workspace_id = m.workspace_id
                          AND m.name = lower(split_part(d.sender, '@', 2))
         WHERE d.id = $1
         FOR SHARE OF m",
        delivery_id
    )
    .fetch_optional(&mut *tx)
    .await?;
    let marked = sqlx::query!(
        "UPDATE deliveries d
         SET state = 'handing_over', state_changed_at = now(), handovers = $2
         WHERE id = $1 AND state = 'waiting' AND handovers = $2 - 1
           AND sending_is_on()
           AND EXISTS (SELECT 1 FROM workspaces w WHERE w.id = d.workspace_id AND w.sending_allowed)
           AND EXISTS (
               SELECT 1 FROM domains
               JOIN dkim_keys k ON k.domain_id = domains.id
               WHERE domains.workspace_id = d.workspace_id
                 AND name = lower(split_part(d.sender, '@', 2))
                 AND stage IN ('sending_ready', 'receiving')
                 AND held_by_review(domains.id) IS NULL
                 AND k.selector = $3 AND k.public_key = $4)",
        delivery_id,
        handover,
        SIGNING,
        public_key
    )
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(marked.rows_affected() > 0)
}

/// Puts a Delivery Postfix certainly doesn't have back to waiting. Only this
/// handover's own mark is taken off: one that is uncertain by now, or marked
/// again since, is left.
async fn unmark(db: &PgPool, delivery_id: Uuid, handover: i32) -> sqlx::Result<bool> {
    // Left marked, it would be uncertain, though it certainly didn't go.
    let mut conn = db::acquire_patiently(db).await?;
    let unmarked = sqlx::query!(
        "UPDATE deliveries SET state = 'waiting', state_changed_at = now()
         WHERE id = $1 AND state = 'handing_over' AND handovers = $2",
        delivery_id,
        handover
    )
    .execute(&mut *conn)
    .await?;
    Ok(unmarked.rows_affected() > 0)
}

/// Records that Postfix took the message at this handover, as its answer says,
/// or its report that it then gave up. Either is certain, however late it comes.
///
/// So it settles a Delivery that another run has made uncertain, or that was
/// put back to waiting, whichever handover the Delivery is at by now. The number
/// says only which try Postfix took. Each try gives it the same message for the
/// same people, so any of them is proof that it has gone and mustn't go again:
///
/// - An earlier one: its answer was lost, Joel resent it, and Postfix refused
///   that for now. Left waiting, it would go to everyone twice.
/// - A later one: the database was restored from a backup made before it. A
///   resend then uses again the numbers of tries the backup doesn't know, and
///   which of the two Postfix means makes no difference here.
///
/// The higher number is kept, so none is given out again. Nothing can be done
/// once Postfix has taken two handovers: two copies go, and Joel is told.
///
/// He is told of each handover once, as it is first known to be taken. Postfix
/// can send several reports of one, and bring each again.
pub(crate) async fn handed_over(db: &PgPool, delivery_id: Uuid, handover: i32) -> sqlx::Result<()> {
    // Unrecorded, it would be uncertain, though it certainly went.
    let mut conn = db::acquire_patiently(db).await?;
    let news = sqlx::query!(
        r#"UPDATE deliveries d
         SET state = CASE WHEN was.unsettled THEN 'handed_over' ELSE d.state END,
             state_changed_at = CASE WHEN was.unsettled THEN now() ELSE d.state_changed_at END,
             handovers = greatest(d.handovers, $2),
             taken_handovers = CASE WHEN was.known THEN d.taken_handovers
                                    ELSE d.taken_handovers || $2 END
         FROM (SELECT id, state, handovers, taken_handovers,
                      state IN ('waiting', 'handing_over', 'uncertain') AS unsettled,
                      $2 = ANY(taken_handovers) AS known
               FROM deliveries WHERE id = $1 FOR NO KEY UPDATE) was
         WHERE d.id = was.id AND (was.unsettled OR NOT was.known)
         RETURNING was.state, was.handovers, was.taken_handovers, was.known AS "known!""#,
        delivery_id,
        handover
    )
    .fetch_optional(&mut *conn)
    .await?;
    // Settled and known already, or the Delivery is gone.
    let Some(was) = news.filter(|was| !was.known) else {
        return Ok(());
    };
    if was.state == "failed" {
        tracing::error!(
            %delivery_id, handover,
            "Postfix took a Delivery that is on record as failed"
        );
        return Ok(());
    }
    // Whether Postfix took another, or may have. An earlier one that isn't known
    // to be taken was refused, or Joel resent it as one that never went.
    let another = !was.taken_handovers.is_empty()
        || match was.state.as_str() {
            // The latest was refused, or Joel put it back.
            "waiting" => false,
            "handing_over" => was.handovers != handover,
            // Joel closed the latest as sent, or nobody knows. After a restore it
            // can be lower than this one, and is then only a guess (`doubt_all`).
            _ => was.handovers > handover,
        };
    if another {
        tracing::error!(
            %delivery_id, handover,
            "Postfix took this handover of a Delivery, and took another or may have, so it may have gone twice"
        );
    }
    Ok(())
}

/// Makes a Delivery uncertain, and tells Joel, unless another run just did, or
/// has its answer.
async fn uncertain(db: &PgPool, delivery_id: Uuid, handover: i32) -> Result<(), jobs::Error> {
    let changed = sqlx::query!(
        "UPDATE deliveries SET state = 'uncertain', state_changed_at = now()
         WHERE id = $1 AND state = 'handing_over' AND handovers = $2",
        delivery_id,
        handover
    )
    .execute(db)
    .await?;
    if changed.rows_affected() > 0 {
        tracing::error!(%delivery_id, handover, "{UNCERTAIN}");
    }
    Ok(())
}

/// Makes every Delivery that hasn't gone uncertain, as a new history begins:
/// each may have gone after the backup was made. Returns how many there were.
///
/// For one that was waiting, the handover in doubt is the one that would have
/// come next, so it has the name Postfix's log may know it by.
pub(crate) async fn doubt_all(conn: &mut PgConnection) -> sqlx::Result<u64> {
    let doubted = sqlx::query!(
        "UPDATE deliveries
         SET state = 'uncertain', state_changed_at = now(),
             handovers = CASE state WHEN 'waiting' THEN handovers + 1 ELSE handovers END
         WHERE state IN ('waiting', 'handing_over')"
    )
    .execute(conn)
    .await?;
    Ok(doubted.rows_affected())
}

/// Fails a Delivery that has been tried for as long as it may be, and tells
/// Joel, and its sender.
async fn give_up(db: &PgPool, delivery_id: Uuid) -> Result<(), jobs::Error> {
    if fail(db, delivery_id, delivery_report::job(delivery_id)).await? {
        tracing::error!(%delivery_id, "a Delivery failed: it couldn't go for 5 days");
    }
    Ok(())
}

/// Fails a Delivery whose Domain was decided against, and tells its sender. A
/// person decided it, so it is no error.
async fn refuse(db: &PgPool, delivery_id: Uuid) -> Result<(), jobs::Error> {
    if fail(
        db,
        delivery_id,
        delivery_report::job_for_refused(delivery_id),
    )
    .await?
    {
        tracing::info!(%delivery_id, "a Delivery failed: its Domain was decided against");
    }
    Ok(())
}

/// Fails a Delivery if it is waiting, and queues the job that tells its sender.
/// Returns whether it did.
async fn fail(db: &PgPool, delivery_id: Uuid, report: NewJob) -> sqlx::Result<bool> {
    let mut tx = db.begin().await?;
    let changed = sqlx::query!(
        "UPDATE deliveries SET state = 'failed', state_changed_at = now()
         WHERE id = $1 AND state = 'waiting'",
        delivery_id
    )
    .execute(&mut *tx)
    .await?;
    if changed.rows_affected() == 0 {
        return Ok(false);
    }
    jobs::queue(&mut tx, report).await?;
    tx.commit().await?;
    Ok(true)
}

/// Tells Joel, once, that a Delivery still hasn't gone.
async fn late(db: &PgPool, delivery_id: Uuid, error: &jobs::Error) -> sqlx::Result<()> {
    let first = sqlx::query!(
        "UPDATE deliveries SET late_alerted_at = now()
         WHERE id = $1 AND late_alerted_at IS NULL",
        delivery_id
    )
    .execute(db)
    .await?;
    if first.rows_affected() > 0 {
        // An error, since Sentry emails Joel about nothing less.
        tracing::error!(%delivery_id, %error, "a Delivery hasn't gone after an hour");
    }
    Ok(())
}

/// What a dead `deliver` job leaves. A job can die because only its own last
/// commit failed, so what happens depends on the Delivery's state: one still
/// waiting fails, and its sender is told, and one being handed over is
/// uncertain. Any other stays.
async fn died(conn: &mut PgConnection, job: &Job) -> Result<(), jobs::Error> {
    let delivery_id = delivery_of(job)?;
    let settled = sqlx::query!(
        "UPDATE deliveries
         SET state = CASE state WHEN 'waiting' THEN 'failed' ELSE 'uncertain' END,
             state_changed_at = now()
         WHERE id = $1 AND state IN ('waiting', 'handing_over')
         RETURNING state, handovers",
        delivery_id
    )
    .fetch_optional(&mut *conn)
    .await?;
    match settled {
        Some(now) if now.state == "failed" => {
            jobs::queue(conn, delivery_report::job(delivery_id)).await?;
            tracing::error!(%delivery_id, "a Delivery failed: its job is dead");
        }
        Some(now) => {
            tracing::error!(%delivery_id, handover = now.handovers, "{UNCERTAIN}");
        }
        None => {}
    }
    Ok(())
}

/// Queues a job for every Delivery that needs one and has none, and tells
/// Joel. A job that dies lets go of its Delivery first, but if even that
/// fails, the job dies all the same (`jobs`). Run by the hourly clean-up.
pub async fn queue_missing(db: &PgPool) -> sqlx::Result<()> {
    let queued = sqlx::query!(
        "INSERT INTO jobs (kind, payload, key)
         SELECT $1, jsonb_build_object('delivery_id', d.id), $1 || ':' || d.id
         FROM deliveries d
         WHERE d.state IN ('waiting', 'handing_over')
           AND NOT EXISTS (
               SELECT 1 FROM jobs j WHERE j.key = $1 || ':' || d.id AND j.dead_at IS NULL)
         ON CONFLICT (key) WHERE dead_at IS NULL DO NOTHING",
        DELIVER_JOB
    )
    .execute(db)
    .await?;
    if queued.rows_affected() > 0 {
        tracing::error!(
            count = queued.rows_affected(),
            "Deliveries had lost their jobs, and have new ones"
        );
    }
    Ok(())
}

/// A Delivery Joel must settle.
#[derive(Clone, Debug)]
pub struct Uncertain {
    pub id: Uuid,
    /// Which handover is uncertain, counted from 1.
    pub handover: i32,
    pub workspace_id: Uuid,
    /// The Workspace's name.
    pub workspace: String,
    pub recipients: i32,
    /// When it was made, in UTC.
    pub made_at: String,
    /// When it was made uncertain, in UTC.
    pub since: String,
    /// The history a Device first tried it in, if a restore came after that and nobody has settled
    /// it since. It may have gone under another ID, so a log without this one proves nothing.
    pub first_tried_in: Option<Uuid>,
    /// When each history since that one began, in UTC, for one with `first_tried_in`: the restores
    /// that may each have lost the record of it.
    pub restored_at: Vec<String>,
}

/// As `list-uncertain` lists it.
impl fmt::Display for Uncertain {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}:{}  since {} UTC, Workspace {}, recipients: {}",
            self.id, self.handover, self.since, self.workspace_id, self.recipients
        )?;
        if self.first_tried_in.is_none() {
            return Ok(());
        }
        let restores = match &self.restored_at[..] {
            [] => "none on record".to_owned(),
            restores => restores.join(", "),
        };
        write!(
            f,
            "\n  FIRST TRIED BEFORE A RESTORE, so it may have gone under another ID. Not finding \
             this one in Postfix's log proves nothing. Restores since, in UTC: {restores}"
        )
    }
}

/// Every uncertain Delivery, oldest first.
pub async fn list_uncertain(db: &PgPool) -> sqlx::Result<Vec<Uncertain>> {
    let mut conn = db.acquire().await?;
    find_uncertain(&mut conn, None, None, 0, "YYYY-MM-DD HH24:MI:SS").await
}

/// The uncertain Deliveries, oldest first, up to `limit` of them, or the one with this ID if it is
/// uncertain. `times` is how to write a time, as Postgres's `to_char` takes it.
pub(crate) async fn find_uncertain(
    conn: &mut PgConnection,
    id: Option<Uuid>,
    limit: Option<i64>,
    offset: i64,
    times: &str,
) -> sqlx::Result<Vec<Uncertain>> {
    sqlx::query_as!(
        Uncertain,
        r#"SELECT d.id, d.handovers AS handover, d.workspace_id, w.name AS workspace,
                  cardinality(d.recipients) AS "recipients!",
                  to_char(d.created_at AT TIME ZONE 'UTC', $5) AS "made_at!",
                  to_char(d.state_changed_at AT TIME ZONE 'UTC', $5) AS "since!",
                  tried.first_tried_in AS "first_tried_in?",
                  -- A restore can lose the row of the history it was tried in. Then every restore
                  -- on record may matter. The oldest history began with the server.
                  ARRAY(SELECT to_char(h.began_at AT TIME ZONE 'UTC', $5)
                        FROM histories h
                        WHERE tried.first_tried_in IS NOT NULL
                          AND h.began_at > coalesce(
                              (SELECT began_at FROM histories WHERE id = tried.first_tried_in),
                              (SELECT min(began_at) FROM histories))
                        ORDER BY h.began_at) AS "restored_at!"
           FROM deliveries d
                JOIN workspaces w ON w.id = d.workspace_id,
                LATERAL (SELECT CASE WHEN d.handovers = $1 THEN d.first_tried_in END
                             AS first_tried_in) tried
           WHERE d.state = 'uncertain' AND ($2::uuid IS NULL OR d.id = $2)
           ORDER BY d.state_changed_at, d.id
           LIMIT $3 OFFSET $4"#,
        FIRST_HANDOVER,
        id,
        limit,
        offset,
        times
    )
    .fetch_all(conn)
    .await
}

/// How Joel settles an uncertain Delivery.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Settle {
    /// It never went: send it again.
    Resend,
    /// It went.
    Sent,
    /// It never went, and won't: its sender is told.
    NotSent,
}

/// What [`settle`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Settling {
    Done,
    /// It isn't uncertain as of that handover, or isn't any more, and nothing was changed.
    NotUncertain,
    /// The database was restored since it was looked at, and nothing was changed.
    Restored,
}

/// Settles an uncertain Delivery, as `acting` says, which gives the reason, and
/// which the audit trail keeps. Returns whether it did: nothing changes if the
/// Delivery isn't uncertain, or is uncertain about a later handover than this
/// one, so two people who settle one can't send it twice.
///
/// `seen_in` is the history the database was in when `acting` looked at it, if
/// that is known. In any other, nothing changes. What they found out may no
/// longer be so: a restore can bring back as uncertain a Delivery that has been
/// looked up and sent again since the backup.
pub async fn settle(
    db: &PgPool,
    delivery_id: Uuid,
    handover: i32,
    how: Settle,
    seen_in: Option<Uuid>,
    acting: &Acting<'_>,
) -> sqlx::Result<Settling> {
    let mut tx = audit::begin(db, acting).await?;
    if seen_in.is_some() && history::find(&mut tx).await? != seen_in {
        return Ok(Settling::Restored);
    }
    let state = match how {
        Settle::Resend => {
            // Before the Delivery is locked: this waits for a run of its job,
            // which may be waiting to write to the Delivery.
            jobs::queue_or_bring_forward(&mut tx, job(delivery_id, Duration::ZERO)).await?;
            "waiting"
        }
        Settle::Sent => "handed_over",
        Settle::NotSent => "failed",
    };
    let settled = sqlx::query_scalar!(
        "UPDATE deliveries
         SET state = $3, state_changed_at = now(), trying_since = now(), late_alerted_at = NULL
         WHERE id = $1 AND handovers = $2 AND state = 'uncertain'
         RETURNING workspace_id",
        delivery_id,
        handover,
        state
    )
    .fetch_optional(&mut *tx)
    .await?;
    let Some(workspace_id) = settled else {
        return Ok(Settling::NotUncertain);
    };
    if how == Settle::NotSent {
        jobs::queue(&mut tx, delivery_report::job(delivery_id)).await?;
    }
    // Deliveries have no audit trigger, since routine work changes them
    // constantly (docs/adr/0028). This names only the states, and the handover
    // that was in doubt, since a Delivery can be settled at several.
    audit::record_change(
        &mut tx,
        acting,
        Some(workspace_id),
        "deliveries",
        &delivery_id.to_string(),
        json!({ "state": "uncertain", "handovers": handover }),
        json!({ "state": state, "handovers": handover }),
    )
    .await?;
    tx.commit().await?;
    Ok(Settling::Done)
}
