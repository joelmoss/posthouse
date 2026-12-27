//! Saving and sending drafts: uploading each one's raw message, then having the server take its
//! `save_draft` or its `send`, one at a time and each by itself. This goes on beside the passes
//! that send every other Action and fetch mail, so neither waits for the other.

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, MutexGuard};
use std::time::SystemTime;

use futures::StreamExt;
use futures::stream::FuturesUnordered;
use posthouse_protocol::{Action, ActionOutcome, Change};
use tokio::sync::Notify;
use tokio::time::Instant;
use uuid::Uuid;

use super::client::Failure;
use super::mailbox::{self, Context};
use crate::engine::{LONGEST_RETRY, sleep_until, time_after};
use crate::store::NextSave;
use crate::sync::backoff;

/// How every Mailbox's saves are getting on.
#[derive(Default)]
pub(crate) struct Uploads {
    state: Mutex<State>,
    /// There is something to save, or a wait is over.
    wanted: Notify,
}

#[derive(Default)]
struct State {
    mailboxes: HashMap<Uuid, Saving>,
    /// Everything waits: the server has said when to come back, or the store takes no writes.
    hold: Option<Failed>,
}

#[derive(Default)]
struct Saving {
    is_wanted: bool,
    is_running: bool,
    /// The hashes the server has said it hasn't, just after it had taken them.
    refused: HashSet<String>,
    /// The drafts whose save failed. Each waits by itself.
    failed: HashMap<Uuid, Failed>,
}

struct Failed {
    attempts: u32,
    retry: Instant,
    retry_at: SystemTime,
}

/// How the saves are getting on, taken together.
pub(crate) enum Progress {
    /// None is under way.
    Done,
    Saving,
    /// Some draft's save has failed, and is tried again then.
    Failed(SystemTime),
}

/// What the loop is to do once a save has ended.
#[derive(Clone, Copy)]
pub(crate) enum Ended {
    /// Fetch what it did.
    Saved(Uuid),
    /// Fetch `/v1/me`, since the server says that the Mailbox or the sign-in has gone.
    Gone(Uuid),
    /// Only say how things are.
    Failed,
}

impl Failed {
    fn new(cx: &Context, failure: &Failure, before: Option<&Failed>) -> Failed {
        let attempts = before.map_or(0, |failed| failed.attempts);
        let wait = match failure {
            Failure::Busy {
                retry_after: Some(wait),
                ..
            } => (*wait).min(LONGEST_RETRY),
            _ => backoff(attempts, (cx.jitter)()),
        };
        Failed {
            attempts: attempts.saturating_add(1),
            retry: Instant::now() + wait,
            retry_at: time_after((cx.clock)(), wait),
        }
    }

    fn waits(&self) -> bool {
        self.retry > Instant::now()
    }
}

impl State {
    fn is_held(&self) -> bool {
        self.hold.as_ref().is_some_and(Failed::waits)
    }

    fn is_busy(&self) -> bool {
        self.mailboxes
            .values()
            .any(|saving| saving.is_wanted || saving.is_running)
    }
}

impl Uploads {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The drafts whose save waits after a failure.
    pub(crate) fn waiting(&self, mailbox_id: Uuid) -> HashSet<Uuid> {
        let state = self.state();
        let failed = state
            .mailboxes
            .get(&mailbox_id)
            .map(|saving| &saving.failed);
        let failed = failed.into_iter().flatten();
        let waiting = failed.filter(|(_, failed)| failed.waits());
        waiting.map(|(draft, _)| *draft).collect()
    }

    /// Whether every one of these saves waits after a failure.
    pub(crate) fn all_wait(&self, saves: &[(Uuid, Uuid)]) -> bool {
        let state = self.state();
        state.is_held()
            || saves.iter().all(|(mailbox_id, draft)| {
                let saving = state.mailboxes.get(mailbox_id);
                let failed = saving.and_then(|saving| saving.failed.get(draft));
                failed.is_some_and(Failed::waits)
            })
    }

    pub(crate) fn is_busy(&self) -> bool {
        let state = self.state();
        state.is_busy() && !state.is_held()
    }

    /// Saves what waits in the Mailbox, if that isn't under way.
    pub(crate) fn start(&self, mailbox_id: Uuid) {
        self.state()
            .mailboxes
            .entry(mailbox_id)
            .or_default()
            .is_wanted = true;
        self.wanted.notify_one();
    }

