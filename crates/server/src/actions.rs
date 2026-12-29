//! Applying the Actions a Device sends from its outbox
//! (docs/specs/sync-protocol.md, section 9).
//!
//! Each Action runs in a transaction of its own, which holds the Mailbox, so
//! Actions apply in one order whichever Devices send them. Its result is
//! written in the same transaction. One sent again finds that result, and is
//! never applied twice, however its first answer was lost.
//!
//! A batch names the history the Device believes the server is in. After a
//! restore that is another one, and nothing in the batch is applied: Actions
//! taken before these may have been lost, and must be sent again first.

use std::collections::BTreeMap;

use axum::Json;
use axum::extract::{Path, State};
use posthouse_protocol::{
    ACTION_DAYS, Action, ActionOutcome, ActionResult, ActionResults, Actions, Change, Flag, Label,
    MAX_ACTION_MESSAGES, MAX_ACTIONS, NewName, SavedAs, change_labels_of, free_label_name,
    is_meant_for, rename_labels,
};
use sqlx::types::Json as Jsonb;
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use crate::audit::Actor;
use crate::auth::guard::SignedIn;
use crate::daily_limit::DailyLimits;
use crate::deleting;
use crate::deliver;
use crate::drafts;
use crate::history;
use crate::ingest;
use crate::mailbox::HeldMailbox;
use crate::problem::{ApiJson, Problem};
use crate::state::AppState;
use crate::storage;
use crate::sync;
use crate::uploads::{self, Upload};

/// Applies a batch, in order. When one fails for a reason of the server's own,
/// the ones before it stay applied, and their results are the answer: the
/// Device sends the rest again. With none before it, the failure is.
pub async fn apply_all(
    State(state): State<AppState>,
    signed_in: SignedIn,
    Path(mailbox_id): Path<String>,
    ApiJson(batch): ApiJson<Actions>,
) -> Result<Json<ActionResults>, Problem> {
    let Actions {
        history,
        actions,
        some_results,
    } = batch;
    let mut conn = state.db.acquire().await?;
    let mailbox = sync::open(&mut conn, &signed_in, &mailbox_id).await?;
    // Here as well as with each Action: this begins the history of a database just restored, which
    // must not happen while a Mailbox is held.
    if history != history::current(&mut conn).await? {
        return Err(Problem::restored());
    }
    drop(conn);
    if actions.len() > MAX_ACTIONS {
        return Err(Problem::bad_request());
    }
    let mut results = Vec::with_capacity(actions.len());
    for action in &actions {
        match apply(&state, &signed_in, mailbox.id, history, action).await {
            Ok(result) => results.push(result),
            Err(problem) if some_results && problem.is_ours() && !results.is_empty() => break,
            Err(problem) => return Err(problem),
        }
    }
    Ok(Json(ActionResults { results }))
}

async fn apply(
    state: &AppState,
    signed_in: &SignedIn,
    mailbox_id: Uuid,
    history: Uuid,
    action: &Action,
) -> Result<ActionResult, Problem> {
    let actor = Actor::device(signed_in.user_id, signed_in.device_id);
    // Before the Mailbox is held, since it reads the object storage.
    let upload = match &action.change {
        Change::SaveDraft { raw, .. } | Change::Send { raw, .. } => {
            // One seen already needs no message read. Both are asked again with the Mailbox held.
            let mut conn = state.db.acquire().await?;
            if history::find(&mut conn).await? != Some(history) {
                return Err(Problem::restored());
            }
            if let Some(duplicate) = seen(&mut conn, mailbox_id, action.id).await? {
                return Ok(duplicate);
            }
            drop(conn);
            uploads::load(state, signed_in.user_id, mailbox_id, raw).await?
        }
        _ => None,
    };
    let mut held = HeldMailbox::begin(&state.db, mailbox_id, &actor)
        .await?
        .ok_or_else(Problem::not_found)?;
    // The database may have been restored since the batch began.
    if history::find(&mut held).await? != Some(history) {
        return Err(Problem::restored());
    }
    let id = action.id;
    if let Some(duplicate) = seen(&mut held, mailbox_id, id).await? {
        return Ok(duplicate);
    }
    let mut delivery = None;
    let limits = state.daily_limits;
    let outcome = match change(&mut held, &action.change, upload.as_ref(), history, limits).await? {
        Ok(done) => {
            delivery = done.delivery;
            ActionOutcome::Applied {
                version: held.version(),
                saved: done.saved,
            }
        }
        Err(rejection) => ActionOutcome::Rejected {
            problem: rejection.into(),
        },
    };
    let result = ActionResult { id, outcome };
    sqlx::query!(
        "INSERT INTO action_results (mailbox_id, id, result) VALUES ($1, $2, $3)",
        mailbox_id,
        id,
        Jsonb(&result) as _
    )
    .execute(&mut *held)
    .await?;
    held.commit().await?;
    if let Some(delivery) = delivery {
        delivery.announce(&state.db).await;
    }
    Ok(result)
}

