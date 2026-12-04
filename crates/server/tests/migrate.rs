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
async fn domains_verified_before_required_addresses_get_them(db: PgPool) {
    let before = db::MIGRATOR
        .iter()
        .map(|migration| migration.version)
        .filter(|version| *version < REQUIRED_ADDRESSES)
        .max()
        .unwrap();
    db::MIGRATOR.run_to(before, &db).await.unwrap();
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
