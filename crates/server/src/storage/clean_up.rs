//! Removing the stored raw messages that nothing needs (docs/deleted-mail.md).
//!
//! A raw message is needed while a Message anywhere in its Workspace names it, or a Delivery that
//! is waiting, handing over or uncertain does. The view `needed_raw` is that rule, and
//! `missing-raw` goes by it too ([`super::Storage::missing`]). It is also kept for 24 hours after
//! an `uploads` row's `held_at`. That doesn't say it must be there: the row is written first. A
//! Delivery's reports don't count: each is a Message of its own, and the rows that stay once that
//! is deleted only stop it being filed again.
//!
//! The job goes by the `uploads` rows alone and never lists the bucket, so it removes only what it
//! knows by its hash. It relies on two rules that every other part of the server keeps:
//!
//! - **Whoever will name a raw message holds it first,** with [`hold`]: before it looks whether the
//!   object is there, and so before it skips writing it. [`super::Storage::store`] and
//!   `uploads::load` do. What they hold it for must be committed within the 24 hours.
//! - **Whoever stops naming one notes it,** with an `uploads` row as of now, in the transaction
//!   that stops. That needs no hold: the job sees either the Message or the new row.
//!
//! **One lock closes the races.** Each object has a Postgres advisory lock. A hold shares it, and
//! the job has it alone from before it checks until the object is gone. So a hold comes before the
//! check, which then finds it, or after the delete, and then the object is seen to be missing and
//! is written again.
//!
//! **The order they are taken in** is the object's lock, the Mailbox's row, then its `uploads` row.
//! What holds a Mailbox already never takes the object's lock. The job never takes a Mailbox, and
//! never waits: it passes over an object whose lock is taken, and any `uploads` row that is locked.
//! So nothing it holds can be part of a deadlock, and a Mailbox is never held for its sake.
//!
//! **The lock can be lost** before the delete ends, when the job's connection fails or the server
//! stops, and a delete with no answer may still land. The row in `raw_removals`, committed first,
//! stands in for the lock then: for 5 minutes a hold is refused, and what asked for it tries again
//! later. That is why the delete is sent only once: a try that failed could land after the next one
//! had succeeded, and the record of it had gone.
//!
//! `infra/recovery/paste-message.sql` names a raw message by hand, and keeps to all of this. So the
//! lock and those 5 minutes are the database's functions `raw_lock` and `may_still_land`.

use sqlx::{ConnectOptions, Connection, PgConnection, PgPool};
use std::time::Duration;
use tokio::time::Instant;
use uuid::Uuid;

use super::{Hash, Storage};
use crate::history;
use crate::jobs::{self, Kinds, NewJob};
use crate::uploads;

/// The job that removes them, queued by the hourly clean-up.
pub const JOB: &str = "raw-clean-up";
/// How many raw messages one job looks at before it queues the next.
const BATCH: i64 = 100;
/// How long one job goes on for, well within a job's time limit even if the last delete is slow.
const RUN_FOR: Duration = Duration::from_secs(3 * 60);
/// How long one delete may take.
const DELETE_LIMIT: Duration = Duration::from_secs(30);
/// How long a raw message is needed after it was last held.
const HELD_HOURS: i32 = 24;
/// How long after a restore nothing is removed, as long as the bucket hides what is deleted.
const RESTORED_DAYS: i32 = 15;

