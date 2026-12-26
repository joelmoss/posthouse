//! Syncing one Mailbox: its outbox, first sync, changes and Resync (sync
//! spec, sections 4, 5 and 9).

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use posthouse_protocol::{ACTION_DAYS, ActionOutcome, Change, Changes};
use tokio::sync::Notify;
use uuid::Uuid;

use super::client::{Failure, Session};
use crate::engine::{Clock, Observer, Stop, unix_seconds};
use crate::store::{self, Store, View, Writes};

/// What one Mailbox's sync needs.
pub(crate) struct Context {
    pub(crate) session: Arc<Session>,
    pub(crate) store: Arc<Store>,
    pub(crate) observer: Arc<dyn Observer>,
    /// Set by `stop()`, checked between pages, and what cuts an upload off.
    pub(crate) stop: Arc<Stop>,
    /// Told as the server's answers to Actions are kept.
    pub(crate) answered: Arc<Notify>,
    /// The wall clock, which the age of an outbox is read against.
    pub(crate) clock: Clock,
}

impl Context {
    fn check_stop(&self) -> Result<(), Failure> {
        if self.stop.is_set() {
            Err(Failure::Stopped)
        } else {
            Ok(())
        }
    }

    /// Runs a write on a blocking thread, and tells the observer which
    /// Views it changed.
    pub(crate) async fn write<R, F>(&self, f: F) -> Result<R, Failure>
    where
        F: FnOnce(&Writes<'_>) -> store::Result<R> + Send + 'static,
        R: Send + 'static,
    {
        let (value, views) = write(&self.store, f).await?;
        if !views.is_empty() {
            self.observer.views_changed(views);
        }
        Ok(value)
    }
}

/// Runs a write on a blocking thread, and also returns the Views it changed.
pub(crate) async fn write<R, F>(store: &Arc<Store>, f: F) -> Result<(R, Vec<View>), Failure>
where
    F: FnOnce(&Writes<'_>) -> store::Result<R> + Send + 'static,
    R: Send + 'static,
{
    let store = Arc::clone(store);
    tokio::task::spawn_blocking(move || store.write_views(f))
        .await
        .map_err(|_| Failure::Bug("the store's write panicked".into()))?
        .map_err(store_failure)
}

/// Runs a read on a blocking thread.
pub(crate) async fn read<R, F>(store: &Arc<Store>, f: F) -> Result<R, Failure>
where
    F: FnOnce(&Store) -> store::Result<R> + Send + 'static,
    R: Send + 'static,
{
    let store = Arc::clone(store);
    tokio::task::spawn_blocking(move || f(&store))
        .await
        .map_err(|_| Failure::Bug("the store's read panicked".into()))?
        .map_err(store_failure)
}

/// A store error, said without anything it read.
fn store_failure(error: store::Error) -> Failure {
    let reason = match error {
        store::Error::DraftGone => return Failure::NotFound,
        store::Error::Json(_) => "the store holds JSON it can't read".to_owned(),
        other => other.to_string(),
    };
    Failure::Bug(format!("store: {reason}"))
}

/// How many more times a first sync runs when the changes that end it have
/// expired already.
const MORE_FIRST_SYNCS: u32 = 1;

/// How long an Action may wait to be sent.
const LONGEST_WAIT: Duration = Duration::from_secs(ACTION_DAYS as u64 * 24 * 60 * 60);

/// Sends the Mailbox's outbox, then brings the store up to date, which is
/// when the Actions applied leave the outbox. A store whose copy isn't of the
/// server's history is brought up to date first.
pub(crate) async fn sync(cx: &Context, mailbox_id: Uuid) -> Result<(), Failure> {
    let mut pulled = false;
    // An upload may stall or be refused each time, though the rest works.
    let mut upload_failed = None;
    loop {
        // An older engine's store may not name one yet. Its Actions wait until `/v1/me` does.
        let history = last_history(cx).await?;
        let synced = read(&cx.store, move |s| s.synced_history(mailbox_id)).await?;
        let sent = match history {
            Some(history) if synced == Some(history) => {
                send(cx, mailbox_id, history, &mut upload_failed).await
            }
            // The store's copy isn't of this history yet, so an Action may name a System label by
            // an ID the server has replaced. The pull puts that right before any goes.
            Some(_) if !pulled => {
                pull(cx, mailbox_id).await?;
                pulled = true;
                continue;
            }
            _ => Ok(false),
        };
        let sent = match sent {
            // The server was restored, and took none of the batch. The Resync this brings forgets
            // the results from before, so those Actions go again too, in the order they were taken.
            Err(Failure::ChangesExpired) => {
                tracing::warn!(%mailbox_id, "the server was restored; Actions wait for a resync");
                pull(cx, mailbox_id).await?;
                pulled = true;
                if last_history(cx).await? == history {
                    // It was no news after all, and the batch would only be refused again.
                    return Err(Failure::ChangesExpired);
                }
                continue;
            }
            // The server can't take this batch. That mustn't stop mail arriving.
            Err(failure @ (Failure::Bug(_) | Failure::Busy { status: 500, .. })) => {
                pull(cx, mailbox_id).await?;
                return Err(failure);
            }
            sent => sent?,
        };
        if sent || !pulled {
            pull(cx, mailbox_id).await?;
            pulled = true;
        }
        if let Some(failure) = upload_failed {
            return Err(failure);
        }
        // Again, since a Resync into another history forgot the results from before it, and those
        // Actions wait to be sent.
        if !sent && last_history(cx).await? == history {
            return Ok(());
        }
    }
}

/// The history the server was in when the store last heard.
async fn last_history(cx: &Context) -> Result<Option<Uuid>, Failure> {
    let last_me = read(&cx.store, |s| s.last_me()).await?;
    Ok(last_me.map(|last| last.history))
}

/// Sends what the Mailbox's outbox holds, a batch at a time, each once the
/// one before has its results. The server takes them only while it is in
/// `history`. Returns whether anything was sent.
///
/// If an upload fails for a reason of its own, that is `upload_failed`, and what was queued before it
/// has gone.
async fn send(
    cx: &Context,
    mailbox_id: Uuid,
    history: Uuid,
    upload_failed: &mut Option<Failure>,
) -> Result<bool, Failure> {
    let too_old = unix_seconds((cx.clock)() - LONGEST_WAIT);
    let oldest = read(&cx.store, move |s| s.oldest_unsent(mailbox_id)).await?;
    if oldest.is_some_and(|queued| queued < too_old) {
        let now = unix_seconds((cx.clock)());
        let dropped = cx
            .write(move |w| w.drop_old_actions(mailbox_id, too_old, now))
            .await?;
        if dropped {
            tracing::warn!(%mailbox_id, "Actions waited too long; dropped");
            cx.observer.actions_dropped();
        }
    }
    let mut sent = false;
    // The raw messages the server has said it has, and those it then said it hadn't.
    let (mut uploaded, mut refused) = (HashSet::new(), HashSet::new());
    loop {
        cx.check_stop()?;
        let batch = read(&cx.store, move |s| s.next_batch(mailbox_id)).await?;
        if batch.is_empty() {
            return Ok(sent);
        }
        // Only once what was queued before it has gone, which a failed upload would hold back.
        if let Change::SaveDraft { raw, .. } = &batch[0].change
            && !uploaded.contains(raw)
        {
            match upload(cx, mailbox_id, raw.clone()).await {
                Ok(()) => uploaded.insert(raw.clone()),
                Err(
                    failure @ (Failure::Offline(_)
                    | Failure::Busy { .. }
                    | Failure::HashMismatch
                    | Failure::Bug(_)),
                ) => {
                    *upload_failed = Some(failure);
                    return Ok(sent);
                }
                Err(failure) => return Err(failure),
            };
        }
        // Read again as it is marked, since a later save may have taken the place of one while that
        // was uploaded.
        let ready = uploaded.clone();
        let batch = cx.write(move |w| w.take_batch(mailbox_id, &ready)).await?;
        if batch.is_empty() {
            continue;
        }
        let raws: Vec<Option<String>> = batch
            .iter()
            .map(|action| match &action.change {
                Change::SaveDraft { raw, .. } => Some(raw.clone()),
                _ => None,
            })
            .collect();
        let ids: Vec<Uuid> = batch.iter().map(|action| action.id).collect();
        let results = cx.session.act(mailbox_id, history, batch).await?.results;
        // There are fewer when the server failed part way. The rest are the next batch.
        let answered = results.iter().map(|result| result.id);
        if results.is_empty() || !answered.eq(ids.into_iter().take(results.len())) {
            return Err(Failure::Bug("results for other Actions than sent".into()));
        }
        sent = true;
        let mut again = false;
        for (result, raw) in results.iter().zip(raws) {
            if let ActionOutcome::Rejected { problem } = &result.outcome
                && problem.name() == Some("raw-not-uploaded")
                && let Some(raw) = raw
            {
                uploaded.remove(&raw);
                again |= !refused.insert(raw);
            }
        }
        let rejected = cx
            .write(move |w| w.record_results(mailbox_id, history, &results))
            .await?;
        cx.answered.notify_waiters();
        if rejected {
            tracing::warn!(%mailbox_id, "the server rejected an Action");
            cx.observer.actions_dropped();
        }
        if again {
            // It says so of what it has just taken. Waiting may help, and sending at once won't.
            return Err(Failure::Bug(
                "an upload is refused though it was taken".into(),
            ));
        }
    }
}

/// Uploads the raw message of a save, which the store holds while the save waits.
async fn upload(cx: &Context, mailbox_id: Uuid, hash: String) -> Result<(), Failure> {
    let wanted = hash.clone();
    let raw = read(&cx.store, move |s| s.draft_raw(&wanted)).await?;
    match raw {
        Some(raw) => cx.session.upload(mailbox_id, &hash, raw, &cx.stop).await,
        // A later save has taken its place, which `take_batch` will find.
        None => Ok(()),
    }
}

/// Brings the store's copy of the Mailbox up to date: a first sync if it has
/// never finished one, changes otherwise, and a Resync if the changes have
/// expired or the store doesn't know which history its version belongs to.
async fn pull(cx: &Context, mailbox_id: Uuid) -> Result<(), Failure> {
    let synced = read(&cx.store, move |s| {
        Ok((s.synced_version(mailbox_id)?, s.synced_history(mailbox_id)?))
    })
    .await?;
    match synced {
        (None, _) => tracing::info!(%mailbox_id, "first sync"),
        (Some(since), None) => {
            tracing::info!(%mailbox_id, since, "synced before histories; resyncing");
        }
        (Some(since), Some(history)) => match changes(cx, mailbox_id, since, history).await {
            Err(Failure::ChangesExpired) => {
                tracing::warn!(%mailbox_id, since, "changes expired; resyncing");
            }
            outcome => return outcome,
        },
    }
    let mut outcome = first_sync(cx, mailbox_id).await;
    for _ in 0..MORE_FIRST_SYNCS {
        if outcome != Err(Failure::ChangesExpired) {
            break;
        }
        tracing::warn!(%mailbox_id, "changes expired as a first sync ended; resyncing");
        outcome = first_sync(cx, mailbox_id).await;
    }
    outcome
}

/// Labels and the version `V`, then Messages page by page, then changes
/// since `V`. `V` and its history are saved with the last page, so a first
/// sync stopped part-way starts again.
///
/// The server's copy replaces the store's whatever its version: rows held
/// from a first sync that stopped, or from before a server restore, can't
/// be trusted. The last page also removes whatever the listing didn't
/// return. The outbox is kept, and lies over the new state.
async fn first_sync(cx: &Context, mailbox_id: Uuid) -> Result<(), Failure> {
    let mut labels = cx.session.labels(mailbox_id).await?;
    // System labels first. One may take over from a Label that comes back with no role, which the
    // store can only tell while it still holds the role.
    labels.labels.sort_by_key(|label| label.role.is_none());
    let (version, history) = (labels.version, labels.history);
    let label_ids: Vec<Uuid> = labels.labels.iter().map(|l| l.id).collect();
    cx.write(move |w| {
        // A result of another history says nothing of the versions that come now.
        w.forget_results_before(history)?;
        for label in &labels.labels {
            w.replace_label(mailbox_id, label)?;
        }
        Ok(())
    })
    .await?;

    let mut message_ids = Vec::new();
    let mut cursor = None;
    loop {
        cx.check_stop()?;
        let page = cx.session.messages(mailbox_id, cursor).await?;
        let last = page.next_cursor.is_none();
        message_ids.extend(page.messages.iter().map(|m| m.id));
        let keep = last.then(|| (label_ids.clone(), std::mem::take(&mut message_ids)));
        cursor = page.next_cursor;
        let now = unix_seconds((cx.clock)());
        cx.write(move |w| {
            w.take_page(mailbox_id, history, &page.messages, true, now)?;
            if let Some((labels, messages)) = keep {
                w.keep_unlisted_drafts(mailbox_id, history, &messages, now)?;
                w.remove_absent(mailbox_id, &labels, &messages)?;
                w.set_synced_version(mailbox_id, version)?;
                w.set_synced_history(mailbox_id, history)?;
                w.set_last_history(history)?;
                w.settle_outbox(mailbox_id)?;
            }
            Ok(())
        })
        .await?;
        if last {
            break;
        }
    }
    tracing::info!(%mailbox_id, version, "first sync done");
    changes(cx, mailbox_id, version, history).await
}

/// Pulls changes since `since` in `history`, page by page, and saves the new
/// version with the last page.
async fn changes(cx: &Context, mailbox_id: Uuid, since: i64, history: Uuid) -> Result<(), Failure> {
    let mut cursor = None;
    loop {
        cx.check_stop()?;
        let page: Changes = cx
            .session
            .changes(mailbox_id, since, history, cursor)
            .await?;
        let version = page.version;
        cursor = page.next_cursor.clone();
        let now = unix_seconds((cx.clock)());
        cx.write(move |w| {
            for label in &page.labels {
                w.apply_label(mailbox_id, label)?;
            }
            w.take_page(mailbox_id, history, &page.messages, false, now)?;
            for deleted in &page.deleted {
                w.apply_deleted(mailbox_id, deleted)?;
            }
            if let Some(version) = page.version {
                w.set_synced_version(mailbox_id, version)?;
                w.settle_outbox(mailbox_id)?;
            }
            Ok(())
        })
        .await?;
        if let Some(version) = version {
            if version != since {
                tracing::info!(%mailbox_id, since, version, "synced changes");
            }
            return Ok(());
        }
        if cursor.is_none() {
            return Err(Failure::Bug(
                "a changes page with no cursor or version".into(),
            ));
        }
    }
}
