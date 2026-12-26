//! Uploading the raw messages of saves, beside the passes that send Actions and fetch mail, so
//! neither waits for the other.

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, MutexGuard};
use std::time::SystemTime;

use futures::StreamExt;
use futures::stream::FuturesUnordered;
use tokio::sync::Notify;
use tokio::time::Instant;
use uuid::Uuid;

use super::client::Failure;
use super::mailbox::Context;
use crate::engine::{Jitter, LONGEST_RETRY, sleep_until, time_after};
use crate::sync::backoff;

/// What every Mailbox's uploads have come to.
#[derive(Default)]
pub(crate) struct Uploads {
    mailboxes: Mutex<HashMap<Uuid, Uploading>>,
    /// A pass found something to upload, or a wait is over.
    wanted: Notify,
}

#[derive(Default)]
struct Uploading {
    is_wanted: bool,
    is_running: bool,
    /// The hashes of what the server has said it has, until their saves are answered.
    ready: HashSet<String>,
    /// Those it then said it hadn't.
    refused: HashSet<String>,
    /// The drafts whose upload failed. Each waits by itself.
    failed: HashMap<Uuid, Failed>,
}

struct Failed {
    failure: Failure,
    attempts: u32,
    retry: Instant,
    retry_at: SystemTime,
}

/// How the uploads are getting on, taken together.
pub(crate) enum Progress {
    /// Nothing is left to upload.
    Done,
    Uploading,
    /// Some draft's upload has failed, and is tried again then.
    Failed(Failure, SystemTime),
}

impl Uploading {
    fn held(&self) -> HashSet<Uuid> {
        let now = Instant::now();
        let held = self.failed.iter().filter(|(_, failed)| failed.retry > now);
        held.map(|(id, _)| *id).collect()
    }

    fn fail(&mut self, draft: Uuid, failure: Failure, jitter: &Jitter, now: SystemTime) {
        let attempts = self.failed.get(&draft).map_or(0, |failed| failed.attempts);
        let wait = match failure {
            Failure::Busy {
                retry_after: Some(wait),
                ..
            } => wait.min(LONGEST_RETRY),
            _ => backoff(attempts, jitter()),
        };
        let failed = Failed {
            failure,
            attempts: attempts.saturating_add(1),
            retry: Instant::now() + wait,
            retry_at: time_after(now, wait),
        };
        self.failed.insert(draft, failed);
    }
}

impl Uploads {
    fn mailboxes(&self) -> MutexGuard<'_, HashMap<Uuid, Uploading>> {
        self.mailboxes.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The hashes the server has, and the drafts whose upload waits after a failure.
    pub(crate) fn state(&self, mailbox_id: Uuid) -> (HashSet<String>, HashSet<Uuid>) {
        let mailboxes = self.mailboxes();
        let uploading = mailboxes.get(&mailbox_id);
        uploading.map_or_else(Default::default, |u| (u.ready.clone(), u.held()))
    }

    /// Uploads what the Mailbox's saves wait for, if that isn't under way.
    pub(crate) fn start(&self, mailbox_id: Uuid) {
        self.mailboxes().entry(mailbox_id).or_default().is_wanted = true;
        self.wanted.notify_one();
    }

    /// Ends the waits after failures.
    pub(crate) fn retry_now(&self) {
        let now = Instant::now();
        for uploading in self.mailboxes().values_mut() {
            for failed in uploading.failed.values_mut() {
                failed.retry = now;
            }
        }
        self.wanted.notify_one();
    }

    /// The Mailbox has gone, and its saves with it.
    pub(crate) fn forget(&self, mailbox_id: Uuid) {
        self.mailboxes().remove(&mailbox_id);
    }

    /// The server has answered the save of `raw`, so it matters no more.
    pub(crate) fn answered(&self, mailbox_id: Uuid, raw: &str) {
        if let Some(uploading) = self.mailboxes().get_mut(&mailbox_id) {
            uploading.ready.remove(raw);
            uploading.refused.remove(raw);
        }
    }

    /// The server says it hasn't got `raw`, though it said it had. It is uploaded again: at once the
    /// first time, and after a wait from then on.
    pub(crate) fn refused(&self, cx: &Context, mailbox_id: Uuid, draft: Uuid, raw: String) {
        let mut mailboxes = self.mailboxes();
        let uploading = mailboxes.entry(mailbox_id).or_default();
        uploading.ready.remove(&raw);
        if !uploading.refused.insert(raw) {
            let failure = Failure::Bug("an upload is refused though it was taken".into());
            uploading.fail(draft, failure, &cx.jitter, (cx.clock)());
        }
    }