/// Keeps a raw message for 24 hours from now, stored already or about to be, so that a Message or a
/// Delivery of the Mailbox may name it. Returns false if the Mailbox is gone. Waits while the
/// object is being removed, so it must not be called with a Mailbox held.
pub(crate) async fn hold(
    db: &PgPool,
    workspace_id: Uuid,
    mailbox_id: Uuid,
    hash: &Hash,
) -> sqlx::Result<bool> {
    let mut tx = db.begin().await?;
    sqlx::query!(
        "SELECT pg_advisory_xact_lock_shared(raw_lock($1, $2))",
        workspace_id,
        &hash[..]
    )
    .execute(&mut *tx)
    .await?;
    // Before the `uploads` row, which a save takes with its Mailbox held. Adding that row would
    // take the Mailbox's after it, for its foreign key, and the two would wait for each other.
    let mailbox = sqlx::query!(
        "SELECT id FROM mailboxes WHERE id = $1 FOR KEY SHARE",
        mailbox_id
    )
    .fetch_optional(&mut *tx)
    .await?;
    if mailbox.is_none() {
        return Ok(false);
    }
    let unsure = sqlx::query_scalar!(
        r#"SELECT EXISTS (
               SELECT 1 FROM raw_removals
               WHERE workspace_id = $1 AND raw_hash = $2
                 AND may_still_land(began_at)
           ) AS "unsure!""#,
        workspace_id,
        &hash[..]
    )
    .fetch_one(&mut *tx)
    .await?;
    if unsure {
        return Err(sqlx::Error::Io(std::io::Error::other(
            "a raw message's removal stopped part-way: it can be stored again in 5 minutes",
        )));
    }
    uploads::note(&mut *tx, mailbox_id, hash).await?;
    tx.commit().await?;
    Ok(true)
}

/// The `raw-clean-up` job, added to `kinds`. It writes on a connection of its own, since what it
/// records before a delete must stay if the job then fails.
pub fn kinds(kinds: Kinds, db: &PgPool, storage: &Storage) -> Kinds {
    let (db, storage) = (db.clone(), storage.clone());
    kinds.add(JOB, move |conn, _job| {
        let (db, storage) = (db.clone(), storage.clone());
        Box::pin(async move { run(conn, &db, &storage).await })
    })
}

/// Queues the job if there is anything for it to look at.
pub(crate) async fn queue(db: &PgPool) -> sqlx::Result<()> {
    let mut conn = db.acquire().await?;
    if !due(&mut conn, &[], 1).await?.is_empty() {
        jobs::queue(&mut conn, next()).await?;
    }
    Ok(())
}

fn next() -> NewJob {
    NewJob::new(JOB).key(JOB)
}

/// A raw message to look at.
struct Due {
    workspace_id: Uuid,
    raw_hash: Vec<u8>,
}

/// Raw messages last held over 24 hours ago, or whose removal stopped part-way, the oldest first.
/// Without its Workspace's key an object can't be found, so none of those, nor of the Workspaces
/// `except`.
async fn due(conn: &mut PgConnection, except: &[Uuid], limit: i64) -> sqlx::Result<Vec<Due>> {
    sqlx::query_as!(
        Due,
        r#"(SELECT b.workspace_id AS "workspace_id!", u.raw_hash AS "raw_hash!"
            FROM uploads u
            JOIN mailboxes b ON b.id = u.mailbox_id
            JOIN workspace_keys k ON k.workspace_id = b.workspace_id
            WHERE u.held_at < now() - make_interval(hours => $1)
              AND b.workspace_id <> ALL ($2)
            ORDER BY u.held_at LIMIT $3)
           UNION
           (SELECT r.workspace_id, r.raw_hash
            FROM raw_removals r
            JOIN workspace_keys k ON k.workspace_id = r.workspace_id
            WHERE NOT may_still_land(r.began_at) AND r.workspace_id <> ALL ($2)
            ORDER BY r.began_at LIMIT $3)"#,
        HELD_HOURS,
        except,
        limit
    )
    .fetch_all(conn)
    .await
}

