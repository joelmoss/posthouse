//! The daily limit on how many recipients a Workspace can send to (docs/sending-mail.md). The unit
//! tests in `daily_limit` cover when it rises and when a refused message could go.

mod common;

use common::device::{Device, rejected, send_draft};
use common::mail::{history, label, mailbox, restore, until_blocked};
use common::operator::{operator, said};
use common::sender::{FROM, Sender};
use common::{setup, stay_within_a_day};
use posthouse_server::audit::Actor;
use posthouse_server::daily_limit::{self, DailyLimits};
use posthouse_server::db::MIGRATOR;
use posthouse_server::deliver::{self, Refused};
use posthouse_server::sending;
use serde_json::{Value, json};
use sqlx::PgPool;
use std::num::NonZeroU32;
use uuid::Uuid;

const SHOP: &str = "shop@example.com";

/// A message to this many people, half in To and the rest in Bcc.
fn message_to(from: &str, people: usize) -> Vec<u8> {
    let people: Vec<String> = (0..people).map(|n| format!("p{n}@example.org")).collect();
    let (to, bcc) = people.split_at(people.len().div_ceil(2));
    let bcc = match bcc {
        [] => String::new(),
        bcc => format!("Bcc: {}\r\n", bcc.join(", ")),
    };
    let id = Uuid::now_v7();
    let to = to.join(", ");
    format!("From: {from}\r\nTo: {to}\r\n{bcc}Message-ID: <{id}@example.com>\r\n\r\nHello\r\n")
        .into()
}

/// Someone whose Workspace has this limit of its own, with time enough to use it up in one day.
async fn limited_to(db: &PgPool, limit: u32) -> Sender {
    stay_within_a_day(db).await;
    let joel = Sender::allowed(db).await;
    assert!(
        daily_limit::set(db, joel.workspace, NonZeroU32::new(limit), "tests")
            .await
            .unwrap()
    );
    joel
}

async fn send_with(
    joel: &Sender,
    limits: DailyLimits,
    from: &str,
    people: usize,
) -> Result<Uuid, Refused> {
    let (actor, storage) = (Actor::Operator("tests".into()), joel.stand_ins.storage());
    let raw = message_to(from, people);
    deliver::send(&joel.db, &storage, limits, &actor, from, raw).await
}

async fn send(joel: &Sender, people: usize) -> Result<Uuid, Refused> {
    send_with(joel, DailyLimits::LOCAL, FROM, people).await
}

/// How many could still be sent to when this was refused.
fn left(sent: Result<Uuid, Refused>) -> i64 {
    match sent {
        Err(Refused::DailyLimit { left, .. }) => left,
        other => panic!("{other:?}"),
    }
}

async fn number(db: &PgPool, sql: &'static str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(db).await.unwrap()
}

/// How many recipients have been counted.
async fn counted(db: &PgPool) -> i64 {
    number(
        db,
        "SELECT coalesce(sum(recipients), 0)::bigint FROM daily_recipients",
    )
    .await
}

