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

/// By the rule that a report is read by from now on, and once for each address, since the first.
#[sqlx::test(migrations = false)]
async fn addresses_reported_before_the_list_are_suppressed(db: PgPool) {
    migrate_to_before(&db, SUPPRESSED_ADDRESSES).await;
    let (joel, eve) = (
        workspace(&db, "Moss household").await,
        workspace(&db, "Elsewhere").await,
    );
    let mailboxes = [mailbox(&db, joel).await, mailbox(&db, eve).await];
    let reports = [
        // Whose, on which day, whether it is Postfix's, about whom, and why.
        (0, 2, true, "Ann@example.org", "5.1.1", Some(550_i16)),
        (0, 1, true, "ann@example.org", "5.1.1", Some(550)),
        (0, 1, true, "bob@example.org", "5.1.10", Some(556)),
        (1, 3, true, "ann@example.org", "5.1.1", Some(550)),
        (0, 1, true, "full@example.org", "5.2.2", Some(552)),
        (0, 1, true, "later@example.org", "5.1.1", Some(450)),
        (0, 1, true, "own@example.org", "5.1.1", None),
        (0, 1, false, "ours@example.org", "5.1.1", Some(550)),
    ];
    for (whose, day, from_postfix, recipient, status, reply_code) in reports {
        sqlx::query(
            "WITH d AS (
                 INSERT INTO deliveries (workspace_id, mailbox_id, message_id, raw_hash, sender,
                                         recipients)
                 SELECT workspace_id, id, uuidv7(), sha256('message'), 'joel@example.com', ARRAY[$4]
                 FROM mailboxes WHERE id = $1 RETURNING id
             ), r AS (
                 INSERT INTO delivery_reports (delivery_id, raw_hash, from_postfix, created_at)
                 SELECT id, sha256('report'), $3, make_timestamptz(2026, 12, $2, 9, 0, 0, 'UTC')
                 FROM d RETURNING delivery_id, raw_hash
             )
             INSERT INTO failed_recipients (delivery_id, raw_hash, recipient, status, reply_code)
             SELECT delivery_id, raw_hash, $4, $5, $6 FROM r",
        )
        .bind(mailboxes[whose])
        .bind(day)
        .bind(from_postfix)
        .bind(recipient)
        .bind(status)
        .bind(reply_code)
        .execute(&db)
        .await
        .unwrap();
    }

    db::MIGRATOR.run(&db).await.unwrap();

    let listed = async |workspace: Uuid| {
        let listed = suppressed::list(&db, workspace).await.unwrap();
        listed.iter().map(ToString::to_string).collect::<Vec<_>>()
    };
    assert_eq!(
        listed(joel).await,
        [
            "ann@example.org  since 2026-12-01 09:00:00 UTC",
            "bob@example.org  since 2026-12-01 09:00:00 UTC",
        ]
    );
    assert_eq!(
        listed(eve).await,
        ["ann@example.org  since 2026-12-03 09:00:00 UTC"]
    );
}
