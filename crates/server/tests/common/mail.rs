//! Mailbox data for the sync tests, written as the ingest worker and Actions
//! will: each change through a `MailboxWrite`, so it takes the next version.

use posthouse_server::audit::Actor;
use posthouse_server::mailbox::MailboxWrite;
use sqlx::PgPool;

use super::setup;
use uuid::Uuid;

pub async fn workspace(db: &PgPool, name: &str) -> Uuid {
    sqlx::query_scalar("INSERT INTO workspaces (name) VALUES ($1) RETURNING id")
        .bind(name)
        .fetch_one(&mut setup(db).await)
        .await
        .unwrap()
}

pub async fn member(db: &PgPool, workspace: Uuid, user: Uuid) {
    sqlx::query("INSERT INTO workspace_members (workspace_id, user_id) VALUES ($1, $2)")
        .bind(workspace)
        .bind(user)
        .execute(&mut setup(db).await)
        .await
        .unwrap();
}

pub async fn mailbox(db: &PgPool, workspace: Uuid) -> Uuid {
    sqlx::query_scalar("INSERT INTO mailboxes (workspace_id) VALUES ($1) RETURNING id")
        .bind(workspace)
        .fetch_one(&mut setup(db).await)
        .await
        .unwrap()
}

pub async fn give_access(db: &PgPool, workspace: Uuid, mailbox: Uuid, user: Uuid) {
    sqlx::query(
        "INSERT INTO mailbox_access (workspace_id, mailbox_id, user_id) VALUES ($1, $2, $3)",
    )
    .bind(workspace)
    .bind(mailbox)
    .bind(user)
    .execute(&mut setup(db).await)
    .await
    .unwrap();
}

/// Gives the Mailbox a primary Address, such as `joel@example.com`.
pub async fn primary_address(db: &PgPool, workspace: Uuid, mailbox: Uuid, address: &str) {
    let (local_part, domain) = address.split_once('@').unwrap();
    sqlx::query(
        "WITH domain AS (
             INSERT INTO domains (workspace_id, name) VALUES ($1, $3) RETURNING id
         )
         INSERT INTO addresses (workspace_id, domain_id, mailbox_id, local_part, is_primary)
         SELECT $1, id, $2, $4, true FROM domain",
    )
    .bind(workspace)
    .bind(mailbox)
    .bind(domain)
    .bind(local_part)
    .execute(&mut setup(db).await)
    .await
    .unwrap();
}

/// A User's Mailbox, which they are a member of the Workspace of and can open.
pub async fn own_mailbox(db: &PgPool, user: Uuid) -> Uuid {
    let workspace = workspace(db, "Moss household").await;
    member(db, workspace, user).await;
    let mailbox = mailbox(db, workspace).await;
    give_access(db, workspace, mailbox, user).await;
    mailbox
}

pub async fn begin(db: &PgPool, mailbox: Uuid) -> MailboxWrite {
    MailboxWrite::begin(db, mailbox, &Actor::Operator("test setup".into()))
        .await
        .unwrap()
        .unwrap()
}

pub async fn label(db: &PgPool, mailbox: Uuid, name: &str, role: Option<&str>) -> Uuid {
    let mut write = begin(db, mailbox).await;
    let id = sqlx::query_scalar(
        "INSERT INTO labels (mailbox_id, version, name, role) VALUES ($1, $2, $3, $4) RETURNING id",
    )
    .bind(mailbox)
    .bind(write.version())
    .bind(name)
    .bind(role)
    .fetch_one(&mut *write)
    .await
    .unwrap();
    write.commit().await.unwrap();
    id
}

pub async fn rename_label(db: &PgPool, mailbox: Uuid, label: Uuid, name: &str) {
    let mut write = begin(db, mailbox).await;
    sqlx::query("UPDATE labels SET name = $3, version = $4 WHERE mailbox_id = $1 AND id = $2")
        .bind(mailbox)
        .bind(label)
        .bind(name)
        .bind(write.version())
        .execute(&mut *write)
        .await
        .unwrap();
    write.commit().await.unwrap();
}

/// A Message in a Thread of its own, received at `received_at` (RFC 3339).
pub async fn message(
    db: &PgPool,
    mailbox: Uuid,
    subject: &str,
    received_at: &str,
    labels: &[Uuid],
) -> Uuid {
    let mut write = begin(db, mailbox).await;
    let id = sqlx::query_scalar(
        "WITH thread AS (
             INSERT INTO threads (mailbox_id, subject_key) VALUES ($1, lower($3)) RETURNING id
         )
         INSERT INTO messages (mailbox_id, thread_id, version, raw_hash, size, received_at,
                               subject, from_addresses, to_addresses, snippet)
         SELECT $1, thread.id, $2, sha256(convert_to(gen_random_uuid()::text, 'UTF8')), 1000,
                $4::timestamptz, $3,
                '[{\"name\": \"Ada Lovelace\", \"address\": \"ada@example.org\"}]',
                '[{\"name\": null, \"address\": \"joel@example.com\"}]',
                'Are we still on?'
         FROM thread RETURNING id",
    )
    .bind(mailbox)
    .bind(write.version())
    .bind(subject)
    .bind(received_at)
    .fetch_one(&mut *write)
    .await
    .unwrap();
    for label in labels {
        sqlx::query(
            "INSERT INTO message_labels (mailbox_id, message_id, label_id) VALUES ($1, $2, $3)",
        )
        .bind(mailbox)
        .bind(id)
        .bind(label)
        .execute(&mut *write)
        .await
        .unwrap();
    }
    write.commit().await.unwrap();
    id
}