async fn change(db: &PgPool, sql: &'static str) {
    sqlx::query(sql)
        .execute(&mut setup(db).await)
        .await
        .unwrap();
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_send_over_the_limit_is_refused_whole_and_says_when_it_can_go(db: PgPool) {
    let joel = limited_to(&db, 25).await;
    let mac = Device::new(&joel).await;
    let first = message_to(FROM, 20);
    let draft = mac.draft(&first).await;
    let (action, asked) = (
        Uuid::now_v7(),
        send_draft(draft, &first, history(&db).await),
    );
    assert_eq!(mac.act_as(action, asked.clone()).await["status"], "applied");
    // Its answer was lost, so the Device sends it again.
    assert_eq!(mac.act_as(action, asked).await["status"], "duplicate");
    assert_eq!(counted(&db).await, 20);

    let raw = message_to(FROM, 6);
    let draft = mac.draft(&raw).await;
    let before = mac.everything().await;
    let result = mac.send(draft, &raw).await;

    assert_eq!(rejected(&result), "daily-limit");
    assert_eq!(mac.everything().await, before);
    assert_eq!(counted(&db).await, 20);
    let midnight = number(
        &db,
        "SELECT extract(epoch FROM date_trunc('day', now(), 'UTC') + interval '1 day')::bigint",
    )
    .await;
    assert_eq!(result["problem"]["retry_at"], json!(midnight));

    // What is left can be used, and the same draft goes the next day.
    send(&joel, 5).await.unwrap();
    assert_eq!(left(send(&joel, 1).await), 0);
    change(&db, "UPDATE daily_recipients SET day = day - 1").await;
    assert_eq!(mac.send(draft, &raw).await["status"], "applied");
    assert_eq!(counted(&db).await, 6);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_message_to_more_than_any_day_allows_has_no_time_to_wait_for(db: PgPool) {
    let joel = limited_to(&db, 3).await;
    let mac = Device::new(&joel).await;
    let raw = message_to(FROM, 4);
    let draft = mac.draft(&raw).await;

    let result = mac.send(draft, &raw).await;

    assert_eq!(rejected(&result), "too-many-for-any-day");
    assert_eq!(result["problem"].get("retry_at"), None, "{result}");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn the_limit_rises_14_days_after_sending_was_first_allowed(db: PgPool) {
    stay_within_a_day(&db).await;
    let limits = DailyLimits {
        new: NonZeroU32::new(2).unwrap(),
        normal: NonZeroU32::new(5).unwrap(),
    };
    let joel = Sender::allowed(&db).await;
    let send = async |people| send_with(&joel, limits, FROM, people).await;
    assert_eq!(left(send(3).await), 2);

    // An hour short of the 14 days, and a pause doesn't begin them again.
    change(
        &db,
        "UPDATE workspaces
         SET sending_first_allowed_at = now() - interval '14 days' + interval '1 hour'",
    )
    .await;
    joel.pause().await;
    joel.allow().await;
    assert_eq!(left(send(3).await), 2);

    change(
        &db,
        "UPDATE workspaces
         SET sending_first_allowed_at = sending_first_allowed_at - interval '1 hour 1 second'",
    )
    .await;
    joel.pause().await;
    joel.allow().await;
    send(5).await.unwrap();
    assert_eq!(left(send(1).await), 0);
}

/// Both have been let in by their own Mailboxes, and neither has been counted.
#[sqlx::test(migrator = "MIGRATOR")]
async fn sends_at_the_same_moment_cant_pass_the_limit_between_them(db: PgPool) {
    let joel = limited_to(&db, 5).await;
    let shop = mailbox(&db, joel.workspace).await;
    sqlx::query(
        "INSERT INTO addresses (workspace_id, domain_id, mailbox_id, local_part)
         SELECT workspace_id, id, $1, 'shop' FROM domains",
    )
    .bind(shop)
    .execute(&mut setup(&db).await)
    .await
    .unwrap();
    label(&db, shop, "Sent", Some("sent")).await;
    let mut held = db.begin().await.unwrap();
    sqlx::query("LOCK TABLE daily_recipients IN SHARE MODE")
        .execute(&mut *held)
        .await
        .unwrap();

    let letting_go = async {
        until_blocked(&db, 2).await;
        held.rollback().await.unwrap();
    };
    let (one, other, ()) = tokio::join!(
        send_with(&joel, DailyLimits::LOCAL, FROM, 3),
        send_with(&joel, DailyLimits::LOCAL, SHOP, 3),
        letting_go
    );

    let refused = if one.is_ok() { other } else { one };
    assert_eq!(left(refused), 2);
    assert_eq!(counted(&db).await, 3);
    assert_eq!(number(&db, "SELECT count(*) FROM deliveries").await, 1);

    // Its Delivery goes with its Mailbox, and what was sent still counts.
    change(&db, "DELETE FROM deliveries").await;
    assert_eq!(left(send(&joel, 3).await), 2);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_send_first_tried_before_a_restore_is_counted_and_not_refused(db: PgPool) {
    let joel = limited_to(&db, 2).await;
    let mac = Device::new(&joel).await;
    let raw = message_to(FROM, 3);
    let draft = mac.draft(&raw).await;
    let before = history(&db).await;
    restore(&db).await;
    history(&db).await;
    sending::turn_on(&db, "tests").await.unwrap();

    let result = mac.act(send_draft(draft, &raw, before)).await;

    assert_eq!(result["status"], "applied", "{result}");
    assert_eq!(counted(&db).await, 3);
    assert_eq!(left(send(&joel, 1).await), 0);
}

/// As a build from before the count sends, during a deploy or after a rollback.
#[sqlx::test(migrator = "MIGRATOR")]
async fn what_an_older_build_sent_today_is_counted_as_the_server_starts(db: PgPool) {
    let joel = limited_to(&db, 9).await;
    send(&joel, 2).await.unwrap();
    send(&joel, 3).await.unwrap();
    change(&db, "UPDATE daily_recipients SET recipients = 2").await;
    daily_limit::catch_up(&db).await.unwrap();
    assert_eq!(left(send(&joel, 5).await), 4);

    // Yesterday's count is no use today, and what was sent yesterday isn't counted.
    change(
        &db,
        "UPDATE daily_recipients SET day = day - 1, recipients = 9",
    )
    .await;
    daily_limit::catch_up(&db).await.unwrap();
    assert_eq!(left(send(&joel, 5).await), 4);
    change(&db, "DELETE FROM daily_recipients").await;
    change(
        &db,
        "UPDATE deliveries SET created_at = created_at - interval '1 day'
         WHERE cardinality(recipients) = 2",
    )
    .await;
    daily_limit::catch_up(&db).await.unwrap();
    assert_eq!(counted(&db).await, 3);

    // A Delivery that has gone with its Mailbox still counts.
    change(
        &db,
        "DELETE FROM deliveries WHERE cardinality(recipients) = 3",
    )
    .await;
    send(&joel, 1).await.unwrap();
    daily_limit::catch_up(&db).await.unwrap();
    assert_eq!(counted(&db).await, 4);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn an_operator_sets_one_workspaces_limit_with_a_reason(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let id = joel.workspace;
    for (args, wrong) in [
        (&["example.com", "20"][..], "usage"),
        (&["example.com", "20", " "], "give a reason"),
        (&["example.com", "0", "why"], "1 or more"),
        (&["example.com", "lots", "why"], "1 or more"),
        (&["example.org", "20", "why"], "no Workspace"),
    ] {
        let ran = operator(&db, &[&["set-daily-limit"], args].concat(), "").await;
        let error = String::from_utf8(ran.stderr).unwrap();
        assert!(!ran.status.success(), "{args:?}");
        assert!(error.contains(wrong), "{args:?}: {error}");
    }

    let two = ["set-daily-limit", "example.com", "2", "many", "bounces"];
    let now = format!("Workspace {id} can send to 2 recipients a day");
    assert_eq!(said(&db, &two, "").await, format!("{now}."));
    assert_eq!(
        said(&db, &two, "").await,
        format!("{now} already, so nothing changed.")
    );
    assert_eq!(left(send(&joel, 3).await), 2);

    let normal = ["set-daily-limit", "example.com", "normal", "all is well"];
    let now = format!("Workspace {id} has the server's own daily limits.");
    assert_eq!(said(&db, &normal, "").await, now);
    send(&joel, 3).await.unwrap();

    let entries: Vec<(String, Value)> = sqlx::query_as(
        "SELECT actor, after -> 'daily_limit' FROM audit_entries
         WHERE table_name = 'workspaces' AND after ? 'daily_limit' AND action = 'update'
         ORDER BY at, id",
    )
    .fetch_all(&db)
    .await
    .unwrap();
    assert_eq!(
        entries,
        [
            ("operator: many bounces".into(), json!(2)),
            ("operator: all is well".into(), Value::Null)
        ]
    );
}
