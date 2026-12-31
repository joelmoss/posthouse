//! Deleting Messages for good (docs/engine.md, "Deleting for good").
//!
//! An Action names what the person saw: each Message, and for a draft its raw message. It shows as
//! done at once, by [`is_to_be_deleted`], which is the server's rule too. The server's copy stays
//! here until a sync brings the deletion marker, so that what the server passes over shows again.

use posthouse_protocol::{Change, LabelRole, is_to_be_deleted};
use rusqlite::params;
use uuid::Uuid;

use super::drafts::Written;
use super::files::{Kept, begun_files_of};
use super::meant::Meant;
use super::outbox::{Position, batches};
use super::reads::{mailbox_roles, system_label};
use super::sending::Sending;
use super::{Result, Writes};

/// A Message to delete for good, as the person saw it when they were asked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unwanted {
    pub message_id: Uuid,
    /// The `raw` it had, if it was a draft.
    pub draft: Option<String>,
}

impl Writes<'_> {
    /// Deletes for good, by queueing Actions, those of the Messages that are still in Trash and
    /// still what the person saw, and returns them. What was typed into a draft among them goes
    /// too, unless it is one of `writing`, which a window is open on, or it has changed since it
    /// was last saved. `now` is in seconds since 1970.
    pub fn delete_forever(
        &self,
        mailbox_id: Uuid,
        unwanted: &[Unwanted],
        writing: &[Uuid],
        now: i64,
    ) -> Result<Vec<Uuid>> {
        self.require_mailbox(mailbox_id)?;
        let meant = unwanted.iter().map(|one| Meant {
            message_id: one.message_id,
            raw: one.draft.clone(),
        });
        let deleting = self.delete_meant(mailbox_id, meant.collect(), now)?;
        for (message_id, raw) in &deleting {
            let Some(raw) = raw else { continue };
            for written in Written::all_of_message(self.tx, mailbox_id, *message_id)? {
                if written.raw.as_ref() == Some(raw) && !writing.contains(&written.id) {
                    self.discard_draft(mailbox_id, written.id)?;
                }
            }
        }
        Ok(deleting.into_iter().map(|(id, _)| id).collect())
    }

    /// Queues what deletes these, but for any that isn't in Trash or has another text by now.
    /// Returns those it deletes, each with its raw message if it is a draft.
    fn delete_meant(
        &self,
        mailbox_id: Uuid,
        messages: Vec<Meant>,
        now: i64,
    ) -> Result<Vec<(Uuid, Option<String>)>> {
        let roles = mailbox_roles(self.tx, mailbox_id)?;
        let mut deleting = Vec::with_capacity(messages.len());
        for Meant { message_id, raw } in messages {
            // One that waits to be sent stays until that is known.
            if !Sending::waiting(self.tx, mailbox_id, message_id)?.is_empty() {
                continue;
            }
            let labels = match &raw {
                Some(_) => {
                    let raw = raw.clone();
                    let meant = Meant { message_id, raw };
                    let shown = self.labels_meant(mailbox_id, meant, None, roles)?;
                    shown.map(|(labels, _)| labels)
                }
                None => self.shown(mailbox_id, message_id)?.map(|s| s.labels),
            };
            // The text is still that, or there would be no Labels.
            let said = raw.as_deref();
            if let Some(labels) = labels
                && is_to_be_deleted(said, said.unwrap_or_default(), &labels, roles)
            {
                deleting.push((message_id, raw));
            }
        }
        for (message_ids, drafts) in batches(deleting.iter().cloned()) {
            // The server may keep each of these as another draft, which isn't in Trash. This leaves
            // a place for the move there (`draft_saved_as`), before the delete and what is saved
            // after it.
            for _ in &drafts {
                self.take_position()?;
            }
            let change = Change::DeleteForever {
                message_ids,
                drafts,
            };
            self.queue(mailbox_id, change, now)?;
        }
        Ok(deleting)
    }

    /// Deletes the draft for good, which was begun here and has nothing in it now but what it began
    /// with, and forgets what was typed. Returns whether that changed the outbox.
    ///
    /// Saves that haven't been tried are withdrawn, so the server may never hear of it. One that a
    /// delete for good waits behind stays: that delete names its text, and without the save would
    /// leave the server's older one. If the server has a save or may have, that goes to Trash and
    /// is deleted from there, as only what is in Trash can be. Both are for the text last saved
    /// here, so another Device's stays.
    pub fn delete_emptied_draft(&self, mailbox_id: Uuid, id: Uuid, now: i64) -> Result<bool> {
        let written = Written::by_id(self.tx, mailbox_id, id)?;
        let own = |files: &[Kept]| -> Vec<Uuid> { files.iter().map(|kept| kept.id).collect() };
        let begun = own(&begun_files_of(self.tx, id)?);
        if written.is_some_and(|written| own(&written.files) != begun) {
            // With a file it isn't empty, but for those that a forward began with.
            return Ok(false);
        }
        let mut is_changed = false;
        while let Some(written) = Written::by_id(self.tx, mailbox_id, id)?
            && self.withdraw_save(&written)?
        {
            is_changed = true;
        }
        let Some(written) = Written::by_id(self.tx, mailbox_id, id)? else {
            return Ok(is_changed);
        };
        if let Some(saved) = written.base_raw
            && let Some(trash) = system_label(self.tx, mailbox_id, LabelRole::Trash)?
        {
            let message_id = written.message_id;
            let meant = || {
                let raw = Some(saved.clone());
                vec![Meant { message_id, raw }]
            };
            let change = (meant(), &[trash][..], &[][..]);
            let moved = self.change_meant(mailbox_id, vec![change], None, now)?;
            // One that was in Trash already was put there by someone, and stays.
            if moved.at.is_some() {
                self.delete_meant(mailbox_id, meant(), now)?;
                is_changed = true;
            }
        }
        self.discard_draft(mailbox_id, id)?;
        Ok(is_changed)
    }

    /// Takes the last save of what was written out of the outbox, unless the server may have it or
    /// it is to be deleted for good. Returns whether there was one.
    fn withdraw_save(&self, written: &Written) -> Result<bool> {
        let Some((position, save)) = self.untried_save(written)? else {
            return Ok(false);
        };
        let (mailbox_id, message_id) = (written.mailbox_id, written.message_id);
        if self.is_deleted_after(mailbox_id, message_id, position)? {
            return Ok(false);
        }
        let base: Option<String> = self
            .tx
            .prepare_cached("SELECT action ->> 'base_raw' FROM outbox WHERE position = ?1")?
            .query_row([position], |row| row.get(0))?;
        self.touch_draft(mailbox_id, message_id)?;
        self.unsave_draft(mailbox_id, message_id, position, base.as_deref(), &save.raw)?;
        self.tx
            .prepare_cached("DELETE FROM outbox WHERE position = ?1")?
            .execute([position])?;
        Ok(true)
    }

    /// Whether an Action after this position deletes the Message for good.
    pub(super) fn is_deleted_after(
        &self,
        mailbox_id: Uuid,
        message_id: Uuid,
        position: Position,
    ) -> Result<bool> {
        Ok(self
            .tx
            .prepare_cached(
                "SELECT 1 FROM outbox_messages n JOIN outbox o ON o.position = n.position
                 WHERE n.mailbox_id = ?1 AND n.message_id = ?2 AND n.position > ?3
                   AND o.action ->> 'type' = 'delete_forever'",
            )?
            .exists(params![mailbox_id, message_id, position])?)
    }
}
