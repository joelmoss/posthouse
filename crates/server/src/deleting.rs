//! Deleting Messages for good (docs/specs/sync-protocol.md, "Deleting for good").
//!
//! It removes their rows and leaves deletion markers. It never touches the object storage: the
//! clean-up job alone removes a raw message, once nothing needs it, and hears of it from `uploads`
//! (docs/deleted-mail.md).

use std::collections::BTreeMap;

use posthouse_protocol::{MailboxRoles, is_to_be_deleted};
use uuid::Uuid;

use crate::ingest;
use crate::mailbox::HeldMailbox;
use crate::storage;

/// Deletes those of the Messages that are still what the person saw in Trash. The rest are passed
/// over, and so is a draft with a Delivery: that says it was sent, as it does to a save. If that is
/// all of them, the Mailbox keeps its version.
pub(crate) async fn delete_forever(
    held: &mut HeldMailbox,
    message_ids: &[Uuid],
    drafts: &BTreeMap<Uuid, String>,
) -> sqlx::Result<()> {
    let mailbox_id = held.mailbox_id();
    let roles = sqlx::query_as!(
        MailboxRoles,
        r#"SELECT (SELECT id FROM labels WHERE mailbox_id = $1 AND role = 'drafts') AS drafts,
                  (SELECT id FROM labels WHERE mailbox_id = $1 AND role = 'sent') AS sent,
                  (SELECT id FROM labels WHERE mailbox_id = $1 AND role = 'trash') AS trash"#,
        mailbox_id
    )
    .fetch_one(&mut **held)
    .await?;
    let named: Vec<Uuid> = drafts.keys().copied().collect();
    let messages = sqlx::query!(
        r#"SELECT m.id, m.thread_id, m.raw_hash, m.was_sent,
                  m.id = ANY($3) AND EXISTS (
                      SELECT 1 FROM deliveries d
                      WHERE d.mailbox_id = m.mailbox_id AND d.message_id = m.id) AS "is_sent!",
                  ARRAY(SELECT c.label_id FROM message_labels c
                        WHERE c.mailbox_id = m.mailbox_id AND c.message_id = m.id
                       ) AS "labels!"
           FROM messages m WHERE m.mailbox_id = $1 AND m.id = ANY($2)"#,
        mailbox_id,
        message_ids,
        &named
    )
    .fetch_all(&mut **held)
    .await?;
    let (mut deleting, mut threads) = (Vec::new(), Vec::new());
    // The drafts among them whose message went already, which a later save may make another of.
    let mut marked = Vec::new();
    for message in messages {
        let meant = drafts.get(&message.id).map(String::as_str);
        let raw = storage::hex(&message.raw_hash);
        if !message.is_sent && is_to_be_deleted(meant, &raw, &message.labels, roles) {
            deleting.push(message.id);
            threads.push(message.thread_id);
            if message.was_sent {
                marked.push(message.id);
            }
        }
    }
    if deleting.is_empty() {
        return Ok(());
    }
    let version = held.take_version().await?;
    // While their Messages say which they are. Each is needed for a day more, as one that a save
    // replaced is. In one order, so that no two that note several wait for each other.
    sqlx::query!(
        "INSERT INTO uploads (mailbox_id, raw_hash)
         SELECT mailbox_id, raw_hash FROM messages
         WHERE mailbox_id = $1 AND id = ANY($2) ORDER BY raw_hash
         ON CONFLICT (mailbox_id, raw_hash) DO UPDATE SET held_at = now()",
        mailbox_id,
        &deleting
    )
    .execute(&mut **held)
    .await?;
    sqlx::query!(
        "DELETE FROM messages WHERE mailbox_id = $1 AND id = ANY($2)",
        mailbox_id,
        &deleting
    )
    .execute(&mut **held)
    .await?;
    sqlx::query!(
        "INSERT INTO deletion_markers (mailbox_id, kind, id, version, was_sent)
         SELECT $1, 'message', id, $3, id = ANY($4) FROM unnest($2::uuid[]) AS deleted (id)",
        mailbox_id,
        &deleting,
        version,
        &marked
    )
    .execute(&mut **held)
    .await?;
    ingest::remove_empty_threads(held, &threads).await
}
