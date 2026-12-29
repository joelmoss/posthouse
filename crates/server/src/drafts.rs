//! Saving drafts and sending them (docs/specs/sync-protocol.md, "Drafts" and "Sending").
//!
//! A draft is a Message carrying the Drafts label. A save goes in the draft it names only if that
//! is still what the save was written from. Otherwise both are kept, so no text is ever lost.
//!
//! A send makes the draft the sent Message, with a Delivery that keeps the draft's ID for good.
//! That is what stops a second one, so everything is decided and written with the Mailbox held.

use posthouse_protocol::{SavedAs, SavedBecause};
use uuid::Uuid;

use crate::daily_limit::{self, DailyLimits};
use crate::deliver::{self, Envelope, Refused};
use crate::ingest::{self, Filed, NewMessage};
use crate::mailbox::HeldMailbox;
use crate::problem::Problem;
use crate::storage::{self, Hash};
use crate::uploads::{self, Upload};

/// The Message with a draft's ID, as it is now.
struct There {
    raw_hash: Vec<u8>,
    thread_id: Uuid,
    is_draft: bool,
    in_trash: bool,
}

async fn find(held: &mut HeldMailbox, message_id: Uuid) -> sqlx::Result<Option<There>> {
    let mailbox_id = held.mailbox_id();
    sqlx::query_as!(
        There,
        r#"SELECT m.raw_hash, m.thread_id,
                  coalesce(bool_or(l.role = 'drafts'), false) AS "is_draft!",
                  coalesce(bool_or(l.role = 'trash'), false) AS "in_trash!"
           FROM messages m
           LEFT JOIN message_labels c ON c.mailbox_id = m.mailbox_id AND c.message_id = m.id
           LEFT JOIN labels l ON l.mailbox_id = c.mailbox_id AND l.id = c.label_id
           WHERE m.mailbox_id = $1 AND m.id = $2
           GROUP BY m.mailbox_id, m.id"#,
        mailbox_id,
        message_id
    )
    .fetch_optional(&mut **held)
    .await
}

/// The Message that has this raw message. A Mailbox has at most one.
async fn holder(held: &mut HeldMailbox, hash: &Hash) -> sqlx::Result<Option<Uuid>> {
    let mailbox_id = held.mailbox_id();
    sqlx::query_scalar!(
        "SELECT id FROM messages WHERE mailbox_id = $1 AND raw_hash = $2",
        mailbox_id,
        &hash[..]
    )
    .fetch_optional(&mut **held)
    .await
}

/// Saves `upload` as the draft `message_id`, written from the raw message `base_raw`, or from
/// nothing. Returns where else it was kept, if it couldn't go there.
pub(crate) async fn save(
    held: &mut HeldMailbox,
    message_id: Uuid,
    base_raw: Option<&str>,
    upload: &Upload,
) -> sqlx::Result<Result<Option<SavedAs>, Problem>> {
    let mailbox_id = held.mailbox_id();
    let there = find(held, message_id).await?;
    if there
        .as_ref()
        .is_some_and(|there| there.raw_hash == upload.hash)
    {
        return Ok(Ok(None));
    }
    let gone = sqlx::query!(
        r#"SELECT EXISTS (SELECT 1 FROM deliveries
                          WHERE mailbox_id = $1 AND message_id = $2) AS "sent!",
                  EXISTS (SELECT 1 FROM deletion_markers
                          WHERE mailbox_id = $1 AND kind = 'message' AND id = $2) AS "deleted!""#,
        mailbox_id,
        message_id
    )
    .fetch_one(&mut **held)
    .await?;
    // Why it can't go where it was meant to, if it can't.
    let because = match &there {
        _ if gone.sent => Some(SavedBecause::Sent),
        // It is mail that isn't a draft, so the draft is gone.
        Some(there) if !there.is_draft => Some(SavedBecause::Deleted),
        Some(there) => {
            let is_base = base_raw == Some(&storage::hex(&there.raw_hash));
            (!is_base).then_some(SavedBecause::Changed)
        }
        None => (gone.deleted || base_raw.is_some()).then_some(SavedBecause::Deleted),
    };
    // A raw message is in one Message of a Mailbox, so if another has it, the text is kept already.
    if let Some(saved_as) = holder(held, &upload.hash).await? {
        return Ok(Ok(Some(SavedAs {
            saved_as,
            saved_because: because.unwrap_or(SavedBecause::Changed),
        })));
    }
    let version = held.take_version().await?;
    match (there, because) {
        (Some(there), None) => {
            ingest::replace_raw(held, mailbox_id, message_id, version, upload).await?;
            // Its row may have gone long ago, and no Message names it now.
            if let Ok(replaced) = there.raw_hash.as_slice().try_into() {
                uploads::note(&mut **held, mailbox_id, replaced).await?;
            }
            // What replies to it are threaded by, unless it is in a Thread with other mail.
            sqlx::query!(
                "UPDATE threads t SET subject_key = $3
                 WHERE t.mailbox_id = $1 AND t.id = $2
                   AND NOT EXISTS (SELECT 1 FROM messages m
                                   WHERE m.mailbox_id = $1 AND m.thread_id = $2 AND m.id <> $4)",
                mailbox_id,
                there.thread_id,
                upload.parsed.subject_key,
                message_id
            )
            .execute(&mut **held)
            .await?;
            Ok(Ok(None))
        }
        (_, None) => {
            create(held, version, message_id, upload, Filed::Drafts).await?;
            Ok(Ok(None))
        }
        (_, Some(saved_because)) => {
            let saved_as = Uuid::now_v7();
            create(held, version, saved_as, upload, Filed::Drafts).await?;
            Ok(Ok(Some(SavedAs {
                saved_as,
                saved_because,
            })))
        }
    }
}

