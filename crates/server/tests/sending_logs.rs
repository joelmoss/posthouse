//! What sending logs: never an address, a subject or anything a message says,
//! and an alert, once, for each thing Joel must know. Warnings and errors
//! reach him through Sentry. In a test binary of its own, as the job queue's
//! log tests are.

mod common;

use common::admin::{OPERATOR, ORIGIN, open, submit};
use common::checks::{StandIns, run_check, verified_by_a_check};
use common::device::{Device, send_draft};
use common::mail::{history, restore};
use common::postfix::{OnData, TAKEN};
use common::reports::{Listening, postfix_report, report_on};
use common::reviews;
use common::sender::Sender;
use common::setup;
use posthouse_server::audit::Actor;
use posthouse_server::checks::reviews::Reason;
use posthouse_server::cleanup;
use posthouse_server::db::MIGRATOR;
use posthouse_server::deliver::{Refused, Settle};
use posthouse_server::report;
use posthouse_server::suppressed::{self, Which};
use sentry::test::TestTransport;
use sqlx::PgPool;
use std::sync::{Arc, Mutex};
use tracing_subscriber::filter::EnvFilter;
use uuid::Uuid;

/// Each part holds a word of its own, which [`SECRETS`] lists.
const MESSAGE: &str = "From: Badger <joel@example.com>\r\n\
    To: Camel <ann@example.org>\r\n\
    Cc: Donkey <ferret@example.net>\r\n\
    Bcc: Gorilla <hamster@example.edu>\r\n\
    Subject: Zebra\r\n\
    Message-ID: <giraffe@example.com>\r\n\
    \r\n\
    Elephant\r\n";

/// What no log may hold: anything of the message's, and anything like an address.
const SECRETS: &[&str] = &[
    "@", "example", "Badger", "joel", "Camel", "ann", "Donkey", "ferret", "Gorilla", "hamster",
    "Zebra", "giraffe", "Elephant",
];

