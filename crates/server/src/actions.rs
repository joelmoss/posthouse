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

use axum::Json;
use axum::extract::{Path, State};
use posthouse_protocol::{
    ACTION_DAYS, Action, ActionOutcome, ActionResult, ActionResults, Actions, Change, Flag,
    MAX_ACTION_MESSAGES, MAX_ACTIONS,
};
use sqlx::PgPool;
use sqlx::types::Json as Jsonb;
use uuid::Uuid;

use crate::audit::Actor;
use crate::auth::guard::SignedIn;
use crate::history;
use crate::ingest;
use crate::mailbox::HeldMailbox;
use crate::problem::{ApiJson, Problem};
use crate::state::AppState;
use crate::sync;

/// Applies a batch, in order. When one fails for a reason of the server's own,
/// the ones before it stay applied, and the Device sends the batch again.
pub async fn apply_all(
    State(state): State<AppState>,
    signed_in: SignedIn,
    Path(mailbox_id): Path<String>,
    ApiJson(Actions { history, actions }): ApiJson<Actions>,
) -> Result<Json<ActionResults>, Problem> {
    let mut conn = state.db.acquire().await?;
    let mailbox = sync::open(&mut conn, &signed_in, &mailbox_id).await?;
    // Here as well as with each Action: this begins the history of a database just restored, which
    // must not happen while a Mailbox is held.
    if history != history::current(&mut conn, &state.db).await? {
        return Err(Problem::restored());
    }
    drop(conn);
    if actions.len() > MAX_ACTIONS {
        return Err(Problem::bad_request());
    }
    let actor = Actor::device(signed_in.user_id, signed_in.device_id);
    let mut results = Vec::with_capacity(actions.len());
    for action in &actions {
        results.push(apply(&state.db, mailbox.id, history, &actor, action).await?);
    }
    Ok(Json(ActionResults { results }))
}

async fn apply(
    db: &PgPool,
    mailbox_id: Uuid,
    history: Uuid,
    actor: &Actor,
    action: &Action,
) -> Result<ActionResult, Problem> {
    let mut held = HeldMailbox::begin(db, mailbox_id, actor)
        .await?
        .ok_or_else(Problem::not_found)?;
    // The database may have been restored since the batch began.
    if history::find(&mut held).await? != Some(history) {
        return Err(Problem::restored());
    }
    let id = action.id;
    let seen = sqlx::query_scalar!(
        r#"SELECT result AS "result: Jsonb<ActionResult>" FROM action_results
           WHERE mailbox_id = $1 AND id = $2"#,
        mailbox_id,
        id
    )
    .fetch_optional(&mut *held)
    .await?;
    if let Some(Jsonb(original)) = seen {
        let original = Box::new(original);
        return Ok(ActionResult {
            id,
            outcome: ActionOutcome::Duplicate { original },
        });
    }
    let outcome = match change(&mut held, &action.change).await? {
        Ok(()) => ActionOutcome::Applied {
            version: held.version(),
        },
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
    Ok(result)
}

/// Makes the change, or says why it can't be made. A rejection comes before
/// anything is written, since its result is committed all the same.
async fn change(held: &mut HeldMailbox, change: &Change) -> sqlx::Result<Result<(), Problem>> {
    let (Change::ChangeLabels { message_ids, .. } | Change::ChangeFlags { message_ids, .. }) =
        change;
    if message_ids.len() > MAX_ACTION_MESSAGES {
        return Ok(Err(Problem::too_many_messages()));
    }
    match change {
        Change::ChangeLabels { add, remove, .. } => {
            change_labels(held, message_ids, add, remove).await?;
        }
        Change::ChangeFlags { add, remove, .. } => {
            change_flags(held, message_ids, add, remove).await?;
        }
    }
    Ok(Ok(()))
}

/// Adds and removes Labels. A Message or Label that is gone is passed over, and a Message that
/// carries them so already is left alone. When that is all of them, the Mailbox keeps its version.
/// When every Label to add is gone, none is removed either, or an archive could take Inbox off and
/// leave the Message in no View. A Message that gains Junk leaves its Thread for one of its own, and
/// one that loses it is threaded as if it had just arrived.
async fn change_labels(
    held: &mut HeldMailbox,
    message_ids: &[Uuid],
    add: &[Uuid],
    remove: &[Uuid],
) -> sqlx::Result<()> {
    let mailbox_id = held.mailbox_id();
    let known = sqlx::query!(
        r#"SELECT id, role IS NOT DISTINCT FROM 'junk' AS "junk!" FROM labels
           WHERE mailbox_id = $1 AND (id = ANY($2) OR id = ANY($3))"#,
        mailbox_id,
        add,
        remove
    )
    .fetch_all(&mut **held)
    .await?;
    let junk = known.iter().find(|label| label.junk).map(|label| label.id);
    let known: Vec<Uuid> = known
        .iter()
        .map(|label| label.id)
        .filter(|label| add.contains(label))
        .collect();
    if known.is_empty() && !add.is_empty() {
        return Ok(());
    }
    let mut add = known;
    add.retain(|label| !remove.contains(label));
    let messages = sqlx::query!(
        r#"SELECT m.id, coalesce($5 = ANY(carried.ids), false) AS "junk!" FROM messages m
           CROSS JOIN LATERAL (
               SELECT coalesce(array_agg(label_id), '{}') AS ids FROM message_labels
               WHERE mailbox_id = m.mailbox_id AND message_id = m.id
           ) AS carried
           WHERE m.mailbox_id = $1 AND m.id = ANY($2)
             AND (carried.ids && $4 OR NOT carried.ids @> $3)"#,
        mailbox_id,
        message_ids,
        &add,
        remove,
        junk
    )
    .fetch_all(&mut **held)
    .await?;
    if messages.is_empty() {
        return Ok(());
    }
    let changing: Vec<Uuid> = messages.iter().map(|message| message.id).collect();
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
         FROM unnest($2::uuid[]) AS message_id CROSS JOIN unnest($3::uuid[]) AS label_id
         ON CONFLICT DO NOTHING",
        mailbox_id,
        &changing,
        &add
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
    let Some(junk) = junk else {
        return Ok(());
    };
    // It is either among those to add or those to remove, since one in both is only removed.
    let to_junk = add.contains(&junk);
    let threading: Vec<Uuid> = messages
        .iter()
        .filter(|message| message.junk != to_junk)
        .map(|message| message.id)
        .collect();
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