/// Gives the Message a Label, which gives the Message a new version.
pub async fn add_label(db: &PgPool, mailbox: Uuid, message: Uuid, label: Uuid) {
    let mut write = begin(db, mailbox).await;
    sqlx::query(
        "INSERT INTO message_labels (mailbox_id, message_id, label_id) VALUES ($1, $2, $3)",
    )
    .bind(mailbox)
    .bind(message)
    .bind(label)
    .execute(&mut *write)
    .await
    .unwrap();
    sqlx::query("UPDATE messages SET version = $3 WHERE mailbox_id = $1 AND id = $2")
        .bind(mailbox)
        .bind(message)
        .bind(write.version())
        .execute(&mut *write)
        .await
        .unwrap();
    write.commit().await.unwrap();
}

/// The history the database is in.
pub async fn history(db: &PgPool) -> Uuid {
    let mut conn = db.acquire().await.unwrap();
    posthouse_server::history::current(&mut conn).await.unwrap()
}

/// Leaves the database as a restore from a backup does: the history it was in
/// belongs to an earlier timeline than the one Postgres is now on. The server
/// finds out when it next starts, or needs to know the history.
pub async fn restore(db: &PgPool) {
    sqlx::query("UPDATE histories SET timeline = timeline - 1")
        .execute(db)
        .await
        .unwrap();
}

/// Marks the Message read, which gives it a new version.
pub async fn mark_read(db: &PgPool, mailbox: Uuid, message: Uuid) {
    let mut write = begin(db, mailbox).await;
    sqlx::query("UPDATE messages SET read = true, version = $3 WHERE mailbox_id = $1 AND id = $2")
        .bind(mailbox)
        .bind(message)
        .bind(write.version())
        .execute(&mut *write)
        .await
        .unwrap();
    write.commit().await.unwrap();
}

/// Deletes the Message, leaving a deletion marker.
pub async fn delete_message(db: &PgPool, mailbox: Uuid, message: Uuid) {
    let mut write = begin(db, mailbox).await;
    sqlx::query("DELETE FROM messages WHERE mailbox_id = $1 AND id = $2")
        .bind(mailbox)
        .bind(message)
        .execute(&mut *write)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO deletion_markers (mailbox_id, kind, id, version) VALUES ($1, 'message', $2, $3)",
    )
    .bind(mailbox)
    .bind(message)
    .bind(write.version())
    .execute(&mut *write)
    .await
    .unwrap();
    write.commit().await.unwrap();
}

/// The Mailbox's current version.
pub async fn version(db: &PgPool, mailbox: Uuid) -> i64 {
    sqlx::query_scalar("SELECT version FROM mailboxes WHERE id = $1")
        .bind(mailbox)
        .fetch_one(db)
        .await
        .unwrap()
}

/// `count` Messages in one write, one a minute from the start of 2026, each in
/// a Thread of its own.
pub async fn many_messages(db: &PgPool, mailbox: Uuid, count: i32) {
    let mut write = begin(db, mailbox).await;
    sqlx::query(
        "WITH n AS (SELECT generate_series(1, $3) AS i),
         thread AS (
             INSERT INTO threads (mailbox_id, subject_key)
             SELECT $1, 'message ' || i FROM n RETURNING id, subject_key
         )
         INSERT INTO messages (mailbox_id, thread_id, version, raw_hash, size, received_at, subject)
         SELECT $1, id, $2, sha256(convert_to(gen_random_uuid()::text, 'UTF8')), 1000,
                timestamptz '2026-01-01T00:00:00Z'
                    + split_part(subject_key, ' ', 2)::int * interval '1 minute',
                subject_key
         FROM thread",
    )
    .bind(mailbox)
    .bind(write.version())
    .bind(count)
    .execute(&mut *write)
    .await
    .unwrap();
    write.commit().await.unwrap();
}

/// `count` Labels, "label 1" onwards, made in one write.
pub async fn many_labels(db: &PgPool, mailbox: Uuid, count: i32) -> Vec<Uuid> {
    let mut write = begin(db, mailbox).await;
    let ids = sqlx::query_scalar(
        "INSERT INTO labels (mailbox_id, version, name)
         SELECT $1, $2, 'label ' || i FROM generate_series(1, $3) AS i
         RETURNING id",
    )
    .bind(mailbox)
    .bind(write.version())
    .bind(count)
    .fetch_all(&mut *write)
    .await
    .unwrap();
    write.commit().await.unwrap();
    ids
}

/// Waits until this many requests are waiting for a lock, and gives up after 20 seconds.
pub async fn until_blocked(db: &PgPool, requests: i64) {
    let began = std::time::Instant::now();
    let waiting = "SELECT count(*) FROM pg_stat_activity
                   WHERE datname = current_database() AND wait_event_type = 'Lock'";
    loop {
        let blocked: i64 = sqlx::query_scalar(waiting).fetch_one(db).await.unwrap();
        if blocked >= requests {
            return;
        }
        assert!(
            began.elapsed() < std::time::Duration::from_secs(20),
            "only {blocked} of {requests} requests came to wait for a lock"
        );
        tokio::task::yield_now().await;
    }
}
