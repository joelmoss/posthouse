//! Syncing one Mailbox: first sync, changes and Resync (sync spec, sections
//! 4 and 5).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use posthouse_protocol::Changes;
use uuid::Uuid;

use super::client::{Failure, Session};
use crate::engine::Observer;
use crate::store::{self, Store, View, Writes};

/// What one Mailbox's sync needs.
pub(crate) struct Context {
    pub(crate) session: Arc<Session>,
    pub(crate) store: Arc<Store>,
    pub(crate) observer: Arc<dyn Observer>,
    /// Set by `stop()`, and checked between pages.
    pub(crate) stopping: Arc<AtomicBool>,
}

impl Context {
    fn check_stop(&self) -> Result<(), Failure> {
        if self.stopping.load(Ordering::SeqCst) {
            Err(Failure::Stopped)
        } else {
            Ok(())
        }
    }

    /// Runs a write on a blocking thread, and tells the observer which
    /// Views it changed.
    async fn write<F>(&self, f: F) -> Result<(), Failure>
    where
        F: FnOnce(&Writes<'_>) -> store::Result<()> + Send + 'static,
    {
        let views = write(&self.store, f).await?;
        if !views.is_empty() {
            self.observer.views_changed(views);
        }
        Ok(())
    }
}

/// Runs a write on a blocking thread, and returns the Views it changed.
pub(crate) async fn write<F>(store: &Arc<Store>, f: F) -> Result<Vec<View>, Failure>
where
    F: FnOnce(&Writes<'_>) -> store::Result<()> + Send + 'static,
{
    let store = Arc::clone(store);
    let ((), views) = tokio::task::spawn_blocking(move || store.write_views(f))
        .await
        .map_err(|_| Failure::Bug("the store's write panicked".into()))?
        .map_err(store_failure)?;
    Ok(views)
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
        store::Error::Json(_) => "the store holds JSON it can't read".to_owned(),
        other => other.to_string(),
    };
    Failure::Bug(format!("store: {reason}"))
}

/// How many more times a first sync runs when the changes that end it have
/// expired already.
const MORE_FIRST_SYNCS: u32 = 1;

/// Brings the Mailbox up to date: a first sync if it has never finished
/// one, changes otherwise, and a Resync if the changes have expired or the
/// store doesn't know which history its version belongs to.
pub(crate) async fn sync(cx: &Context, mailbox_id: Uuid) -> Result<(), Failure> {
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
/// return.
async fn first_sync(cx: &Context, mailbox_id: Uuid) -> Result<(), Failure> {
    let labels = cx.session.labels(mailbox_id).await?;
    let (version, history) = (labels.version, labels.history);
    let label_ids: Vec<Uuid> = labels.labels.iter().map(|l| l.id).collect();
    cx.write(move |w| {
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
        cx.write(move |w| {
            for message in &page.messages {
                w.replace_message(mailbox_id, message)?;
            }
            if let Some((labels, messages)) = keep {
                w.remove_absent(mailbox_id, &labels, &messages)?;
                w.set_synced_version(mailbox_id, version)?;
                w.set_synced_history(mailbox_id, history)?;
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
        cx.write(move |w| {
            for label in &page.labels {
                w.apply_label(mailbox_id, label)?;
            }
            for message in &page.messages {
                w.apply_message(mailbox_id, message)?;
            }
            for deleted in &page.deleted {
                w.apply_deleted(mailbox_id, deleted)?;
            }
            if let Some(version) = page.version {
                w.set_synced_version(mailbox_id, version)?;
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
