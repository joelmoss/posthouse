//! Saving drafts (docs/specs/sync-protocol.md, "Drafts").
//!
//! A draft is a Message carrying the Drafts label. A save goes in the draft it names only if that
//! is still what the save was written from. Otherwise both are kept, so no text is ever lost.

use posthouse_protocol::{SavedAs, SavedBecause};
use uuid::Uuid;

use crate::ingest::{self, NewMessage};
use crate::mailbox::HeldMailbox;
use crate::problem::Problem;
use crate::storage;
use crate::uploads::{self, Upload};

/// Saves `upload` as the draft `message_id`, written from the raw message `base_raw`, or from
/// nothing. Returns where else it was kept, if it couldn't go there.
pub(crate) async fn save(
    held: &mut HeldMailbox,
    message_id: Uuid,
    base_raw: Option<&str>,
    upload: &Upload,
) -> sqlx::Result<Result<Option<SavedAs>, Problem>> {
    let mailbox_id = held.mailbox_id();
    let there = sqlx::query!(
        r#"SELECT m.raw_hash, m.thread_id,
                  EXISTS (SELECT 1 FROM message_labels c
                          JOIN labels l ON l.mailbox_id = c.mailbox_id AND l.id = c.label_id
                          WHERE c.mailbox_id = m.mailbox_id AND c.message_id = m.id
                            AND l.role = 'drafts') AS "is_draft!"
           FROM messages m WHERE m.mailbox_id = $1 AND m.id = $2"#,
        mailbox_id,
        message_id
    )
    .fetch_optional(&mut **held)
    .await?;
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
    let holder = sqlx::query_scalar!(
        "SELECT id FROM messages WHERE mailbox_id = $1 AND raw_hash = $2",
        mailbox_id,
        &upload.hash[..]
    )
    .fetch_optional(&mut **held)
    .await?;
    if let Some(saved_as) = holder {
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
            create(held, version, message_id, upload).await?;
            Ok(Ok(None))
        }
        (_, Some(saved_because)) => {
            let saved_as = Uuid::now_v7();
            create(held, version, saved_as, upload).await?;
            Ok(Ok(Some(SavedAs {
                saved_as,
                saved_because,
            })))
        }
    }
}

/// Adds a draft. It is Read from the start, as mail its writer sends is.
async fn create(
    held: &mut HeldMailbox,
    version: i64,
    id: Uuid,
    upload: &Upload,
) -> sqlx::Result<()> {
    let mailbox_id = held.mailbox_id();
    let thread_id = ingest::thread_draft(held, mailbox_id, version, &upload.parsed, id).await?;
    let new = NewMessage {
        id: Some(id),
        thread_id,
        delivered_to: &[],
        read: true,
    };
    let (hash, size) = (&upload.hash, upload.size);
    ingest::insert(held, mailbox_id, version, &upload.parsed, hash, size, new).await?;
    // With no Drafts label in the Mailbox this adds nothing, which would leave the draft in no
    // View.
    let labelled = sqlx::query!(
        "INSERT INTO message_labels (mailbox_id, message_id, label_id)
         SELECT $1, $2, id FROM labels WHERE mailbox_id = $1 AND role = 'drafts'",
        mailbox_id,
        id
    )
    .execute(&mut **held)
    .await?
    .rows_affected();
    if labelled == 0 {
        return Err(sqlx::Error::Decode(
            "the Mailbox has no Drafts label".into(),
        ));
    }
    Ok(())
}
