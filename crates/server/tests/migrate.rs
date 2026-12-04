//! Migrating the database (docs/adr/0020). The local stack's one database is
//! shared by every workroom, so it may hold a migration another branch
//! applied, which only the local stack lets pass.

use posthouse_server::db;
use sqlx::PgPool;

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

/// The migration that gave Domains their Required addresses (docs/adr/0021).
const REQUIRED_ADDRESSES: i64 = 20261204233500;

#[sqlx::test(migrations = false)]
async fn domains_verified_before_required_addresses_get_them_once(db: PgPool) {
    let before = db::MIGRATOR
        .iter()
        .map(|migration| migration.version)
        .filter(|version| *version < REQUIRED_ADDRESSES)
        .max()
        .unwrap();
    db::MIGRATOR.run_to(before, &db).await.unwrap();
    let mut conn = db.acquire().await.unwrap();
    // A Verified Domain whose abuse@ exists already, in its own Mailbox, and
    // an Unverified one.
    sqlx::raw_sql(
        "SET posthouse.actor = 'operator: migration test';
         WITH w AS (INSERT INTO workspaces (name) VALUES ('Moss household') RETURNING id),
              joel AS (INSERT INTO mailboxes (workspace_id) SELECT id FROM w RETURNING id),
              abuse AS (INSERT INTO mailboxes (workspace_id) SELECT id FROM w RETURNING id),
              d AS (INSERT INTO domains (workspace_id, name, stage, dbl_clean_at)
                    SELECT id, 'example.com', 'receiving', now() FROM w
                    UNION ALL SELECT id, 'example.org', 'unverified', NULL FROM w
                    RETURNING id, name)
         INSERT INTO addresses (workspace_id, domain_id, mailbox_id, local_part, is_primary)
         SELECT w.id, d.id, joel.id, 'joel', true FROM w, d, joel WHERE d.name = 'example.com'
         UNION ALL
         SELECT w.id, d.id, abuse.id, 'abuse', true FROM w, d, abuse WHERE d.name = 'example.com'",
    )
    .execute(&mut *conn)
    .await
    .unwrap();
    drop(conn);

    db::MIGRATOR.run(&db).await.unwrap();

    let addresses: Vec<(String, String, bool)> = sqlx::query_as(
        "SELECT a.local_part || '@' || d.name,
                CASE WHEN a.mailbox_id = (SELECT mailbox_id FROM addresses WHERE local_part = 'joel')
                     THEN 'joel' ELSE 'other' END,
                a.required
         FROM addresses a JOIN domains d ON d.id = a.domain_id ORDER BY 1",
    )
    .fetch_all(&db)
    .await
    .unwrap();
    assert_eq!(
        addresses,
        [
            ("abuse@example.com".to_owned(), "other".to_owned(), true),
            ("joel@example.com".to_owned(), "joel".to_owned(), false),
            ("postmaster@example.com".to_owned(), "joel".to_owned(), true),
        ]
    );
}
