//! Sending is off on a new server, and after a restore from a backup, until an
//! operator turns it on (docs/sending-mail.md). A backup can list as waiting a
//! Delivery that had already gone.

mod common;

use axum::body::Body;
use axum::extract::connect_info::MockConnectInfo;
use axum::http::StatusCode;
use common::mail::{history, restore};
use common::postfix::OnData;
use common::sender::{MESSAGE, Sender};
use common::{CALLER, get_signed_in, post, request, send, signed_in_user};
use posthouse_server::db::MIGRATOR;
use posthouse_server::deliver::{self, Settle};
use posthouse_server::http::router;
use posthouse_server::ingest::{Ingest, Outcome};
use posthouse_server::jobs::Ran;
use posthouse_server::sending;
use posthouse_server::state::{AppState, Settings};
use serde_json::json;
use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;
use std::net::SocketAddr;
use std::time::Duration;

/// Runs every job there is, twice over, so one that is held is seen to be.
async fn run_every_job(joel: &Sender) {
    for _ in 0..2 {
        joel.make_due().await;
        while let Some(ran) = joel.work().await {
            assert!(matches!(ran, Ran::Finished(_)));
        }
    }
}

async fn turn_on(db: &PgPool) -> Option<usize> {
    sending::turn_on(db, "settled what the backup had")
        .await
        .unwrap()
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_new_server_holds_mail_until_sending_is_turned_on(db: PgPool) {
    let joel = Sender::on_a_new_server(&db).await;
    joel.allow().await;
    let delivery = joel.send(MESSAGE).await.unwrap();
    // However long that takes: it uses up no tries, and none of its 5 days.
    joel.waited(delivery, "30 days").await;
    run_every_job(&joel).await;
    assert_eq!(joel.state(delivery).await, "waiting");
    assert_eq!(joel.jobs().await, [(0, None, false)]);

    assert_eq!(turn_on(&db).await, Some(1));
    // It is due straight away, and its 5 days begin.
    joel.postfix.refuse(Some(("bob@example.org", "450 4.2.0")));
    assert!(matches!(joel.work().await, Some(Ran::Finished(_))));
    assert_eq!(joel.state(delivery).await, "waiting");
    joel.postfix.refuse(None);
    joel.work_again().await;
    assert_eq!(joel.state(delivery).await, "handed_over");

    assert_eq!(turn_on(&db).await, None);
    let actors: Vec<String> = sqlx::query_scalar(
        "SELECT actor FROM audit_entries WHERE table_name = 'sending_histories'",
    )
    .fetch_all(&db)
    .await
    .unwrap();
    assert_eq!(actors, ["operator: settled what the backup had"]);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn after_a_restore_nothing_goes_until_sending_is_turned_on(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let waiting = joel.send(MESSAGE).await.unwrap();
    let handing_over = joel.send(MESSAGE).await.unwrap();
    let gone = joel.send(MESSAGE).await.unwrap();
    for (delivery, state) in [(handing_over, "handing_over"), (gone, "handed_over")] {
        sqlx::query("UPDATE deliveries SET state = $2, handovers = 1 WHERE id = $1")
            .bind(delivery)
            .bind(state)
            .execute(&db)
            .await
            .unwrap();
    }

    // Sent before the server has seen that it was restored.
    restore(&db).await;
    let new = joel.send(MESSAGE).await.unwrap();
    run_every_job(&joel).await;

    assert_eq!(joel.state(waiting).await, "uncertain");
    assert_eq!(joel.state(handing_over).await, "uncertain");
    assert_eq!(joel.state(gone).await, "handed_over");
    assert_eq!(joel.state(new).await, "waiting");
    // Each is named as Postfix's log would, had it gone after the backup.
    let uncertain = deliver::list_uncertain(&db).await.unwrap();
    assert!(uncertain.iter().all(|d| d.handover == 1), "{uncertain:?}");

    // One sent again waits as well.
    assert!(joel.settle(waiting, 1, Settle::Resend).await);
    run_every_job(&joel).await;
    assert_eq!(joel.state(waiting).await, "waiting");
    assert_eq!(joel.postfix.handed(), []);

    assert_eq!(turn_on(&db).await, Some(2));
    run_every_job(&joel).await;
    assert_eq!(joel.state(new).await, "handed_over");
    assert_eq!(joel.state(waiting).await, "handed_over");
    assert_eq!(joel.state(handing_over).await, "uncertain");
    assert_eq!(joel.postfix.handed().len(), 2);
}

/// Only what marks a Delivery can be sure: what the job read may be from before.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_restore_just_before_the_mark_holds_it(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let delivery = joel.send(MESSAGE).await.unwrap();
    joel.postfix.on_data(OnData::Wait);
    let run = joel.start();
    joel.postfix.until_asked(1).await;
    restore(&db).await;
    joel.postfix.go_on();

    assert!(matches!(run.await.unwrap(), Some(Ran::Finished(_))));
    assert_eq!(joel.state(delivery).await, "waiting");
    assert_eq!(joel.postfix.handed(), []);

    // As the server does when it starts.
    history(&db).await;
    assert_eq!(joel.state(delivery).await, "uncertain");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn mail_arrives_and_devices_sync_while_sending_is_off(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let (app, user, token) = signed_in_user(&db).await;
    common::mail::member(&db, joel.workspace, user).await;
    common::mail::give_access(&db, joel.workspace, joel.mailbox, user).await;
    restore(&db).await;
    history(&db).await;

    let raw = b"From: ann@example.org\r\nSubject: Arrived\r\n\r\nHello\r\n";
    let outcomes = Ingest::new(db.clone(), joel.stand_ins.storage())
        .deliver(raw[..].into(), &["joel@example.com".to_owned()])
        .await;

    assert!(matches!(outcomes[..], [Outcome::Delivered]), "{outcomes:?}");
    let path = format!("/v1/mailboxes/{}/messages", joel.mailbox);
    let messages = get_signed_in(&app, &path, &token).await;
    assert_eq!(messages.status, StatusCode::OK, "{}", messages.body);
    assert_eq!(messages.body["messages"][0]["subject"], "Arrived");
}

/// Whatever is first to find that the database was restored begins its History. If each held one
/// database connection as it waited for another, as many at once as there are connections would
/// all wait until they gave up.
#[sqlx::test(migrator = "MIGRATOR")]
async fn whoever_is_first_after_a_restore_needs_only_one_database_connection(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let (_, user, token) = signed_in_user(&db).await;
    common::mail::member(&db, joel.workspace, user).await;
    common::mail::give_access(&db, joel.workspace, joel.mailbox, user).await;
    let one_connection = PgPoolOptions::new()
        .max_connections(1)
        .acquire_timeout(Duration::from_secs(2))
        .connect_with(db.connect_options().as_ref().clone())
        .await
        .unwrap();
    let state = AppState::new(one_connection.clone(), Settings::default()).unwrap();
    let app = router(state).layer(MockConnectInfo(SocketAddr::from(CALLER)));
    let mailbox = format!("/v1/mailboxes/{}", joel.mailbox);
    let before = history(&db).await;

    for path in [
        "/v1/me".to_owned(),
        format!("{mailbox}/labels"),
        format!("{mailbox}/messages"),
    ] {
        restore(&db).await;
        let answer = get_signed_in(&app, &path, &token).await;
        assert_eq!(answer.status, StatusCode::OK, "{path}: {}", answer.body);
        assert_eq!(answer.body["history"], json!(history(&db).await), "{path}");
    }

    restore(&db).await;
    let path = format!("{mailbox}/changes?since=0&history={before}");
    let answer = get_signed_in(&app, &path, &token).await;
    assert_eq!(answer.problem(), "changes-expired", "{}", answer.body);

    restore(&db).await;
    let batch = json!({ "history": before, "actions": [] });
    let acting = request("POST", &format!("{mailbox}/actions"))
        .header("authorization", format!("Bearer {token}"))
        .header("content-type", "application/json")
        .body(Body::from(batch.to_string()))
        .unwrap();
    let answer = send(&app, acting).await;
    assert_eq!(answer.problem(), "changes-expired", "{}", answer.body);

    restore(&db).await;
    let unknown = format!("phr_{}", "A".repeat(43));
    let refresh = json!({ "refresh_token": unknown, "history": before });
    let answer = post(&app, "/v1/auth/refresh", refresh).await;
    assert_eq!(answer.problem(), "sign-in-again", "{}", answer.body);

    restore(&db).await;
    turn_on(&one_connection).await;
    let histories = "SELECT count(*) FROM histories";
    let count: i64 = sqlx::query_scalar(histories).fetch_one(&db).await.unwrap();
    assert_eq!(count, 8, "each restore begins one, and only one");
}
