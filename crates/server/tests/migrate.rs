//! Migrating the database (docs/adr/0020). The local stack's one database is
//! shared by every workroom, so it may hold a migration another branch
//! applied, which only the local stack lets pass.

mod common;

use common::mail::*;
use common::*;
use posthouse_server::{db, suppressed};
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

/// The Devices of each hear of it as of any change. A Label a person named Archive becomes it, on
/// the Messages they put it on.
#[sqlx::test(migrations = false)]
async fn mailboxes_made_before_archive_get_it_and_a_persons_own_becomes_it(db: PgPool) {
    migrate_to_before(&db, ARCHIVE_LABEL).await;
    let (app, joel, token) = signed_in_user(&db).await;
    let plain = own_mailbox(&db, joel).await;
    let inbox = label(&db, plain, "Inbox", Some("inbox")).await;
    let named = own_mailbox(&db, joel).await;
    let own = label(&db, named, "ARCHIVE", None).await;
    label(&db, named, "Archive/2024", None).await;
    let theirs = message(&db, named, "Lunch", "2026-12-01T08:00:00Z", &[own]).await;
    let synced = [version(&db, plain).await, version(&db, named).await];

    db::MIGRATOR.run(&db).await.unwrap();

    // The one Label each Mailbox's Devices hear of. No Message needs sending again.
    let new_label = async |mailbox: Uuid, since: i64| {
        let path = format!("/v1/mailboxes/{mailbox}/changes?since={since}");
        let page = get_signed_in(&app, &path, &token).await.body;
        assert_eq!(page["version"], since + 1, "{page}");
        assert_eq!(page["messages"], json!([]));
        assert_eq!(page["labels"].as_array().unwrap().len(), 1, "{page}");
        let label = page["labels"][0].clone();
        assert_eq!(label["name"], "Archive");
        assert_eq!(label["role"], "archive");
        label["id"].clone()
    };
    assert_ne!(new_label(plain, synced[0]).await, json!(inbox));
    assert_eq!(new_label(named, synced[1]).await, json!(own));
    let carried: Vec<(Uuid, Uuid)> =
        sqlx::query_as("SELECT message_id, label_id FROM message_labels")
            .fetch_all(&db)
            .await
            .unwrap();
    assert_eq!(carried, [(theirs, own)]);
}

/// The migration that made the list of Suppressed addresses.
const SUPPRESSED_ADDRESSES: i64 = 20261229083223;

/// Nothing kept of a report says which command was refused, so it can't say that an address doesn't
/// exist.
#[sqlx::test(migrations = false)]
async fn reports_filed_before_the_list_suppress_nothing(db: PgPool) {
    migrate_to_before(&db, SUPPRESSED_ADDRESSES).await;
    let workspace = workspace(&db, "Moss household").await;
    mailbox(&db, workspace).await;
    sqlx::query(
        "WITH d AS (
             INSERT INTO deliveries (workspace_id, mailbox_id, message_id, raw_hash, sender,
                                     recipients)
             SELECT workspace_id, id, uuidv7(), sha256('message'), 'joel@example.com',
                    ARRAY['ann@example.org']
             FROM mailboxes RETURNING id
         ), r AS (
             INSERT INTO delivery_reports (delivery_id, raw_hash, from_postfix)
             SELECT id, sha256('report'), true FROM d RETURNING delivery_id, raw_hash
         )
         INSERT INTO failed_recipients (delivery_id, raw_hash, recipient, status, reply_code)
         SELECT delivery_id, raw_hash, 'ann@example.org', '5.1.1', 550 FROM r",
    )
    .execute(&db)
    .await
    .unwrap();

    db::MIGRATOR.run(&db).await.unwrap();

    let listed = suppressed::list(&db, workspace).await.unwrap();
    assert_eq!(listed.len(), 0);
}

/// The migration that began to count what is sent in a day.
const DAILY_LIMITS: i64 = 20261229134609;

#[sqlx::test(migrations = false)]
async fn what_was_sent_earlier_today_counts_towards_the_daily_limit(db: PgPool) {
    migrate_to_before(&db, DAILY_LIMITS).await;
    common::stay_within_a_day(&db).await;
    let workspace = workspace(&db, "Moss household").await;
    mailbox(&db, workspace).await;
    sqlx::query(
        "INSERT INTO deliveries (workspace_id, mailbox_id, message_id, raw_hash, sender,
                                 recipients, created_at)
         SELECT workspace_id, id, uuidv7(), sha256('message'), 'joel@example.com',
                ARRAY['ann@example.org', 'bob@example.org'], sent_at
         FROM mailboxes, unnest(ARRAY[now(), now(), now() - interval '1 day']) AS sent_at",
    )
    .execute(&db)
    .await
    .unwrap();

    db::MIGRATOR.run(&db).await.unwrap();

    let counted: Vec<(Uuid, i64, bool)> = sqlx::query_as(
        "SELECT workspace_id, recipients, day = (now() AT TIME ZONE 'UTC')::date
         FROM daily_recipients",
    )
    .fetch_all(&db)
    .await
    .unwrap();
    assert_eq!(counted, [(workspace, 4, true)]);
}

/// The migration that let a Review be decided.
const DECIDED_REVIEWS: i64 = 20261229162219;

#[sqlx::test(migrations = false)]
async fn a_review_from_before_they_could_be_decided_is_open(db: PgPool) {
    migrate_to_before(&db, DECIDED_REVIEWS).await;
    sqlx::query(
        "WITH w AS (INSERT INTO workspaces (name) VALUES ('Moss household') RETURNING id),
              d AS (INSERT INTO domains (workspace_id, name) SELECT id, 'example.com' FROM w
                    RETURNING id, workspace_id)
         INSERT INTO domain_reviews (workspace_id, domain_id, reason)
         SELECT workspace_id, id, 'new_domain' FROM d",
    )
    .execute(&mut setup(&db).await)
    .await
    .unwrap();

    db::MIGRATOR.run(&db).await.unwrap();

    let held: Option<String> = sqlx::query_scalar("SELECT held_by_review(id) FROM domains")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(held.as_deref(), Some("in_review"));
}