/// A send, as a Device asks for it.
pub(crate) struct Send<'a> {
    pub(crate) message_id: Uuid,
    pub(crate) raw: &'a str,
    pub(crate) answers: Option<Uuid>,
    /// The history the Device first tried it in, if that isn't the server's. It may have been
    /// accepted there, and a restore lost the record.
    pub(crate) lost_history: Option<Uuid>,
}

pub(crate) struct Sent {
    pub(crate) delivery: deliver::Made,
    /// Which Message was sent, if it isn't the one named.
    pub(crate) sent_as: Option<SavedAs>,
}

/// Sends the draft whose raw message `upload` is, if the Mailbox has that. Nothing is written when
/// this fails, whether the send is refused or something broke ([`Problem::is_ours`]).
///
/// One that may have gone already is never refused for what a restore can have changed, since the
/// person would then send it again. It makes the Message if that was lost, and a Delivery that
/// waits for Joel.
pub(crate) async fn send(
    held: &mut HeldMailbox,
    send: &Send<'_>,
    upload: Option<&Upload>,
    limits: DailyLimits,
) -> Result<Sent, Problem> {
    let mailbox_id = held.mailbox_id();
    let &Send {
        message_id,
        raw,
        answers,
        lost_history,
    } = send;
    let may_have_gone = lost_history.is_some();
    // One that a restore gave another ID is known by its raw message, whatever became of it since.
    let known = sqlx::query!(
        r#"SELECT EXISTS (SELECT 1 FROM deliveries
                          WHERE mailbox_id = $1
                            AND (message_id = $2 OR ($3 AND raw_hash = $4))) AS "sent!",
                  EXISTS (SELECT 1 FROM deletion_markers
                          WHERE mailbox_id = $1 AND kind = 'message' AND id = $2) AS "deleted!""#,
        mailbox_id,
        message_id,
        may_have_gone,
        storage::parse_hash(raw).map(Vec::from)
    )
    .fetch_one(&mut **held)
    .await?;
    if known.sent {
        return Err(Problem::already_sent());
    }
    let there = find(held, message_id).await?;
    let has_it = there
        .as_ref()
        .is_some_and(|there| storage::hex(&there.raw_hash) == raw);
    if !may_have_gone {
        match &there {
            Some(there) if has_it && there.is_draft => {
                // Whoever deleted it may not want it sent, and only the deletion can be undone.
                if there.in_trash {
                    return Err(Problem::draft_in_trash());
                }
            }
            _ => return Err(Problem::draft_changed()),
        }
    }
    let upload = upload.ok_or_else(Problem::raw_not_uploaded)?;
    let envelope = Envelope::of(&upload.parsed, &upload.headers)?;
    // It isn't only left out, as from a file: nobody typed it, since no app of ours writes one.
    if upload.headers.name_another_sender {
        return Err(Refused::AnotherSender.into());
    }
    match deliver::may_send(held, &envelope, Some(mailbox_id)).await {
        // The job asks all but the last again, should Joel have it sent.
        Err(
            Refused::NotAllowed
            | Refused::InReview
            | Refused::DomainRefused
            | Refused::NotSendingReady
            | Refused::Suppressed(_),
        ) if may_have_gone => {}
        other => {
            other?;
        }
    }
    let recipients = envelope.recipients.len();
    daily_limit::count(held, mailbox_id, recipients, limits, may_have_gone).await?;

    let holder = match has_it {
        true => Some(message_id),
        false => holder(held, &upload.hash).await?,
    };
    let version = held.take_version().await?;
    let sent_id = match holder {
        Some(id) => {
            ingest::file_under_sent(held, mailbox_id, version, id).await?;
            id
        }
        None => {
            let is_free = there.is_none() && !known.deleted;
            let id = if is_free { message_id } else { Uuid::now_v7() };
            create(held, version, id, upload, Filed::Sent).await?;
            id
        }
    };
    if let Some(answers) = answers {
        sqlx::query!(
            "UPDATE messages SET answered = true, version = $3
             WHERE mailbox_id = $1 AND id = $2 AND NOT answered",
            mailbox_id,
            answers,
            version
        )
        .execute(&mut **held)
        .await?;
    }
    let hash = &upload.hash;
    let delivery = deliver::make(held, mailbox_id, sent_id, hash, &envelope, lost_history).await?;
    let saved_because = match there {
        Some(there) if there.is_draft => SavedBecause::Changed,
        _ => SavedBecause::Deleted,
    };
    let sent_as = (sent_id != message_id).then_some(SavedAs {
        saved_as: sent_id,
        saved_because,
    });
    Ok(Sent { delivery, sent_as })
}

/// Adds a draft, or a Message sent that was lost as one. It is Read from the start.
async fn create(
    held: &mut HeldMailbox,
    version: i64,
    id: Uuid,
    upload: &Upload,
    filed: Filed,
) -> sqlx::Result<()> {
    let mailbox_id = held.mailbox_id();
    let label_id = ingest::label(held, mailbox_id, filed).await?;
    let thread_id = ingest::thread_draft(held, mailbox_id, version, &upload.parsed, id).await?;
    let new = NewMessage {
        id: Some(id),
        thread_id,
        delivered_to: &[],
        read: true,
    };
    let (hash, size) = (&upload.hash, upload.size);
    ingest::insert(held, mailbox_id, version, &upload.parsed, hash, size, new).await?;
    sqlx::query!(
        "INSERT INTO message_labels (mailbox_id, message_id, label_id) VALUES ($1, $2, $3)",
        mailbox_id,
        id,
        label_id
    )
    .execute(&mut **held)
    .await?;
    Ok(())
}
