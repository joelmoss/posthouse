//! Migrating the database (docs/adr/0020). The local stack's one database is
//! shared by every workroom, so it may hold a migration another branch
//! applied, which only the local stack lets pass.

mod common;

use common::mail::*;
use common::*;
use posthouse_server::db;
use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

/// Records a migration this code doesn't have, as another branch's would be.
async fn applied_elsewhere(db: &PgPool) {
    sqlx::query(
        "INSERT INTO _sqlx_migrations (version, description, success, checksum, execution_time)
         VALUES (20991231000000, 'another branch', true, '\\x00', 0)",
    )
    .execute(db)
    .await
    .unwrap();
}

#[sqlx::test(migrator = "posthouse_server::db::MIGRATOR")]
async fn a_migration_applied_by_another_branch_stops_migrate(db: PgPool) {
    applied_elsewhere(&db).await;

    assert!(db::migrate(&db, false).await.is_err());
}

#[sqlx::test(migrator = "posthouse_server::db::MIGRATOR")]
async fn the_local_stack_migrates_past_another_branchs_migration(db: PgPool) {
    applied_elsewhere(&db).await;

    db::migrate(&db, true).await.unwrap();
}

/// Runs every migration older than this one.
async fn migrate_to_before(db: &PgPool, migration: i64) {
    let before = db::MIGRATOR
        .iter()
        .map(|migration| migration.version)
        .filter(|version| *version < migration)
        .max()
        .unwrap();
    db::MIGRATOR.run_to(before, db).await.unwrap();
}

/// The migration that gave Domains their Required addresses (docs/adr/0021).
const REQUIRED_ADDRESSES: i64 = 20261204233500;

#[sqlx::test(migrations = false)]
async fn domains_verified_before_required_addresses_get_them(db: PgPool) {
    migrate_to_before(&db, REQUIRED_ADDRESSES).await;
    let mut conn = db.acquire().await.unwrap();
    // A Domain past Verified and an Unverified one, in a Workspace with a
    // Mailbox.
    sqlx::raw_sql(
        "SET posthouse.actor = 'operator: migration test';
         WITH w AS (INSERT INTO workspaces (name) VALUES ('Moss household') RETURNING id),
              m AS (INSERT INTO mailboxes (workspace_id) SELECT id FROM w)
         INSERT INTO domains (workspace_id, name, stage, dbl_clean_at)
         SELECT id, 'example.com', 'receiving', now() FROM w
         UNION ALL SELECT id, 'example.org', 'unverified', NULL FROM w",
    )
    .execute(&mut *conn)
    .await
    .unwrap();
    drop(conn);

    db::MIGRATOR.run(&db).await.unwrap();

    let required: Vec<String> = sqlx::query_scalar(
        "SELECT a.local_part || '@' || d.name FROM addresses a
         JOIN domains d ON d.id = a.domain_id WHERE a.required ORDER BY 1",
    )
    .fetch_all(&db)
    .await
    .unwrap();
    assert_eq!(required, ["abuse@example.com", "postmaster@example.com"]);
}

/// The migration that gave Mailboxes the Archive label (docs/adr/0025).
const ARCHIVE_LABEL: i64 = 20261225093235;

/// The Devices of each hear of it as of any change, and mail a person labelled Archive themselves
/// is still under their Label.
#[sqlx::test(migrations = false)]
async fn mailboxes_made_before_archive_get_it_and_a_persons_own_is_renamed(db: PgPool) {
    migrate_to_before(&db, ARCHIVE_LABEL).await;
    let (app, joel, token) = signed_in_user(&db).await;
    let plain = own_mailbox(&db, joel).await;
    let inbox = label(&db, plain, "Inbox", Some("inbox")).await;
    let named = own_mailbox(&db, joel).await;
    let own = label(&db, named, "ARCHIVE", None).await;
    let taken = label(&db, named, "Archive 2", None).await;
    let theirs = message(&db, named, "Lunch", "2026-12-01T08:00:00Z", &[own]).await;
    let synced = [version(&db, plain).await, version(&db, named).await];

    db::MIGRATOR.run(&db).await.unwrap();

    let changes = async |mailbox: Uuid, since: i64| {
        let path = format!("/v1/mailboxes/{mailbox}/changes?since={since}");
        let page = get_signed_in(&app, &path, &token).await.body;
        assert_eq!(page["version"], since + 1, "{page}");
        let mut labels: Vec<_> = page["labels"].as_array().unwrap().clone();
        labels.sort_by_key(|label| label["name"].to_string());
        (labels, page["messages"].clone())
    };
    let (labels, _) = changes(plain, synced[0]).await;
    assert_eq!(labels.len(), 1);
    assert_eq!(labels[0]["name"], "Archive");
    assert_eq!(labels[0]["role"], "archive");
    assert_ne!(labels[0]["id"], json!(inbox));

    let (labels, messages) = changes(named, synced[1]).await;
    assert_eq!(labels.len(), 2);
    assert_eq!(labels[0]["id"], json!(own));
    assert_eq!(labels[0]["name"], "ARCHIVE 3");
    assert_eq!(labels[0]["role"], json!(null));
    assert_eq!(labels[1]["name"], "Archive");
    assert_eq!(labels[1]["role"], "archive");
    // The Message is as it was, so it needn't be sent again.
    assert_eq!(messages, json!([]));
    let carried: Vec<(Uuid, Uuid)> =
        sqlx::query_as("SELECT message_id, label_id FROM message_labels")
            .fetch_all(&db)
            .await
            .unwrap();
    assert_eq!(carried, [(theirs, own)]);
    let kept: String = sqlx::query_scalar("SELECT name FROM labels WHERE id = $1")
        .bind(taken)
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(kept, "Archive 2");
}