/// The answer to an Action whose ID the Mailbox has seen, with the result it had then.
async fn seen(
    conn: &mut PgConnection,
    mailbox_id: Uuid,
    id: Uuid,
) -> sqlx::Result<Option<ActionResult>> {
    let seen = sqlx::query_scalar!(
        r#"SELECT result AS "result: Jsonb<ActionResult>" FROM action_results
           WHERE mailbox_id = $1 AND id = $2"#,
        mailbox_id,
        id
    )
    .fetch_optional(conn)
    .await?;
    Ok(seen.map(|Jsonb(original)| ActionResult {
        id,
        outcome: ActionOutcome::Duplicate {
            original: Box::new(original),
        },
    }))
}

/// What an Action that was applied did, beyond the Mailbox's version.
#[derive(Default)]
struct Done {
    /// The Message that a draft was saved or sent as, if not the one named.
    saved: Option<SavedAs>,
    /// To log once it is committed.
    delivery: Option<deliver::Made>,
}

/// Makes the change, or says why it can't be made. A rejection comes before
/// anything is written, since its result is committed all the same. `upload` is the raw message
/// that a `save_draft` or a `send` names, if the Mailbox has it, and `history` the one the server
/// is in.
async fn change(
    held: &mut HeldMailbox,
    change: &Change,
    upload: Option<&Upload>,
    history: Uuid,
    limits: DailyLimits,
) -> Result<Result<Done, Problem>, Problem> {
    if change.message_ids().len() > MAX_ACTION_MESSAGES {
        return Ok(Err(Problem::too_many_messages()));
    }
    let done = match change {
        Change::ChangeLabels {
            message_ids,
            add,
            remove,
            drafts,
        } => Ok(change_labels(held, message_ids, add, remove, drafts).await?),
        Change::ChangeFlags {
            message_ids,
            add,
            remove,
        } => Ok(change_flags(held, message_ids, add, remove).await?),
        Change::DeleteForever {
            message_ids,
            drafts,
        } => Ok(deleting::delete_forever(held, message_ids, drafts).await?),
        Change::CreateLabel { label_id, name } => create_label(held, *label_id, name).await?,
        Change::RenameLabel {
            label_id,
            name,
            nested,
        } => rename_label(held, *label_id, name, nested).await?,
        Change::DeleteLabel { label_id } => delete_label(held, *label_id).await?,
        Change::SaveDraft {
            message_id,
            base_raw,
            was_sent,
            may_repeat,
            raw: _,
        } => {
            let Some(upload) = upload else {
                return Ok(Err(Problem::raw_not_uploaded()));
            };
            let save = drafts::Save {
                message_id: *message_id,
                base_raw: base_raw.as_deref(),
                was_sent: *was_sent,
                may_repeat: *may_repeat,
            };
            let saved = drafts::save(held, &save, upload).await?;
            return Ok(saved.map(|saved| Done {
                saved,
                delivery: None,
            }));
        }
        Change::Send {
            message_id,
            raw,
            answers,
            first_tried_in,
            may_repeat,
        } => {
            let send = drafts::Send {
                message_id: *message_id,
                raw,
                answers: *answers,
                lost_history: Some(*first_tried_in).filter(|tried_in| *tried_in != history),
                may_repeat: *may_repeat,
            };
            return match drafts::send(held, &send, upload, limits).await {
                Ok(sent) => Ok(Ok(Done {
                    saved: sent.sent_as,
                    delivery: Some(sent.delivery),
                })),
                Err(problem) if problem.is_ours() => Err(problem),
                Err(rejection) => Ok(Err(rejection)),
            };
        }
    };
    Ok(done.map(|()| Done::default()))
}