#[derive(Clone, Default)]
struct Logs(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Logs {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Logs {
    /// Catches what this thread logs while the guard lives: as the server does, and our own
    /// crates' debug logs, which someone looking into a fault would turn on.
    fn catch(&self) -> tracing::subscriber::DefaultGuard {
        let subscriber = tracing_subscriber::fmt()
            .with_writer({
                let logs = self.clone();
                move || logs.clone()
            })
            .with_ansi(false)
            .with_env_filter("info,posthouse=debug")
            .finish();
        tracing::subscriber::set_default(subscriber)
    }

    fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }

    /// The errors about Deliveries and Reviews since the last call. Sentry emails Joel
    /// about these, and not about warnings.
    fn alerts(&self) -> Vec<String> {
        let text = self.text();
        self.0.lock().unwrap().clear();
        text.lines()
            .filter(|line| line.contains(" ERROR "))
            .filter(|line| {
                line.contains("posthouse_server::deliver")
                    || line.contains("posthouse_server::checks")
                    || line.contains("posthouse_server::history")
            })
            .map(str::to_owned)
            .collect()
    }
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn logs_hold_no_address_subject_or_content(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let logs = Logs::default();
    let _logging = logs.catch();

    // Refused, then dead, then handed over, then uncertain.
    joel.send(MESSAGE).await.unwrap();
    joel.postfix.refuse(Some(("ann@example.org", "550 5.1.1")));
    joel.work().await;
    joel.last_attempt().await;
    joel.work().await;
    // Its sender is told.
    joel.work().await;
    joel.postfix.refuse(None);
    joel.send(MESSAGE).await.unwrap();
    joel.work().await;
    joel.send(MESSAGE).await.unwrap();
    joel.postfix.on_data(OnData::CloseAfter);
    joel.work().await;

    // Held by a pause, then by its Domain, then tried again, late, and failed after 5 days.
    let delivery = joel.send(MESSAGE).await.unwrap();
    joel.pause().await;
    joel.work().await;
    joel.allow().await;
    joel.stage("verified").await;
    joel.work_again().await;
    joel.stage("sending_ready").await;
    joel.postfix
        .refuse(Some(("hamster@example.edu", "450 4.2.0")));
    joel.waited(delivery, "2 hours").await;
    joel.work_again().await;
    joel.waited(delivery, "5 days").await;
    joel.work_again().await;
    assert_eq!(joel.state(delivery).await, "failed");
    // One whose job is lost.
    joel.send(MESSAGE).await.unwrap();
    joel.sql("DELETE FROM jobs").await;
    cleanup::run(&db).await.unwrap();
    // One held after a restore.
    restore(&db).await;
    joel.send(MESSAGE).await.unwrap();
    joel.sql("DELETE FROM jobs WHERE run_at > now()").await;
    while joel.work().await.is_some() {}

    // Postfix's reports: one filed, one of a Delivery that is gone, one that names a recipient it
    // doesn't have, and one that can't be read.
    let postfix = Listening::start(&joel).await;
    let said = "smtp; 550 5.1.1 <ann@example.org>: Zebra";
    for id in [delivery, Uuid::new_v4()] {
        postfix
            .bring(&report_on(id, &[("ann@example.org", "5.1.1", said)]))
            .await;
    }
    postfix
        .bring(&report_on(
            delivery,
            &[("badger@example.org", "5.1.1", said)],
        ))
        .await;
    postfix.bring(MESSAGE).await;
    postfix.bring_from("joel@example.com", MESSAGE).await;

    let text = logs.text();
    for said in [
        "a Delivery is waiting",
        "550 5.1.1",
        "dead",
        "handed over",
        "uncertain",
        "from_postfix=false",
        "from_postfix=true",
        "a report is about a Delivery that is gone",
        "a report names a recipient that its Delivery doesn't have",
        "a report from the outbound Postfix names no Delivery",
        "refused mail that isn't a report",
        "a Delivery is held delivery_id",
        "a Delivery is held: sending is off",
        "the database was restored",
        "a Delivery is held: its Domain isn't Sending-ready",
        "a Delivery hasn't gone, and will be tried again",
        "a Delivery hasn't gone after an hour",
        "a Delivery failed: it couldn't go for 5 days",
        "Deliveries had lost their jobs",
    ] {
        assert!(text.contains(said), "{said}: {text}");
    }
    let text = text.to_lowercase();
    for secret in SECRETS {
        assert!(!text.contains(&secret.to_lowercase()), "{secret}: {text}");
    }
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn joel_is_told_once_after_an_hour_and_when_it_fails(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let delivery = joel.send(MESSAGE).await.unwrap();
    joel.postfix.refuse(Some(("ann@example.org", "450 4.2.0")));
    let logs = Logs::default();
    let _logging = logs.catch();

    joel.waited(delivery, "50 minutes").await;
    joel.work().await;
    assert_eq!(logs.alerts(), Vec::<String>::new());

    joel.waited(delivery, "10 minutes").await;
    joel.work_again().await;
    let alerts = logs.alerts();
    assert_eq!(alerts.len(), 1, "{alerts:?}");
    assert!(
        alerts[0].contains("hasn't gone after an hour"),
        "{alerts:?}"
    );
    assert!(alerts[0].contains(&delivery.to_string()), "{alerts:?}");

    joel.waited(delivery, "1 day").await;
    joel.work_again().await;
    assert_eq!(logs.alerts(), Vec::<String>::new());

    joel.waited(delivery, "4 days").await;
    joel.work_again().await;
    let alerts = logs.alerts();
    assert_eq!(alerts.len(), 1, "{alerts:?}");
    assert!(alerts[0].contains(" ERROR "), "{alerts:?}");
    assert!(alerts[0].contains("couldn't go for 5 days"), "{alerts:?}");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn joel_is_told_once_of_one_held_an_hour_by_its_domain(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let delivery = joel.send(MESSAGE).await.unwrap();
    joel.stage("verified").await;
    let logs = Logs::default();
    let _logging = logs.catch();

    joel.waited(delivery, "50 minutes").await;
    joel.work().await;
    assert_eq!(logs.alerts(), Vec::<String>::new());

    joel.waited(delivery, "10 minutes").await;
    joel.work_again().await;
    let alerts = logs.alerts();
    assert_eq!(alerts.len(), 1, "{alerts:?}");
    assert!(
        alerts[0].contains("hasn't gone after an hour"),
        "{alerts:?}"
    );
    assert!(
        alerts[0].contains("its Domain isn't Sending-ready"),
        "{alerts:?}"
    );
    assert!(alerts[0].contains(&delivery.to_string()), "{alerts:?}");

    joel.work_again().await;
    assert_eq!(logs.alerts(), Vec::<String>::new());
    assert_eq!(joel.state(delivery).await, "waiting");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn joel_is_told_of_each_uncertain_failed_or_jobless_delivery(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let logs = Logs::default();
    let _logging = logs.catch();

    let delivery = joel.send(MESSAGE).await.unwrap();
    joel.postfix.on_data(OnData::CloseAfter);
    joel.work().await;
    let alerts = logs.alerts();
    assert_eq!(alerts.len(), 1, "{alerts:?}");
    assert!(alerts[0].contains("a Delivery is uncertain"), "{alerts:?}");
    assert!(alerts[0].contains(&delivery.to_string()), "{alerts:?}");

    joel.send(MESSAGE).await.unwrap();
    joel.postfix.refuse(Some(("ann@example.org", "550 5.1.1")));
    joel.last_attempt().await;
    joel.work().await;
    let alerts = logs.alerts();
    assert_eq!(alerts.len(), 1, "{alerts:?}");
    assert!(alerts[0].contains("its job is dead"), "{alerts:?}");

    joel.send(MESSAGE).await.unwrap();
    joel.sql("DELETE FROM jobs").await;
    cleanup::run(&db).await.unwrap();
    let alerts = logs.alerts();
    assert_eq!(alerts.len(), 1, "{alerts:?}");
    assert!(alerts[0].contains("lost their jobs"), "{alerts:?}");
}

/// Once it is committed, and once however often the Device tries. What is refused says nothing.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_devices_send_logs_its_delivery_and_nothing_of_the_message(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let mac = Device::new(&joel).await;
    let again = MESSAGE.replace("Elephant", "Elephant again");
    let ids = [
        mac.draft(MESSAGE.as_bytes()).await,
        mac.draft(again.as_bytes()).await,
    ];
    let before = history(&db).await;
    restore(&db).await;
    let now = history(&db).await;
    let logs = Logs::default();
    let _logging = logs.catch();

    joel.pause().await;
    mac.send(ids[0], MESSAGE.as_bytes()).await;
    joel.allow().await;
    assert!(!logs.text().contains("a Delivery is"), "{}", logs.text());
    mac.act(send_draft(ids[0], MESSAGE.as_bytes(), now)).await;
    let text = logs.text();
    assert!(text.contains("a Delivery is waiting"), "{text}");
    assert_eq!(logs.alerts(), Vec::<String>::new());
    let send = send_draft(ids[1], again.as_bytes(), before);
    let action = Uuid::now_v7();
    for id in [action, action, Uuid::now_v7()] {
        mac.act_as(id, send.clone()).await;
    }

    let later = logs.text();
    let alerts = logs.alerts();
    assert_eq!(alerts.len(), 1, "{alerts:?}");
    assert!(alerts[0].contains("a Delivery is uncertain"), "{alerts:?}");
    let uncertain = "SELECT id FROM deliveries WHERE state = 'uncertain'";
    let uncertain: Uuid = sqlx::query_scalar(uncertain).fetch_one(&db).await.unwrap();
    assert!(alerts[0].contains(&uncertain.to_string()), "{alerts:?}");
    let text = (text + &later).to_lowercase();
    for secret in SECRETS {
        assert!(!text.contains(&secret.to_lowercase()), "{secret}: {text}");
    }
}

/// Neither the report that suppresses an address, the sends refused for it, nor an answer that
/// names it. With all that Sentry gets, as the server sets it up.
#[sqlx::test(migrator = "MIGRATOR")]
async fn neither_the_log_nor_sentry_says_who_is_suppressed(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let mac = Device::new(&joel).await;
    let postfix = Listening::start(&joel).await;
    let ids = [
        mac.draft(MESSAGE.as_bytes()).await,
        mac.draft(MESSAGE.replace("Elephant", "Elk").as_bytes())
            .await,
    ];
    let before = history(&db).await;
    let delivery = joel.send(MESSAGE).await.unwrap();
    joel.work().await;
    let sentry = TestTransport::new();
    let mut options = report::options(Some("https://public@sentry.invalid/1".parse().unwrap()));
    options.transport = Some(Arc::new(sentry.clone()));
    sentry::Hub::current().bind_client(Some(Arc::new(sentry::Client::from(options))));
    let logs = Logs::default();
    let writer = logs.clone();
    let filter = EnvFilter::new("info,posthouse=debug");
    let subscriber = report::subscriber(filter, move || writer.clone());
    let _logging = tracing::subscriber::set_default(subscriber);

    let said = "smtp; 550 5.1.1 <ann@example.org>: Zebra";
    let gone = [
        ("ann@example.org", "5.1.1", said),
        ("ferret@example.net", "5.1.1", said),
    ];
    postfix.bring(&report_on(delivery, &gone)).await;
    let refused = joel.send(MESSAGE).await.unwrap_err();
    assert!(matches!(refused, Refused::Suppressed(_)), "{refused:?}");
    tracing::error!(target: "posthouse_server::deliver", %refused, ?refused, "as if somebody logged it: {refused:?}");
    let result = mac
        .send(ids[1], MESSAGE.replace("Elephant", "Elk").as_bytes())
        .await;
    assert_eq!(result["problem"]["addresses"].as_array().unwrap().len(), 2);
    restore(&db).await;
    history(&db).await;
    mac.act(send_draft(
        ids[1],
        MESSAGE.replace("Elephant", "Elk").as_bytes(),
        before,
    ))
    .await;
    let ann = Which::Address("ann@example.org");
    let acting = Actor::Operator("back".into()).into();
    suppressed::clear(&db, joel.workspace, ann, &acting)
        .await
        .unwrap();

    let events = serde_json::to_string(&sentry.fetch_and_clear_events()).unwrap();
    assert!(events.contains("as if somebody logged it"), "{events}");
    let text = logs.text();
    assert!(text.contains("told the sender"), "{text}");
    for (whose, text) in [("log", text), ("Sentry", events)] {
        // The address of Sentry's own is no secret, and nor are the names of its settings.
        let text = text.to_lowercase();
        for secret in [
            "ann@",
            "example.org",
            "ferret",
            "example.net",
            "zebra",
            "camel",
        ] {
            assert!(!text.contains(secret), "{whose}: {secret}: {text}");
        }
    }
}

/// Nor does what the admin page about them is asked: whoever looks can type an address anywhere.
#[sqlx::test(migrator = "MIGRATOR")]
async fn the_page_of_suppressed_addresses_logs_none(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let ann: Uuid = sqlx::query_scalar(
        "INSERT INTO suppressed_addresses (workspace_id, address) VALUES ($1, 'ann@example.org')
         RETURNING id",
    )
    .bind(joel.workspace)
    .fetch_one(&mut setup(&db).await)
    .await
    .unwrap();
    let workspace = joel.workspace.to_string();
    let logs = Logs::default();
    let _logging = logs.catch();

    for (asked, status) in [("example.com", 200), ("ann@example.org", 422)] {
        let page = open(&db, &format!("/suppressed?workspace={asked}")).await;
        assert_eq!(page.status, status, "{asked}: {}", page.text);
    }
    for (reason, status) in [
        ("ann@example.org wrote", 422),
        ("she is back", 303),
        ("she is back", 409),
    ] {
        let fields = [
            ("workspace", &*workspace),
            ("page", "1"),
            ("reason", reason),
        ];
        let path = format!("/suppressed/{ann}/clear");
        let page = submit(&db, OPERATOR, &path, &fields, Some(ORIGIN)).await;
        assert_eq!(page.status, status, "{reason}: {}", page.text);
    }

    let text = logs.text();
    assert!(text.contains("path=\"/suppressed/{id}/clear\""), "{text}");
    for secret in ["@", "example", "she is back", &ann.to_string()] {
        assert!(!text.contains(secret), "{secret}: {text}");
    }
}

/// What reaches Sentry must say by itself that this one isn't settled as the others are.
#[sqlx::test(migrator = "MIGRATOR")]
async fn the_alert_of_a_send_first_tried_before_a_restore_says_so_in_sentry(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let mac = Device::new(&joel).await;
    let id = mac.draft(MESSAGE.as_bytes()).await;
    let before = history(&db).await;
    restore(&db).await;
    history(&db).await;
    let sentry = TestTransport::new();
    let mut options = report::options(Some("https://public@sentry.invalid/1".parse().unwrap()));
    options.transport = Some(Arc::new(sentry.clone()));
    let client = Arc::new(sentry::Client::from(options));
    sentry::Hub::current().bind_client(Some(client));
    let subscriber = report::subscriber(EnvFilter::new("info"), std::io::sink);
    let _logging = tracing::subscriber::set_default(subscriber);

    mac.act(send_draft(id, MESSAGE.as_bytes(), before)).await;

    let events = sentry.fetch_and_clear_events();
    assert_eq!(events.len(), 1, "{events:?}");
    let event = serde_json::to_string(&events[0]).unwrap();
    let delivery: Uuid = sqlx::query_scalar("SELECT id FROM deliveries")
        .fetch_one(&db)
        .await
        .unwrap();
    for said in [
        "a Device first tried it before a restore",
        "can't rule that out",
        &delivery.to_string(),
        &before.to_string(),
    ] {
        assert!(event.contains(said), "{said}: {event}");
    }
}

/// The server can stop after the send is accepted and before anyone is told. Nothing else would
/// come back to it, though the sender's app shows it as sent.
#[sqlx::test(migrator = "MIGRATOR")]
async fn joel_is_told_again_each_day_of_a_send_from_before_a_restore(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let mac = Device::new(&joel).await;
    let id = mac.draft(MESSAGE.as_bytes()).await;
    let before = history(&db).await;
    restore(&db).await;
    history(&db).await;
    let logs = Logs::default();
    let _logging = logs.catch();
    mac.act(send_draft(id, MESSAGE.as_bytes(), before)).await;
    assert_eq!(logs.alerts().len(), 1);
    let clean_up = async || {
        cleanup::run(&db).await.unwrap();
        logs.alerts()
    };
    assert_eq!(clean_up().await, Vec::<String>::new());

    joel.sql("UPDATE deliveries SET doubt_alerted_at = NULL")
        .await;
    let alerts = clean_up().await;
    assert_eq!(alerts.len(), 1, "{alerts:?}");
    assert!(alerts[0].contains("before a restore"), "{alerts:?}");
    assert_eq!(clean_up().await, Vec::<String>::new());

    let a_day = "UPDATE deliveries SET doubt_alerted_at = doubt_alerted_at - interval '1 day'";
    joel.sql(a_day).await;
    assert_eq!(clean_up().await.len(), 1);
    let delivery = sqlx::query_scalar("SELECT id FROM deliveries")
        .fetch_one(&db)
        .await
        .unwrap();
    assert!(joel.settle(delivery, 1, Settle::NotSent).await);
    joel.sql(a_day).await;
    assert_eq!(clean_up().await, Vec::<String>::new());
}

/// Not one for each Delivery, nor one each time the server starts.
#[sqlx::test(migrator = "MIGRATOR")]
async fn joel_is_told_once_of_a_restore_and_how_many_deliveries_are_uncertain(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    for _ in 0..3 {
        joel.send(MESSAGE).await.unwrap();
    }
    let logs = Logs::default();
    let _logging = logs.catch();

    restore(&db).await;
    history(&db).await;
    history(&db).await;
    joel.send(MESSAGE).await.unwrap();
    joel.make_due().await;
    while joel.work().await.is_some() {}

    let alerts = logs.alerts();
    assert_eq!(alerts.len(), 1, "{alerts:?}");
    assert!(
        alerts[0].contains("the database was restored"),
        "{alerts:?}"
    );
    assert!(alerts[0].contains("uncertain=3"), "{alerts:?}");
}

const FAILED: &str = "on record as failed";
const TWICE: &str = "may have gone twice";

/// Each says only what is so. Nothing here is known to be taken yet.
#[sqlx::test(migrator = "MIGRATOR")]
async fn joel_is_told_when_postfix_had_one_that_failed_or_went_again(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let postfix = Listening::start(&joel).await;
    let logs = Logs::default();
    let _logging = logs.catch();
    let cases = [
        // Its state, the handover it is at, the one Postfix reports on, and what Joel is told.
        ("failed", 1, 1, Some(FAILED)),
        ("failed", 1, 2, Some(FAILED)),
        ("handed_over", 1, 1, None),
        ("handed_over", 2, 1, Some(TWICE)),
        ("handed_over", 1, 2, None),
        ("handing_over", 1, 1, None),
        ("handing_over", 2, 1, Some(TWICE)),
        ("handing_over", 2, 3, Some(TWICE)),
        ("uncertain", 2, 1, Some(TWICE)),
        ("uncertain", 1, 2, None),
        ("waiting", 2, 1, None),
        ("waiting", 1, 2, None),
    ];
    for (state, at, reported, told) in cases {
        let delivery = joel.send(MESSAGE).await.unwrap();
        sqlx::query("UPDATE deliveries SET state = $2, handovers = $3 WHERE id = $1")
            .bind(delivery)
            .bind(state)
            .bind(at)
            .execute(&db)
            .await
            .unwrap();
        let id = format!("{delivery}:{reported}");

        postfix.bring(&postfix_report(&id, &id, &[])).await;

        let alerts = logs.alerts();
        assert_eq!(
            alerts.len(),
            usize::from(told.is_some()),
            "{state} {at} {reported}: {alerts:?}"
        );
        assert!(
            alerts.iter().all(|alert| alert.contains(told.unwrap())),
            "{alerts:?}"
        );
    }
}

/// Postfix's report that it gave up on this recipient at this handover.
fn gave_up(delivery: Uuid, handover: i32, address: &str) -> String {
    let id = format!("{delivery}:{handover}");
    postfix_report(&id, &id, &[(address, "5.1.1", "smtp; 550 5.1.1 No")])
}

/// A Delivery whose first handover's answer was lost, which Joel has resent.
async fn resent(joel: &Sender) -> Uuid {
    let delivery = joel.send(MESSAGE).await.unwrap();
    joel.postfix.on_data(OnData::CloseAfter);
    joel.work().await;
    assert!(joel.settle(delivery, 1, Settle::Resend).await);
    delivery
}

/// Postfix took the first, and refused the second for now, so one copy went.
/// It gives up on two people at different times, and brings one report twice.
#[sqlx::test(migrator = "MIGRATOR")]
async fn joel_isnt_told_of_two_copies_when_one_handover_is_reported_again(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let postfix = Listening::start(&joel).await;
    let logs = Logs::default();
    let _logging = logs.catch();
    let delivery = resent(&joel).await;
    joel.postfix.on_data(OnData::Reply("451 4.3.0 Later"));
    joel.work_again().await;
    assert_eq!(joel.state(delivery).await, "waiting");
    logs.alerts();

    let ann = gave_up(delivery, 1, "ann@example.org");
    let ferret = gave_up(delivery, 1, "ferret@example.net");
    for report in [&ann, &ferret, &ferret] {
        assert_eq!(postfix.bring(report).await, "250 2.0.0 Delivered");
        assert_eq!(logs.alerts(), Vec::<String>::new());
    }
    assert_eq!(joel.state(delivery).await, "handed_over");
}

/// Postfix takes both, and the report of the first comes while it is given the
/// second.
#[sqlx::test(migrator = "MIGRATOR")]
async fn joel_is_told_once_of_each_handover_that_makes_two_copies(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let postfix = Listening::start(&joel).await;
    let logs = Logs::default();
    let _logging = logs.catch();
    let delivery = resent(&joel).await;
    joel.postfix.on_data(OnData::Hold(TAKEN));
    let second = joel.start();
    joel.postfix.until_handed(2).await;
    logs.alerts();
    let ann = gave_up(delivery, 1, "ann@example.org");

    postfix.bring(&ann).await;
    let alerts = logs.alerts();
    assert!(alerts.len() == 1 && alerts[0].contains(TWICE), "{alerts:?}");
    joel.postfix.go_on();
    second.await.unwrap();
    // It may have; now it has.
    let alerts = logs.alerts();
    assert!(alerts.len() == 1 && alerts[0].contains(TWICE), "{alerts:?}");

    let ferret = gave_up(delivery, 1, "ferret@example.net");
    let of_the_second = gave_up(delivery, 2, "ann@example.org");
    for report in [&ann, &ferret, &of_the_second, &of_the_second] {
        postfix.bring(report).await;
        assert_eq!(logs.alerts(), Vec::<String>::new());
    }
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn joel_is_told_once_that_postfix_had_one_he_closed_as_not_sent(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let postfix = Listening::start(&joel).await;
    let logs = Logs::default();
    let _logging = logs.catch();
    let delivery = joel.send(MESSAGE).await.unwrap();
    joel.postfix.on_data(OnData::CloseAfter);
    joel.work().await;
    assert!(joel.settle(delivery, 1, Settle::NotSent).await);
    logs.alerts();
    let ann = gave_up(delivery, 1, "ann@example.org");
    let ferret = gave_up(delivery, 1, "ferret@example.net");

    postfix.bring(&ann).await;
    let alerts = logs.alerts();
    assert!(
        alerts.len() == 1 && alerts[0].contains(FAILED),
        "{alerts:?}"
    );
    for report in [&ann, &ferret] {
        postfix.bring(report).await;
        assert_eq!(logs.alerts(), Vec::<String>::new());
    }
    assert_eq!(joel.state(delivery).await, "failed");
}

/// A Review stops mail only where there can be some, so only that is worth an email.
#[sqlx::test(migrator = "MIGRATOR")]
async fn joel_is_told_once_of_a_review_that_stops_a_domains_mail(db: PgPool) {
    let logs = Logs::default();
    let _logging = logs.catch();
    let stand_ins = StandIns::default();
    let id = verified_by_a_check(&db, &stand_ins, "example.com").await;
    reviews::open(&db, Reason::NewDomain).await;
    reviews::open(&db, Reason::AgeUnknown).await;
    let text = logs.text();
    assert_eq!(text.matches("a domain needs a review").count(), 2, "{text}");
    assert_eq!(logs.alerts(), Vec::<String>::new());

    // Its Domain becomes Sending-ready, drops back, and does again.
    stand_ins
        .records
        .txt("example.com", "v=spf1 include:_spf.posthousemail.net ~all");
    stand_ins
        .records
        .txt("_dmarc.example.com", "v=DMARC1; p=none");
    stand_ins.records.dkim_cnames("example.com", id);
    run_check(&db, &stand_ins, id).await;
    let alerts = logs.alerts();
    assert_eq!(alerts.len(), 1, "{alerts:?}");
    assert!(alerts[0].contains("example.com"), "{alerts:?}");
    sqlx::query("UPDATE domains SET stage = 'verified'")
        .execute(&mut common::setup(&db).await)
        .await
        .unwrap();
    run_check(&db, &stand_ins, id).await;
    let stage: String = sqlx::query_scalar("SELECT stage FROM domains")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(stage, "sending_ready");
    assert_eq!(logs.alerts(), Vec::<String>::new());

    // One that opens now is told of at once, and only then.
    reviews::open(&db, Reason::DblUnknown).await;
    let alerts = logs.alerts();
    assert_eq!(alerts.len(), 1, "{alerts:?}");
    assert!(alerts[0].contains("a domain needs a review"), "{alerts:?}");
    run_check(&db, &stand_ins, id).await;
    assert_eq!(logs.alerts(), Vec::<String>::new());
}
