//! Each write to a Mailbox takes the next version under the Mailbox's lock.

mod common;

use posthouse_server::audit::Actor;
use posthouse_server::db::MIGRATOR;
use posthouse_server::mailbox::MailboxWrite;
use sqlx::PgPool;
use std::time::Duration;
use uuid::Uuid;

async fn mailbox(db: &PgPool) -> Uuid {
    sqlx::query_scalar(
        "WITH workspace AS (INSERT INTO workspaces (name) VALUES ('example.com') RETURNING id)
         INSERT INTO mailboxes (workspace_id) SELECT id FROM workspace RETURNING id",
    )
    .fetch_one(&mut common::setup(db).await)
    .await
    .unwrap()
}

fn tester() -> Actor {
    Actor::Operator("test".into())
}

async fn begin(db: &PgPool, mailbox: Uuid) -> MailboxWrite {
    MailboxWrite::begin(db, mailbox, &tester())
        .await
        .unwrap()
        .expect("the Mailbox exists")
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn each_write_takes_the_next_version(db: PgPool) {
    let mailbox = mailbox(&db).await;

    for expected in [1, 2, 3] {
        let write = begin(&db, mailbox).await;
        assert_eq!(write.version(), expected);
        write.commit().await.unwrap();
    }
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_mailbox_that_does_not_exist_cannot_be_written(db: PgPool) {
    let write = MailboxWrite::begin(&db, Uuid::now_v7(), &tester())
        .await
        .unwrap();

    assert!(write.is_none());
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn an_abandoned_write_uses_no_version(db: PgPool) {
    let mailbox = mailbox(&db).await;
    drop(begin(&db, mailbox).await);

    assert_eq!(begin(&db, mailbox).await.version(), 1);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_write_waits_for_the_one_before_it_to_commit(db: PgPool) {
    let mailbox = mailbox(&db).await;
    let first = begin(&db, mailbox).await;

    let pool = db.clone();
    let second = tokio::spawn(async move { begin(&pool, mailbox).await.version() });
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        !second.is_finished(),
        "the second write began before the first committed"
    );

    first.commit().await.unwrap();
    assert_eq!(second.await.unwrap(), 2);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn what_a_write_changes_is_kept_only_when_it_commits(db: PgPool) {
    let mailbox = mailbox(&db).await;
    let label_count = || async {
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM labels")
            .fetch_one(&db)
            .await
            .unwrap()
    };
    let add_label = |name: &'static str| {
        move |mut write: MailboxWrite| async move {
            sqlx::query("INSERT INTO labels (mailbox_id, version, name) VALUES ($1, $2, $3)")
                .bind(write.mailbox_id())
                .bind(write.version())
                .bind(name)
                .execute(&mut *write)
                .await
                .unwrap();
            write
        }
    };

    drop(add_label("Dropped")(begin(&db, mailbox).await).await);
    assert_eq!(label_count().await, 0);

    add_label("Kept")(begin(&db, mailbox).await)
        .await
        .commit()
        .await
        .unwrap();
    assert_eq!(label_count().await, 1);
}