/// Makes a Label with the ID the Device chose. One that is there already, or has been deleted, is
/// left as it is.
async fn create_label(
    held: &mut HeldMailbox,
    label_id: Uuid,
    name: &str,
) -> sqlx::Result<Result<(), Problem>> {
    let mailbox_id = held.mailbox_id();
    let known = sqlx::query_scalar!(
        r#"SELECT EXISTS (SELECT 1 FROM labels WHERE mailbox_id = $1 AND id = $2)
               OR EXISTS (SELECT 1 FROM deletion_markers
                          WHERE mailbox_id = $1 AND kind = 'label' AND id = $2) AS "known!""#,
        mailbox_id,
        label_id
    )
    .fetch_one(&mut **held)
    .await?;
    if known {
        return Ok(Ok(()));
    }
    let labels = all_labels(held).await?;
    let name = match free_label_name(labels.iter(), name) {
        Ok(name) => name,
        Err(refusal) => return Ok(Err(Problem::label_name(refusal))),
    };
    let version = held.take_version().await?;
    sqlx::query!(
        "INSERT INTO labels (mailbox_id, id, version, name) VALUES ($1, $2, $3, $4)",
        mailbox_id,
        label_id,
        version,
        name
    )
    .execute(&mut **held)
    .await?;
    Ok(Ok(()))
}

/// Renames a Label and those nested under it, or none of them. One that is gone, or has the name
/// already, is left alone.
async fn rename_label(
    held: &mut HeldMailbox,
    label_id: Uuid,
    name: &str,
    nested: &[NewName],
) -> sqlx::Result<Result<(), Problem>> {
    let labels = all_labels(held).await?;
    let renames = match rename_labels(&labels, label_id, name, nested) {
        Ok(renames) => renames,
        Err(refusal) => return Ok(Err(Problem::label_name(refusal))),
    };
    if renames.is_empty() {
        return Ok(Ok(()));
    }
    let mailbox_id = held.mailbox_id();
    let version = held.take_version().await?;
    let (ids, names): (Vec<Uuid>, Vec<String>) = renames
        .into_iter()
        .map(|new| (new.label_id, new.name))
        .unzip();
    // One may take the name another is giving up, and the index checks each row as it changes. No
    // Label's name begins with a slash.
    sqlx::query!(
        "UPDATE labels SET name = '/' || id::text WHERE mailbox_id = $1 AND id = ANY($2)",
        mailbox_id,
        &ids
    )
    .execute(&mut **held)
    .await?;
    sqlx::query!(
        "UPDATE labels l SET name = renamed.name, version = $4
         FROM unnest($2::uuid[], $3::text[]) AS renamed (id, name)
         WHERE l.mailbox_id = $1 AND l.id = renamed.id",
        mailbox_id,
        &ids,
        &names,
        version
    )
    .execute(&mut **held)
    .await?;
    Ok(Ok(()))
}

async fn all_labels(held: &mut HeldMailbox) -> sqlx::Result<Vec<Label>> {
    let mailbox_id = held.mailbox_id();
    let rows = sqlx::query!(
        "SELECT id, version, name, role FROM labels WHERE mailbox_id = $1",
        mailbox_id
    )
    .fetch_all(&mut **held)
    .await?;
    let role = |role: Option<&str>| {
        sync::label_role(role).map_err(|_| sqlx::Error::Decode("an unknown role".into()))
    };
    rows.into_iter()
        .map(|row| {
            Ok(Label {
                id: row.id,
                version: row.version,
                role: role(row.role.as_deref())?,
                name: row.name,
            })
        })
        .collect()
}