    pub(crate) fn progress(&self) -> Progress {
        let mailboxes = self.mailboxes();
        let failed = mailboxes.values().flat_map(|u| u.failed.values());
        if let Some(failed) = failed.min_by_key(|failed| failed.retry) {
            return Progress::Failed(failed.failure.clone(), failed.retry_at);
        }
        if mailboxes.values().any(|u| u.is_wanted || u.is_running) {
            Progress::Uploading
        } else {
            Progress::Done
        }
    }

    /// Whether nothing is uploading, and something waits after a failure.
    pub(crate) fn is_waiting(&self) -> bool {
        let mailboxes = self.mailboxes();
        !mailboxes.values().any(|u| u.is_wanted || u.is_running)
            && mailboxes.values().any(|u| !u.failed.is_empty())
    }

    /// The Mailboxes to begin on now, each with one task at a time.
    fn take_due(&self) -> Vec<Uuid> {
        let now = Instant::now();
        let mut due = Vec::new();
        for (&mailbox_id, uploading) in self.mailboxes().iter_mut() {
            let is_due = uploading.is_wanted || uploading.failed.values().any(|f| f.retry <= now);
            if is_due && !uploading.is_running {
                uploading.is_wanted = false;
                uploading.is_running = true;
                due.push(mailbox_id);
            }
        }
        due
    }

    fn next_retry(&self) -> Option<Instant> {
        let mailboxes = self.mailboxes();
        let idle = mailboxes.values().filter(|u| !u.is_running);
        idle.flat_map(|u| u.failed.values().map(|f| f.retry)).min()
    }

    /// Uploads until the run stops. `wake` has a pass sync the Mailbox, and fetch `/v1/me` first if
    /// it is told to.
    pub(crate) async fn run(&self, cx: &Context, wake: impl Fn(Uuid, bool)) {
        let mut going = FuturesUnordered::new();
        while !cx.stop.is_set() {
            for mailbox_id in self.take_due() {
                going.push(self.upload_all(cx, mailbox_id, &wake));
            }
            tokio::select! {
                Some(()) = going.next(), if !going.is_empty() => {}
                () = self.wanted.notified() => {}
                () = sleep_until(self.next_retry()) => {}
                () = cx.stop.stopped() => {}
            }
        }
        // Each ends by itself, once a refresh it has under way has.
        while going.next().await.is_some() {}
    }

    /// Uploads what waits in the Mailbox, one after another.
    async fn upload_all(&self, cx: &Context, mailbox_id: Uuid, wake: &impl Fn(Uuid, bool)) {
        loop {
            let (ready, held) = self.state(mailbox_id);
            let next = cx
                .write(move |w| w.begin_upload(mailbox_id, &ready, &held))
                .await;
            let (draft, hash, raw) = match next {
                Ok(Some(next)) => next,
                Ok(None) => break,
                Err(failure) => {
                    // The next pass to come tries again. Waking one now would go round for ever.
                    tracing::error!(%mailbox_id, ?failure, "couldn't read what to upload");
                    if let Some(uploading) = self.mailboxes().get_mut(&mailbox_id) {
                        uploading.is_running = false;
                    }
                    return;
                }
            };
            let outcome = cx.session.upload(mailbox_id, &hash, raw, &cx.stop).await;
            let is_gone = outcome == Err(Failure::NotFound);
            {
                let mut mailboxes = self.mailboxes();
                let Some(uploading) = mailboxes.get_mut(&mailbox_id) else {
                    return;
                };
                match outcome {
                    Ok(()) => {
                        uploading.failed.remove(&draft);
                        uploading.ready.insert(hash);
                    }
                    Err(Failure::Stopped) => {
                        uploading.is_running = false;
                        return;
                    }
                    Err(failure) => {
                        tracing::warn!(%mailbox_id, ?failure, "upload failed; waiting");
                        uploading.fail(draft, failure, &cx.jitter, (cx.clock)());
                    }
                }
            }
            wake(mailbox_id, is_gone);
        }
        if let Some(uploading) = self.mailboxes().get_mut(&mailbox_id) {
            uploading.is_running = false;
            // Nothing was left of those whose wait was over.
            let now = Instant::now();
            uploading.failed.retain(|_, failed| failed.retry > now);
        }
        cx.answered.notify_waiters();
        wake(mailbox_id, false);
    }
}