/// Removes a batch, and queues the next while there is progress to be made. One that fails holds up
/// no other: the job fails only once nothing else is left to do. It logs how many it removed, and
/// neither its logs nor its errors say anything of which.
async fn run(conn: &mut PgConnection, db: &PgPool, storage: &Storage) -> Result<(), jobs::Error> {
    // Not from the pool, so that if this stops anywhere the connection closes, and the lock goes.
    // Nor would it do to wait for one of the pool's with the job's own held.
    let mut own = db.connect_options().connect().await?;
    if restored_lately(&mut own).await? {
        tracing::info!("the database was restored lately: no stored messages are removed yet");
        return Ok(());
    }
    let started = Instant::now();
    let (mut removed, mut looked_at) = (0, 0);
    let mut failed: Option<jobs::Error> = None;
    // The Workspaces whose keys can't be read. What is due of theirs stays due, so they are left
    // out of the next look, or it would never get past them.
    let mut unreadable = Vec::new();
    'looking: loop {
        let known = unreadable.len();
        for raw in due(conn, &unreadable, BATCH).await? {
            if started.elapsed() > RUN_FOR {
                break 'looking;
            }
            if unreadable.contains(&raw.workspace_id) {
                continue;
            }
            match look_at(&mut own, storage, &raw).await {
                Ok(Looked::Removed) => {
                    removed += 1;
                    looked_at += 1;
                }
                Ok(Looked::Kept) => looked_at += 1,
                Ok(Looked::PassedOver) => {}
                Ok(Looked::Unreadable) => {
                    unreadable.push(raw.workspace_id);
                    failed.get_or_insert_with(|| "a Workspace's key can't be read".into());
                }
                Err(error) => {
                    failed.get_or_insert(error);
                }
            }
        }
        if unreadable.len() == known {
            break;
        }
    }
    drop(own);
    if removed > 0 {
        tracing::info!(removed, "removed stored messages that nothing needs");
    }
    match failed {
        Some(error) if looked_at == 0 => return Err(error),
        Some(error) => tracing::warn!(%error, "some stored messages couldn't be removed"),
        None => {}
    }
    if looked_at > 0 {
        jobs::queue(conn, next()).await?;
    }
    Ok(())
}

/// Whether the database was restored less than 15 days ago. It may lack the Messages that name what
/// it holds, which a later restore could still bring back, or be a copy beside the live one.
async fn restored_lately(conn: &mut PgConnection) -> sqlx::Result<bool> {
    let history = history::current(conn).await?;
    sqlx::query_scalar!(
        r#"SELECT began_at > now() - make_interval(days => $2)
                  AND EXISTS (SELECT 1 FROM histories WHERE id <> $1) AS "lately!"
           FROM histories WHERE id = $1"#,
        history,
        RESTORED_DAYS
    )
    .fetch_one(conn)
    .await
}

/// What came of looking at a raw message.
enum Looked {
    Removed,
    /// Something needs it, and it won't be looked at again until something changes or a day passes.
    Kept,
    /// Someone else has it, or has dealt with it.
    PassedOver,
    /// Its Workspace's key can't be read, so its object can't be found.
    Unreadable,
}

/// Removes the raw message if nothing needs it, with its lock held throughout.
async fn look_at(
    conn: &mut PgConnection,
    storage: &Storage,
    raw: &Due,
) -> Result<Looked, jobs::Error> {
    let locked = sqlx::query_scalar!(
        r#"SELECT pg_try_advisory_lock(raw_lock($1, $2)) AS "locked!""#,
        raw.workspace_id,
        raw.raw_hash
    )
    .fetch_one(&mut *conn)
    .await?;
    if !locked {
        return Ok(Looked::PassedOver);
    }
    let looked = remove_unneeded(conn, storage, raw).await;
    sqlx::query!(
        "SELECT pg_advisory_unlock(raw_lock($1, $2))",
        raw.workspace_id,
        raw.raw_hash
    )
    .fetch_one(conn)
    .await?;
    looked
}

