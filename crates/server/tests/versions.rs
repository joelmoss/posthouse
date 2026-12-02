//! Each write to a Mailbox takes the next version under the Mailbox's lock.

use posthouse_server::db::MIGRATOR;
use posthouse_server::mailbox::next_version;
use sqlx::PgPool;
use uuid::Uuid;

async fn mailbox(db: &PgPool) -> Uuid {
    sqlx::query_scalar(
        "WITH workspace AS (INSERT INTO workspaces (name) VALUES ('example.com') RETURNING id)
         INSERT INTO mailboxes (workspace_id) SELECT id FROM workspace RETURNING id",
    )
    .fetch_one(db)
    .await
    .unwrap()
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn each_write_takes_the_next_version(db: PgPool) {
    let mailbox = mailbox(&db).await;

    for expected in [1, 2, 3] {
        let mut tx = db.begin().await.unwrap();
        assert_eq!(
            next_version(&mut tx, mailbox).await.unwrap(),
            Some(expected)
        );
        tx.commit().await.unwrap();
    }
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_mailbox_that_does_not_exist_has_no_version(db: PgPool) {
    let mut tx = db.begin().await.unwrap();

    assert_eq!(next_version(&mut tx, Uuid::now_v7()).await.unwrap(), None);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_second_write_waits_for_the_first_to_commit(db: PgPool) {
    let mailbox = mailbox(&db).await;
    let mut first = db.begin().await.unwrap();
    next_version(&mut first, mailbox).await.unwrap();

    let mut second = db.begin().await.unwrap();
    sqlx::query("SET LOCAL lock_timeout = '100ms'")
        .execute(&mut *second)
        .await
        .unwrap();
    let waited = next_version(&mut second, mailbox).await.unwrap_err();
    assert_eq!(
        waited.as_database_error().and_then(|e| e.code()).as_deref(),
        Some("55P03"),
        "expected a lock timeout, got {waited}"
    );
    second.rollback().await.unwrap();

    first.commit().await.unwrap();
    let mut third = db.begin().await.unwrap();
    assert_eq!(next_version(&mut third, mailbox).await.unwrap(), Some(2));
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn everything_one_transaction_writes_shares_one_version(db: PgPool) {
    let mailbox = mailbox(&db).await;
    let mut tx = db.begin().await.unwrap();

    let first = next_version(&mut tx, mailbox).await.unwrap();
    let second = next_version(&mut tx, mailbox).await.unwrap();
    tx.commit().await.unwrap();

    assert_eq!((first, second), (Some(1), Some(1)));
    let mut next = db.begin().await.unwrap();
    assert_eq!(next_version(&mut next, mailbox).await.unwrap(), Some(2));
}