/// Deletes a Label, taking it off every Message, and leaves a deletion marker. A Message it was the
/// last Label of goes to the Inbox. One that is gone is passed over.
async fn delete_label(held: &mut HeldMailbox, label_id: Uuid) -> sqlx::Result<Result<(), Problem>> {
    let mailbox_id = held.mailbox_id();
    let system = sqlx::query_scalar!(
        r#"SELECT role IS NOT NULL AS "system!" FROM labels WHERE mailbox_id = $1 AND id = $2"#,
        mailbox_id,
        label_id
    )
    .fetch_optional(&mut **held)
    .await?;
    match system {
        None => return Ok(Ok(())),
        Some(true) => {
            let title = "System labels can't be deleted";
            return Ok(Err(Problem::system_label(title)));
        }
        Some(false) => {}
    }
    let version = held.take_version().await?;
    // The Inbox goes on before the Label comes off, while its Messages can still be found.
    sqlx::query!(
        "INSERT INTO message_labels (mailbox_id, message_id, label_id)
         SELECT c.mailbox_id, c.message_id, inbox.id
         FROM message_labels c
         JOIN labels inbox ON inbox.mailbox_id = c.mailbox_id AND inbox.role = 'inbox'
         WHERE c.mailbox_id = $1 AND c.label_id = $2
           AND NOT EXISTS (SELECT 1 FROM message_labels o
                           WHERE o.mailbox_id = c.mailbox_id AND o.message_id = c.message_id
                             AND o.label_id <> $2)",
        mailbox_id,
        label_id
    )
    .execute(&mut **held)
    .await?;
    sqlx::query!(
        "UPDATE messages m SET version = $3 FROM message_labels c
         WHERE c.mailbox_id = $1 AND c.label_id = $2
           AND m.mailbox_id = c.mailbox_id AND m.id = c.message_id",
        mailbox_id,
        label_id,
        version
    )
    .execute(&mut **held)
    .await?;
    // It comes off its Messages with it.
    sqlx::query!(
        "DELETE FROM labels WHERE mailbox_id = $1 AND id = $2",
        mailbox_id,
        label_id
    )
    .execute(&mut **held)
    .await?;
    sqlx::query!(
        "INSERT INTO deletion_markers (mailbox_id, kind, id, version) VALUES ($1, 'label', $2, $3)",
        mailbox_id,
        label_id,
        version
    )
    .execute(&mut **held)
    .await?;
    Ok(Ok(()))
}