async fn remove_unneeded(
    conn: &mut PgConnection,
    storage: &Storage,
    Due {
        workspace_id,
        raw_hash,
    }: &Due,
) -> Result<Looked, jobs::Error> {
    let hash = Hash::try_from(&raw_hash[..])?;
    let Ok(key) = storage.key(conn, *workspace_id).await else {
        return Ok(Looked::Unreadable);
    };
    let Some(key) = key else {
        // Its Workspace is being deleted, and `raw-delete` removes its objects.
        return Ok(Looked::PassedOver);
    };
    let began = Instant::now();
    let mut tx = conn.begin().await?;
    let found = sqlx::query!(
        r#"SELECT EXISTS (SELECT 1 FROM needed_raw
                          WHERE workspace_id = $1 AND raw_hash = $2 AND needed_by = 'message')
                      AS "named!",
                  EXISTS (SELECT 1 FROM needed_raw
                          WHERE workspace_id = $1 AND raw_hash = $2) AS "needed!",
                  EXISTS (SELECT 1 FROM uploads u JOIN mailboxes b ON b.id = u.mailbox_id
                          WHERE b.workspace_id = $1 AND u.raw_hash = $2
                            AND u.held_at >= now() - make_interval(hours => $3)) AS "held!",
                  EXISTS (SELECT 1 FROM raw_removals
                          WHERE workspace_id = $1 AND raw_hash = $2 AND may_still_land(began_at))
                      AS "unsure!""#,
        workspace_id,
        raw_hash,
        HELD_HOURS
    )
    .fetch_one(&mut *tx)
    .await?;
    if found.unsure {
        // Another worker's delete failed since this one read what is due. Its record must stay.
        return Ok(Looked::PassedOver);
    }
    if found.needed && !found.named && !found.held {
        // Only a Delivery needs it, and nothing notes when that is done with it, so it is looked
        // at again tomorrow.
        let again = sqlx::query!(
            "UPDATE uploads SET held_at = now()
             WHERE raw_hash = $2 AND mailbox_id IN (
                 SELECT u.mailbox_id FROM uploads u JOIN mailboxes b ON b.id = u.mailbox_id
                 WHERE b.workspace_id = $1 AND u.raw_hash = $2
                 FOR UPDATE OF u SKIP LOCKED)",
            workspace_id,
            raw_hash
        )
        .execute(&mut *tx)
        .await?
        .rows_affected();
        let stopped = forget_removal(&mut tx, *workspace_id, raw_hash).await?;
        tx.commit().await?;
        return Ok(kept(again + stopped));
    }
    let old = sqlx::query!(
        "DELETE FROM uploads
         WHERE raw_hash = $2 AND mailbox_id IN (
             SELECT u.mailbox_id FROM uploads u JOIN mailboxes b ON b.id = u.mailbox_id
             WHERE b.workspace_id = $1 AND u.raw_hash = $2
               AND u.held_at < now() - make_interval(hours => $3)
             FOR UPDATE OF u SKIP LOCKED)",
        workspace_id,
        raw_hash,
        HELD_HOURS
    )
    .execute(&mut *tx)
    .await?
    .rows_affected();
    let stopped = forget_removal(&mut tx, *workspace_id, raw_hash).await?;
    if found.needed || found.held {
        tx.commit().await?;
        return Ok(kept(old + stopped));
    }
    if old + stopped == 0 {
        // Another worker has removed it since this one read what is due.
        return Ok(Looked::PassedOver);
    }
    sqlx::query!(
        "INSERT INTO raw_removals (workspace_id, raw_hash) VALUES ($1, $2)",
        workspace_id,
        raw_hash
    )
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;

    let name = key.object_name(&hash);
    tokio::time::timeout_at(began + DELETE_LIMIT, storage.blobs.delete_once(&name))
        .await
        .map_err(|_| "deleting a stored message took too long")?
        // The storage's own words may quote the name, which holds the Workspace's ID.
        .map_err(|error| error.to_string().replace(&name, "(a stored message)"))?;
    forget_removal(conn, *workspace_id, raw_hash).await?;
    Ok(Looked::Removed)
}

/// Whether anything changed says whether looking again at once could get any further.
fn kept(changed: u64) -> Looked {
    if changed > 0 {
        Looked::Kept
    } else {
        Looked::PassedOver
    }
}

/// Deletes the record of a removal that has ended, or is to begin again or isn't wanted any more.
/// Returns how many there were.
async fn forget_removal(
    conn: &mut PgConnection,
    workspace_id: Uuid,
    raw_hash: &[u8],
) -> sqlx::Result<u64> {
    let forgotten = sqlx::query!(
        "DELETE FROM raw_removals WHERE workspace_id = $1 AND raw_hash = $2",
        workspace_id,
        raw_hash
    )
    .execute(conn)
    .await?;
    Ok(forgotten.rows_affected())
}