    /// Ends the waits after failures. The next one begins short again, as the loop's does.
    pub(crate) fn retry_now(&self) {
        let now = Instant::now();
        let mut state = self.state();
        let State { mailboxes, hold } = &mut *state;
        let failed = mailboxes
            .values_mut()
            .flat_map(|saving| saving.failed.values_mut());
        for failed in failed.chain(hold) {
            failed.retry = now;
            failed.attempts = 0;
        }
        self.wanted.notify_one();
    }

    /// The Mailbox has gone, and its saves with it.
    pub(crate) fn forget(&self, mailbox_id: Uuid) {
        self.state().mailboxes.remove(&mailbox_id);
    }

    pub(crate) fn progress(&self) -> Progress {
        let state = self.state();
        let hold = state.hold.as_ref().filter(|_| state.is_busy());
        let failed = state.mailboxes.values().flat_map(|s| s.failed.values());
        if let Some(failed) = hold.or(failed.min_by_key(|failed| failed.retry)) {
            Progress::Failed(failed.retry_at)
        } else if state.is_busy() {
            Progress::Saving
        } else {
            Progress::Done
        }
    }

    /// The Mailboxes to begin on now, each with one task at a time.
    fn take_due(&self) -> Vec<Uuid> {
        let mut due = Vec::new();
        let mut state = self.state();
        if state.is_held() {
            return due;
        }
        for (&mailbox_id, saving) in &mut state.mailboxes {
            let is_due = saving.is_wanted || saving.failed.values().any(|f| !f.waits());
            if is_due && !saving.is_running {
                saving.is_wanted = false;
                saving.is_running = true;
                due.push(mailbox_id);
            }
        }
        due
    }

    fn next_retry(&self) -> Option<Instant> {
        let state = self.state();
        if let Some(hold) = state.hold.as_ref().filter(|hold| hold.waits()) {
            return Some(hold.retry);
        }
        let idle = state.mailboxes.values().filter(|saving| !saving.is_running);
        idle.flat_map(|saving| saving.failed.values().map(|failed| failed.retry))
            .min()
    }

    /// Everything waits after this failure, and the Mailbox goes on from here then.
    /// A longer wait that is still on stays as it is.
    fn hold(&self, cx: &Context, mailbox_id: Uuid, failure: &Failure) {
        tracing::warn!(%mailbox_id, ?failure, "couldn't save a draft; all of them wait");
        let mut state = self.state();
        let hold = Failed::new(cx, failure, state.hold.as_ref());
        let is_longer = |held: &Failed| held.waits() && held.retry > hold.retry;
        if !state.hold.as_ref().is_some_and(is_longer) {
            state.hold = Some(hold);
        }
        if let Some(saving) = state.mailboxes.get_mut(&mailbox_id) {
            saving.is_wanted = true;
        }
    }

    fn fail(&self, cx: &Context, mailbox_id: Uuid, draft: Uuid, failure: &Failure) {
        tracing::warn!(%mailbox_id, ?failure, "couldn't save a draft; it waits");
        if let Some(saving) = self.state().mailboxes.get_mut(&mailbox_id) {
            let failed = Failed::new(cx, failure, saving.failed.get(&draft));
            saving.failed.insert(draft, failed);
        }
    }

    /// Nothing can be done now for the drafts whose wait is over, or they would be due for ever.
    /// Those `passed_over` were still waiting when the store was asked, so they are due next.
    fn forget_ended_waits(&self, mailbox_id: Uuid, passed_over: &HashSet<Uuid>) {
        if let Some(saving) = self.state().mailboxes.get_mut(&mailbox_id) {
            let failed = &mut saving.failed;
            failed.retain(|draft, failed| failed.waits() || passed_over.contains(draft));
        }
    }