/// Adds and removes Labels. A Message or Label that is gone is passed over, and a Message that
/// carries them so already is left alone. When that is all of them, the Mailbox keeps its version.
/// A Message left with no Label goes to the Inbox, whatever took the last one off. One that gains
/// Junk leaves its Thread for one of its own, and one that loses it is threaded as if it had just
/// arrived. One in `drafts` that the change isn't meant for any more is passed over too, and so is
/// one with a Delivery: that says it was sent, as it does to a save.
async fn change_labels(
    held: &mut HeldMailbox,
    message_ids: &[Uuid],
    add: &[Uuid],
    remove: &[Uuid],
    drafts: &BTreeMap<Uuid, String>,
) -> sqlx::Result<()> {
    let mailbox_id = held.mailbox_id();
    let known = sqlx::query!(
        "SELECT id, role FROM labels
         WHERE mailbox_id = $1
           AND (id = ANY($2) OR id = ANY($3) OR role IN ('inbox', 'drafts', 'sent'))",
        mailbox_id,
        add,
        remove
    )
    .fetch_all(&mut **held)
    .await?;
    let with_role = |role| {
        let mut known = known.iter();
        known
            .find(|l| l.role.as_deref() == Some(role))
            .map(|l| l.id)
    };
    let (inbox, junk) = (with_role("inbox"), with_role("junk"));
    let (drafts_label, sent) = (with_role("drafts"), with_role("sent"));
    let known = known.iter().map(|label| label.id);
    let add: Vec<Uuid> = known.filter(|label| add.contains(label)).collect();
    let named: Vec<Uuid> = drafts.keys().copied().collect();
    let messages = sqlx::query!(
        r#"SELECT m.id, m.raw_hash,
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
    let mut changing = Vec::new();
    // A Message and a Label it gains, at the same place in each.
    let (mut gaining, mut gained) = (Vec::new(), Vec::new());
    // Those that go into Junk or come out of it, which are all named by the one change.
    let mut threading = Vec::new();
    let mut to_junk = false;
    for message in messages {
        let is_for = |meant: &String| {
            let raw = storage::hex(&message.raw_hash);
            is_meant_for(meant, &raw, &message.labels, drafts_label, sent)
        };
        if message.is_sent || !drafts.get(&message.id).is_none_or(is_for) {
            continue;
        }
        let mut labels = message.labels.clone();
        change_labels_of(&mut labels, &add, remove, inbox);
        if labels == message.labels {
            continue;
        }
        changing.push(message.id);
        for label in &labels {
            if !message.labels.contains(label) || remove.contains(label) {
                gaining.push(message.id);
                gained.push(*label);
            }
        }
        let is_junk = |labels: &[Uuid]| junk.is_some_and(|junk| labels.contains(&junk));
        if is_junk(&labels) != is_junk(&message.labels) {
            threading.push(message.id);
            to_junk = is_junk(&labels);
        }
    }
    if changing.is_empty() {
        return Ok(());
    }
    let version = held.take_version().await?;
    sqlx::query!(
        "DELETE FROM message_labels
         WHERE mailbox_id = $1 AND message_id = ANY($2) AND label_id = ANY($3)",
        mailbox_id,
        &changing,
        remove
    )
    .execute(&mut **held)
    .await?;
    sqlx::query!(
        "INSERT INTO message_labels (mailbox_id, message_id, label_id)
         SELECT $1, message_id, label_id
         FROM unnest($2::uuid[], $3::uuid[]) AS gains (message_id, label_id)",
        mailbox_id,
        &gaining,
        &gained
    )
    .execute(&mut **held)
    .await?;
    sqlx::query!(
        "UPDATE messages SET version = $3 WHERE mailbox_id = $1 AND id = ANY($2)",
        mailbox_id,
        &changing,
        version
    )
    .execute(&mut **held)
    .await?;
    if threading.is_empty() {
        return Ok(());
    }
    ingest::thread_again(held, &threading, to_junk).await
}

/// Sets and clears Flags. A Message that is gone, or has them so already, is
/// left alone, and when that is all of them, the Mailbox keeps its version.
async fn change_flags(
    held: &mut HeldMailbox,
    message_ids: &[Uuid],
    add: &[Flag],
    remove: &[Flag],
) -> sqlx::Result<()> {
    let to = |flag| match (add.contains(&flag), remove.contains(&flag)) {
        (_, true) => Some(false),
        (true, false) => Some(true),
        (false, false) => None,
    };
    let (read, starred, answered) = (to(Flag::Read), to(Flag::Starred), to(Flag::Answered));
    let mailbox_id = held.mailbox_id();
    let changing = sqlx::query_scalar!(
        "SELECT id FROM messages
         WHERE mailbox_id = $1 AND id = ANY($2) AND (read <> $3 OR starred <> $4 OR answered <> $5)",
        mailbox_id,
        message_ids,
        read,
        starred,
        answered
    )
    .fetch_all(&mut **held)
    .await?;
    if changing.is_empty() {
        return Ok(());
    }
    let version = held.take_version().await?;
    sqlx::query!(
        "UPDATE messages SET read = coalesce($3, read), starred = coalesce($4, starred),
                             answered = coalesce($5, answered), version = $6
         WHERE mailbox_id = $1 AND id = ANY($2)",
        mailbox_id,
        &changing,
        read,
        starred,
        answered,
        version
    )
    .execute(&mut **held)
    .await?;
    Ok(())
}

/// Forgets results older than any Action an outbox can still send.
pub async fn forget_old(db: &PgPool) -> sqlx::Result<()> {
    sqlx::query!(
        "DELETE FROM action_results WHERE created_at < now() - make_interval(days => $1)",
        i32::from(ACTION_DAYS)
    )
    .execute(db)
    .await?;
    Ok(())
}