    /// Saves drafts until the run stops, and tells the loop as each has ended.
    pub(crate) async fn run(&self, cx: &Context, tell: impl Fn(Ended)) {
        let mut going = FuturesUnordered::new();
        while !cx.stop.is_set() {
            for mailbox_id in self.take_due() {
                going.push(self.save_all(cx, mailbox_id, &tell));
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

    /// Saves what waits in the Mailbox, one after another.
    async fn save_all(&self, cx: &Context, mailbox_id: Uuid, tell: &impl Fn(Ended)) {
        while !cx.stop.is_set() {
            if self.state().is_held() {
                if let Some(saving) = self.state().mailboxes.get_mut(&mailbox_id) {
                    saving.is_wanted = true;
                }
                break;
            }
            let history = match mailbox::sendable_in(cx, mailbox_id).await {
                Ok(Some(history)) => history,
                // The store's copy isn't of the server's History yet. The pass that brings it
                // starts this again.
                Ok(None) => {
                    self.forget_ended_waits(mailbox_id, &HashSet::new());
                    break;
                }
                Err(failure) => {
                    self.hold(cx, mailbox_id, &failure);
                    break;
                }
            };
            let waiting = self.waiting(mailbox_id);
            let passed_over = waiting.clone();
            let next = cx.write(move |w| w.begin_save(mailbox_id, &waiting)).await;
            let next = match next {
                Ok(Some(next)) => next,
                Ok(None) => {
                    self.forget_ended_waits(mailbox_id, &passed_over);
                    break;
                }
                Err(failure) => {
                    self.hold(cx, mailbox_id, &failure);
                    break;
                }
            };
            let (draft, hash) = (next.draft, next.hash.clone());
            match self.save(cx, mailbox_id, history, next).await {
                Ok(true) => {
                    let mut state = self.state();
                    // It may have been under way when the server told another to wait.
                    if !state.is_held() {
                        state.hold = None;
                    }
                    if let Some(saving) = state.mailboxes.get_mut(&mailbox_id) {
                        saving.failed.remove(&draft);
                    }
                    drop(state);
                    tell(Ended::Saved(mailbox_id));
                }
                Err(Failure::Stopped) => break,
                Ok(false) => {
                    let mut state = self.state();
                    let Some(saving) = state.mailboxes.get_mut(&mailbox_id) else {
                        break;
                    };
                    // Uploaded again at once the first time, and after a wait from then on.
                    let is_new = saving.refused.insert(hash);
                    drop(state);
                    if !is_new {
                        let refused = "an upload is refused though it was taken";
                        self.fail(cx, mailbox_id, draft, &Failure::Bug(refused.into()));
                    }
                }
                Err(failure) => {
                    let is_over = failure.signs_out().is_some()
                        || matches!(
                            failure,
                            Failure::NotFound | Failure::UpgradeRequired | Failure::ChangesExpired
                        );
                    let is_told_when = matches!(
                        failure,
                        Failure::Busy {
                            retry_after: Some(_),
                            ..
                        }
                    );
                    if is_told_when {
                        self.hold(cx, mailbox_id, &failure);
                    } else {
                        self.fail(cx, mailbox_id, draft, &failure);
                    }
                    cx.answered.notify_waiters();
                    if is_over {
                        tell(Ended::Gone(mailbox_id));
                    }
                }
            }
        }
        if let Some(saving) = self.state().mailboxes.get_mut(&mailbox_id) {
            saving.is_running = false;
        }
        cx.answered.notify_waiters();
        tell(Ended::Failed);
    }

    /// Uploads the draft's raw message, and has the server save or send it. Returns whether it
    /// answered that: it may say that it hasn't got the raw message after all.
    async fn save(
        &self,
        cx: &Context,
        mailbox_id: Uuid,
        history: Uuid,
        next: NextSave,
    ) -> Result<bool, Failure> {
        let session = &cx.session;
        // A `send` too, though its save was uploaded: a restore may have lost that.
        session
            .upload(mailbox_id, &next.hash, next.raw, &cx.stop)
            .await?;
        let mut action: Action = next.action;
        let mut is_first_try = false;
        if let Change::Send { .. } = action.change {
            // Only now may the server have it, so a Mac that is offline can still call it off.
            let (position, hash) = (next.position, next.hash.clone());
            let begin = cx.write(move |w| w.begin_send(position, &hash, history));
            match begin.await? {
                Some(begun) => (action, is_first_try) = begun,
                None => return Ok(true),
            }
        }
        let results = match mailbox::act(cx, mailbox_id, history, vec![action]).await {
            // The server was restored, and applied nothing. Nor can it have had this before: below
            // here a request goes again only once the server has answered that it didn't take it.
            Err(Failure::ChangesExpired) if is_first_try => {
                let position = next.position;
                cx.write(move |w| w.forget_first_try(position, history))
                    .await?;
                return Err(Failure::ChangesExpired);
            }
            results => results?,
        };
        let is_missing = results.iter().any(|result| {
            matches!(&result.outcome, ActionOutcome::Rejected { problem }
                if problem.name() == Some("raw-not-uploaded"))
        });
        if is_missing {
            return Ok(false);
        }
        if let Some(saving) = self.state().mailboxes.get_mut(&mailbox_id) {
            saving.refused.remove(&next.hash);
        }
        Ok(true)
    }
}
