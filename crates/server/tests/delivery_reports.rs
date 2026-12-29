//! Telling the sender when a Delivery fails (docs/sending-mail.md): by the
//! outbound Postfix's own report, or by one the server writes.

mod common;

use axum::body::Body;
use bytes::Bytes;
use common::mail::{delete_message, give_access, label, member, restore};
use common::postfix::OnData;
use common::reports::{Failed, Listening, NO_SUCH, postfix_report, report_on};
use common::sender::{FROM, MESSAGE, Sender};
use common::{mail, request, send, signed_in_user};
use posthouse_server::audit::Actor;
use posthouse_server::db::MIGRATOR;
use posthouse_server::deliver::{self, Settle};
use posthouse_server::ingest::{Ingest, Outcome};
use posthouse_server::jobs::Ran;
use posthouse_server::{history, sending};
use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

const ANN_IS_UNKNOWN: Failed<'static> = ("ann@example.org", "5.1.1", NO_SUCH);

const MAKE_DUE: &str = "UPDATE jobs SET run_at = now()";

/// A Message in the sender's Mailbox that isn't the one sent.
#[derive(Debug, sqlx::FromRow)]
struct Report {
    id: Uuid,
    thread_id: Uuid,
    raw_hash: Vec<u8>,
    read: bool,
    labels: Vec<String>,
}

/// Every Message in Joel's Mailbox but those he sent, oldest first.
async fn reports(joel: &Sender) -> Vec<Report> {
    sqlx::query_as(
        "SELECT m.id, m.thread_id, m.raw_hash, m.read, array_agg(l.role) AS labels
         FROM messages m
         JOIN message_labels ml ON ml.mailbox_id = m.mailbox_id AND ml.message_id = m.id
         JOIN labels l ON l.mailbox_id = ml.mailbox_id AND l.id = ml.label_id
         WHERE m.mailbox_id = $1
         GROUP BY m.mailbox_id, m.id
         HAVING NOT 'sent' = ANY(array_agg(l.role))
         ORDER BY m.id",
    )
    .bind(joel.mailbox)
    .fetch_all(&joel.db)
    .await
    .unwrap()
}

/// The one report there is.
async fn report(joel: &Sender) -> Report {
    let mut reports = reports(joel).await;
    assert_eq!(reports.len(), 1, "{reports:?}");
    reports.remove(0)
}

/// The Message a Delivery sent, and its Thread.
async fn sent(joel: &Sender, delivery: Uuid) -> (Uuid, Uuid) {
    sqlx::query_as(
        "SELECT m.id, m.thread_id FROM deliveries d
         JOIN messages m ON m.mailbox_id = d.mailbox_id AND m.id = d.message_id
         WHERE d.id = $1",
    )
    .bind(delivery)
    .fetch_one(&joel.db)
    .await
    .unwrap()
}

async fn raw(joel: &Sender, report: &Report) -> String {
    let storage = joel.stand_ins.storage();
    let mut conn = joel.db.acquire().await.unwrap();
    let key = storage.key(&mut conn, joel.workspace).await.unwrap();
    let stored = storage
        .find(&key.unwrap(), &report.raw_hash[..].try_into().unwrap())
        .await
        .unwrap()
        .unwrap();
    String::from_utf8(storage.read(&stored, 0..stored.len()).await.unwrap()).unwrap()
}

/// Each recipient on record as failed: its address, status and reply code.
async fn failed(db: &PgPool) -> Vec<(String, String, Option<i16>)> {
    sqlx::query_as("SELECT recipient, status, reply_code FROM failed_recipients ORDER BY recipient")
        .fetch_all(db)
        .await
        .unwrap()
}

async fn count(db: &PgPool, sql: &'static str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(db).await.unwrap()
}

/// A Delivery Postfix has, at a Domain that is only Sending-ready.
async fn handed_over(db: &PgPool) -> (Sender, Uuid) {
    let joel = Sender::allowed(db).await;
    let delivery = joel.send(MESSAGE).await.unwrap();
    joel.work().await;
    assert_eq!(joel.state(delivery).await, "handed_over");
    (joel, delivery)
}

/// A Delivery Postfix refused to take, whose job has died.
async fn failed_before_postfix_had_it(db: &PgPool) -> (Sender, Uuid) {
    let joel = Sender::allowed(db).await;
    let delivery = joel.send(MESSAGE).await.unwrap();
    joel.postfix.refuse(Some(("bob@example.org", "550 5.1.1")));
    joel.last_attempt().await;
    joel.work().await;
    assert_eq!(joel.state(delivery).await, "failed");
    (joel, delivery)
}

async fn uncertain(db: &PgPool) -> (Sender, Uuid) {
    let joel = Sender::allowed(db).await;
    let delivery = joel.send(MESSAGE).await.unwrap();
    joel.postfix.on_data(OnData::CloseAfter);
    joel.work().await;
    assert_eq!(joel.state(delivery).await, "uncertain");
    (joel, delivery)
}

fn finished(ran: Option<Ran>) -> bool {
    matches!(ran, Some(Ran::Finished(_)))
}

// Postfix's own reports.

#[sqlx::test(migrator = "MIGRATOR")]
async fn postfixs_report_reaches_a_domain_that_is_only_sending_ready(db: PgPool) {
    let (joel, delivery) = handed_over(&db).await;
    let postfix = Listening::start(&joel).await;
    let said = report_on(delivery, &[ANN_IS_UNKNOWN]);

    let answer = postfix.bring(&said).await;

    assert_eq!(answer, "250 2.0.0 Delivered");
    let report = report(&joel).await;
    assert_eq!(report.labels, ["inbox"]);
    assert!(!report.read);
    assert_eq!(report.thread_id, sent(&joel, delivery).await.1);
    assert_eq!(raw(&joel, &report).await, said);
}

/// The ID that ties a report to its Delivery goes with the envelope.
#[sqlx::test(migrator = "MIGRATOR")]
async fn postfix_is_told_the_deliverys_id_with_its_envelope(db: PgPool) {
    let (joel, delivery) = handed_over(&db).await;

    let mail = &joel.postfix.handed()[0].mail;

    let id = format!("ENVID={delivery}:1");
    assert!(mail.split(' ').any(|param| param == id), "{mail}");
}

/// Postfix gives up on one recipient at once, and on another days later. The
/// third got the message.
#[sqlx::test(migrator = "MIGRATOR")]
async fn only_the_recipients_that_failed_are_recorded(db: PgPool) {
    let (joel, delivery) = handed_over(&db).await;
    let postfix = Listening::start(&joel).await;

    postfix.bring(&report_on(delivery, &[ANN_IS_UNKNOWN])).await;
    assert_eq!(
        failed(&db).await,
        [("ann@example.org".into(), "5.1.1".into(), Some(550))]
    );
    // In another case, and with no reply from another server to go by.
    let expired = (
        "Bob@Example.org",
        "4.4.1",
        "X-Postfix; connection timed out",
    );
    postfix.bring(&report_on(delivery, &[expired])).await;

    assert_eq!(
        failed(&db).await,
        [
            ("ann@example.org".into(), "5.1.1".into(), Some(550)),
            ("bob@example.org".into(), "4.4.1".into(), None)
        ]
    );
    let thread = sent(&joel, delivery).await.1;
    let threads: Vec<Uuid> = reports(&joel).await.iter().map(|r| r.thread_id).collect();
    assert_eq!(threads, [thread, thread]);
}

/// Postfix brings a report again when the server's answer is lost, even once
/// its reader has deleted it.
#[sqlx::test(migrator = "MIGRATOR")]
async fn postfixs_report_is_filed_once_however_often_it_comes(db: PgPool) {
    let (joel, delivery) = handed_over(&db).await;
    let postfix = Listening::start(&joel).await;
    let said = report_on(delivery, &[ANN_IS_UNKNOWN]);

    for _ in 0..2 {
        assert_eq!(postfix.bring(&said).await, "250 2.0.0 Delivered");
    }
    let filed = report(&joel).await;
    delete_message(&db, joel.mailbox, filed.id).await;
    assert_eq!(postfix.bring(&said).await, "250 2.0.0 Delivered");

    assert_eq!(reports(&joel).await.len(), 0);
    assert_eq!(failed(&db).await.len(), 1);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn postfix_keeps_a_report_that_cant_be_filed(db: PgPool) {
    let (joel, delivery) = handed_over(&db).await;
    let postfix = Listening::start(&joel).await;
    let said = report_on(delivery, &[ANN_IS_UNKNOWN]);
    joel.sql(FAIL_TO_FILE).await;
    assert!(postfix.bring(&said).await.starts_with("451 "));
    assert_eq!(count(&db, "SELECT count(*) FROM delivery_reports").await, 0);

    joel.sql("DROP TRIGGER fail_file ON messages").await;
    assert_eq!(postfix.bring(&said).await, "250 2.0.0 Delivered");

    report(&joel).await;
}

/// Makes the database refuse to store a report's Message, the last thing but
/// its Label that filing it writes.
const FAIL_TO_FILE: &str = "
    CREATE FUNCTION fail_file() RETURNS trigger LANGUAGE plpgsql AS
        $$ BEGIN RAISE EXCEPTION 'it cannot be filed'; END $$;
    CREATE TRIGGER fail_file AFTER INSERT ON messages FOR EACH ROW EXECUTE FUNCTION fail_file();";

/// A recipient has the Delivery's ID, so it can write a perfect copy of a
/// report. All it can do is send that to port 25, as anyone can.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_forged_report_sent_to_port_25_is_ordinary_mail(db: PgPool) {
    let (joel, delivery) = handed_over(&db).await;
    let forged = report_on(delivery, &[ANN_IS_UNKNOWN]);

    let ingest = Ingest::new(db.clone(), joel.stand_ins.storage());
    let outcomes = ingest.deliver(Bytes::from(forged), &[FROM.into()]).await;

    assert_eq!(outcomes, [Outcome::Delivered]);
    let arrived = report(&joel).await;
    assert_ne!(arrived.thread_id, sent(&joel, delivery).await.1);
    assert_eq!(count(&db, "SELECT count(*) FROM delivery_reports").await, 0);
    assert_eq!(failed(&db).await, []);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn mail_with_a_sender_is_refused_where_reports_come(db: PgPool) {
    let (joel, delivery) = handed_over(&db).await;
    let postfix = Listening::start(&joel).await;

    let said = report_on(delivery, &[ANN_IS_UNKNOWN]);
    postfix.bring_from("mallory@example.org", &said).await;

    assert_eq!(reports(&joel).await.len(), 0);
}

/// What another server says when it refuses a recipient is in the report, and
/// so is the message, with whatever anyone wrote in it. Neither can name
/// another Delivery.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_report_is_tied_only_to_the_delivery_postfix_was_told_of(db: PgPool) {
    let (joel, delivery) = handed_over(&db).await;
    let other = joel
        .send(&MESSAGE.replace("Lunch", "Dinner"))
        .await
        .unwrap();
    joel.work().await;
    let postfix = Listening::start(&joel).await;
    let said = format!(
        "smtp; 550 5.1.1 No\r\n    Original-Envelope-Id: {other}:1\r\n    \
         Final-Recipient: rfc822; bob@example.org"
    );

    let report = postfix_report(
        &format!("{delivery}:1"),
        &format!("{other}:1"),
        &[("ann@example.org", "5.1.1", &said)],
    );
    postfix.bring(&report).await;

    let filed = self::report(&joel).await;
    assert_eq!(filed.thread_id, sent(&joel, delivery).await.1);
    assert_ne!(filed.thread_id, sent(&joel, other).await.1);
    assert_eq!(
        failed(&db).await,
        [("ann@example.org".into(), "5.1.1".into(), Some(550))]
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn postfix_keeps_a_report_that_names_no_delivery(db: PgPool) {
    let (joel, delivery) = handed_over(&db).await;
    let postfix = Listening::start(&joel).await;

    let id = format!("{delivery}:1");
    let answer = postfix
        .bring(&postfix_report("something-else", &id, &[ANN_IS_UNKNOWN]))
        .await;

    assert!(answer.starts_with("451 "), "{answer}");
    assert_eq!(reports(&joel).await.len(), 0);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_report_about_a_delivery_that_is_gone_is_dropped(db: PgPool) {
    let (joel, _) = handed_over(&db).await;
    let postfix = Listening::start(&joel).await;

    let answer = postfix
        .bring(&report_on(Uuid::new_v4(), &[ANN_IS_UNKNOWN]))
        .await;

    assert_eq!(answer, "250 2.0.0 Delivered");
    assert_eq!(reports(&joel).await.len(), 0);
}

/// Postfix can't give up on a message it never had.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_report_settles_a_delivery_that_is_uncertain(db: PgPool) {
    let (joel, delivery) = uncertain(&db).await;
    let postfix = Listening::start(&joel).await;

    postfix.bring(&report_on(delivery, &[ANN_IS_UNKNOWN])).await;

    assert_eq!(joel.state(delivery).await, "handed_over");
    assert!(!joel.settle(delivery, 1, Settle::NotSent).await);
    assert_eq!(joel.work().await, None);
    report(&joel).await;
}

/// Postfix's report that it gave up on Ann at this handover.
fn report_at(delivery: Uuid, handover: i32) -> String {
    let id = format!("{delivery}:{handover}");
    postfix_report(&id, &id, &[ANN_IS_UNKNOWN])
}

async fn handovers(joel: &Sender, delivery: Uuid) -> i32 {
    sqlx::query_scalar("SELECT handovers FROM deliveries WHERE id = $1")
        .bind(delivery)
        .fetch_one(&joel.db)
        .await
        .unwrap()
}

/// Postfix took the first handover, and its answer was lost. Joel resends it,
/// and Postfix refuses the second for now.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_report_of_an_earlier_handover_stops_one_that_waits_to_go_again(db: PgPool) {
    let (joel, delivery) = uncertain(&db).await;
    assert!(joel.settle(delivery, 1, Settle::Resend).await);
    joel.postfix.on_data(OnData::Reply("451 4.3.0 Later"));
    joel.work_again().await;
    assert_eq!(joel.state(delivery).await, "waiting");
    joel.postfix.on_data(OnData::Take);
    let given = joel.postfix.handed().len();

    let postfix = Listening::start(&joel).await;
    postfix.bring(&report_at(delivery, 1)).await;
    assert!(finished(Some(joel.work_again().await)));

    assert_eq!(joel.state(delivery).await, "handed_over");
    assert_eq!(handovers(&joel, delivery).await, 2);
    assert_eq!(joel.postfix.handed().len(), given);
    report(&joel).await;
}

/// The report of the first comes while Postfix is being given the second, which
/// it then answers so.
async fn a_report_while_a_second_is_handed_over(
    db: &PgPool,
    joel: Sender,
    delivery: Uuid,
    at: i32,
) {
    assert!(joel.settle(delivery, 1, Settle::Resend).await);
    for answer in ["451 4.3.0 Later", "not an answer"] {
        joel.sql("UPDATE deliveries SET state = 'waiting', handovers = 1")
            .await;
        joel.sql("DELETE FROM jobs").await;
        posthouse_server::deliver::queue_missing(db).await.unwrap();
        let given = joel.postfix.handed().len();
        joel.postfix.on_data(OnData::Hold(answer));
        let second = joel.start();
        joel.postfix.until_handed(given + 1).await;
        assert_eq!(joel.state(delivery).await, "handing_over");

        let postfix = Listening::start(&joel).await;
        postfix.bring(&report_at(delivery, at)).await;
        joel.postfix.go_on();
        assert!(finished(second.await.unwrap()));

        assert_eq!(joel.state(delivery).await, "handed_over", "{answer}");
        assert_eq!(handovers(&joel, delivery).await, 2);
        assert_eq!(joel.work().await, None, "{answer}");
    }
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_second_handover_that_fails_cant_undo_the_firsts_report(db: PgPool) {
    let (joel, delivery) = uncertain(&db).await;
    a_report_while_a_second_is_handed_over(&db, joel, delivery, 1).await;
}

/// A backup has the Delivery waiting, never handed over. After it was made,
/// Postfix refused the first handover for now, and took the second.
async fn restored(db: &PgPool) -> (Sender, Uuid) {
    let joel = Sender::allowed(db).await;
    let delivery = joel.send(MESSAGE).await.unwrap();
    restore(db).await;
    sending::turn_on(db, "restored").await.unwrap();
    assert_eq!(joel.state(delivery).await, "uncertain");
    assert_eq!(handovers(&joel, delivery).await, 1);
    (joel, delivery)
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn after_a_restore_a_report_settles_a_delivery_by_a_handover_it_doesnt_know(db: PgPool) {
    let (joel, delivery) = restored(&db).await;
    let postfix = Listening::start(&joel).await;

    postfix.bring(&report_at(delivery, 2)).await;

    assert_eq!(joel.state(delivery).await, "handed_over");
    assert_eq!(handovers(&joel, delivery).await, 2);
    assert!(!joel.settle(delivery, 1, Settle::Resend).await);
    report(&joel).await;
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn after_a_restore_a_report_stops_a_resend_that_hasnt_gone_yet(db: PgPool) {
    let (joel, delivery) = restored(&db).await;
    assert!(joel.settle(delivery, 1, Settle::Resend).await);
    let postfix = Listening::start(&joel).await;

    postfix.bring(&report_at(delivery, 2)).await;
    assert!(finished(Some(joel.work_again().await)));

    assert_eq!(joel.state(delivery).await, "handed_over");
    assert_eq!(joel.postfix.handed(), []);
}

/// The resend uses the number 2 again, so the report of the one from before the
/// restore has its name.
#[sqlx::test(migrator = "MIGRATOR")]
async fn after_a_restore_a_report_with_a_resends_own_number_settles_it_for_good(db: PgPool) {
    let (joel, delivery) = restored(&db).await;
    a_report_while_a_second_is_handed_over(&db, joel, delivery, 2).await;
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn after_a_restore_one_closed_as_not_sent_stays_failed_when_a_report_comes(db: PgPool) {
    let (joel, delivery) = restored(&db).await;
    assert!(joel.settle(delivery, 1, Settle::NotSent).await);
    while joel.work().await.is_some() {}
    let postfix = Listening::start(&joel).await;

    postfix.bring(&report_at(delivery, 2)).await;

    assert_eq!(joel.state(delivery).await, "failed");
    // Joel's, and then Postfix's, which names only who it gave up on.
    assert_eq!(reports(&joel).await.len(), 2);
    assert_eq!(failed(&db).await.len(), 1);
}

// The server's own reports.

#[sqlx::test(migrator = "MIGRATOR")]
async fn failing_before_postfix_has_it_tells_the_sender_who_didnt_get_it(db: PgPool) {
    let (joel, delivery) = failed_before_postfix_had_it(&db).await;

    assert!(finished(joel.work().await));

    let report = report(&joel).await;
    assert_eq!(report.labels, ["inbox"]);
    assert!(!report.read);
    assert_eq!(report.thread_id, sent(&joel, delivery).await.1);
    let raw = raw(&joel, &report).await;
    let everyone = "    ann@example.org\r\n    bob@example.org\r\n    cat@example.net\r\n";
    for said in ["Your message wasn't sent.", everyone, "\"Lunch\""] {
        assert!(raw.contains(said), "{said}: {raw}");
    }
    // Only a report from Postfix says that an address is at fault.
    assert_eq!(failed(&db).await, []);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn failing_after_5_days_tells_the_sender(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let delivery = joel.send(MESSAGE).await.unwrap();
    joel.waited(delivery, "5 days").await;
    joel.work().await;
    assert_eq!(joel.state(delivery).await, "failed");

    assert!(finished(joel.work().await));

    let report = report(&joel).await;
    assert!(raw(&joel, &report).await.contains("wasn't sent"));
}

/// He may have had no log to check, so it isn't said for certain.
#[sqlx::test(migrator = "MIGRATOR")]
async fn closing_an_uncertain_delivery_as_not_sent_tells_the_sender(db: PgPool) {
    let (joel, delivery) = uncertain(&db).await;
    assert_eq!(joel.work().await, None);
    assert_eq!(reports(&joel).await.len(), 0);

    assert!(joel.settle(delivery, 1, Settle::NotSent).await);
    assert!(finished(joel.work().await));

    let report = report(&joel).await;
    assert_eq!(report.labels, ["inbox"]);
    assert_eq!(report.thread_id, sent(&joel, delivery).await.1);
    let raw = raw(&joel, &report).await;
    let everyone = "    ann@example.org\r\n    bob@example.org\r\n    cat@example.net\r\n";
    for said in ["As far as we can tell", "can't be certain", everyone] {
        assert!(raw.contains(said), "{said}: {raw}");
    }
    assert!(!raw.contains("wasn't sent"), "{raw}");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn closing_an_uncertain_delivery_as_sent_tells_nobody(db: PgPool) {
    let (joel, delivery) = uncertain(&db).await;

    assert!(joel.settle(delivery, 1, Settle::Sent).await);

    assert_eq!(joel.work().await, None);
    assert_eq!(reports(&joel).await.len(), 0);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn the_job_run_twice_makes_one_report(db: PgPool) {
    let (joel, _) = failed_before_postfix_had_it(&db).await;
    joel.sql("CREATE TABLE again AS SELECT kind, payload FROM jobs WHERE dead_at IS NULL")
        .await;
    assert!(finished(joel.work().await));
    let first = report(&joel).await;

    // What it says would differ now, since the message is gone.
    joel.sql("INSERT INTO jobs (kind, payload) SELECT kind, payload FROM again")
        .await;
    joel.sql("DELETE FROM messages WHERE subject = 'Lunch'")
        .await;
    assert!(finished(joel.work().await));

    assert_eq!(report(&joel).await.id, first.id);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn stopped_between_the_report_and_the_jobs_end_it_makes_no_second(db: PgPool) {
    let (joel, _) = failed_before_postfix_had_it(&db).await;
    joel.sql(
        "CREATE FUNCTION fail_commit() RETURNS trigger LANGUAGE plpgsql AS
             $$ BEGIN RAISE EXCEPTION 'the last commit fails'; END $$;
         CREATE CONSTRAINT TRIGGER fail_commit AFTER DELETE ON jobs
             DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION fail_commit();",
    )
    .await;
    assert!(matches!(joel.work().await, Some(Ran::Failed { .. })));
    let first = report(&joel).await;

    joel.sql("DROP TRIGGER fail_commit ON jobs").await;
    joel.sql(MAKE_DUE).await;
    assert!(finished(joel.work().await));

    assert_eq!(report(&joel).await.id, first.id);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn stopped_before_the_report_is_filed_it_makes_it_the_next_time(db: PgPool) {
    let (joel, _) = failed_before_postfix_had_it(&db).await;
    joel.sql(FAIL_TO_FILE).await;
    assert!(matches!(joel.work().await, Some(Ran::Failed { .. })));
    assert_eq!(reports(&joel).await.len(), 0);

    joel.sql("DROP TRIGGER fail_file ON messages").await;
    joel.sql(MAKE_DUE).await;
    assert!(finished(joel.work().await));

    report(&joel).await;
}

/// If the job that tells the sender can't be queued, the Delivery hasn't failed
/// yet either.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_delivery_never_fails_without_its_report_to_come(db: PgPool) {
    let (joel, delivery) = uncertain(&db).await;
    joel.sql(
        "ALTER TABLE jobs ADD CONSTRAINT none_to_report CHECK (kind <> 'report-failure') NOT VALID",
    )
    .await;

    let acting = Actor::Operator("x".into()).into();
    let settled = deliver::settle(&db, delivery, 1, Settle::NotSent, None, &acting).await;

    assert!(settled.is_err());
    assert_eq!(joel.state(delivery).await, "uncertain");

    let waiting = joel.send(MESSAGE).await.unwrap();
    joel.waited(waiting, "5 days").await;
    joel.work().await;
    assert_eq!(joel.state(waiting).await, "waiting");
}

// Both kinds.

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_report_about_a_deleted_message_starts_a_thread(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let postfix = Listening::start(&joel).await;
    let given_up = joel.send(MESSAGE).await.unwrap();
    joel.work().await;
    let refused = joel
        .send(&MESSAGE.replace("Lunch", "Dinner"))
        .await
        .unwrap();
    joel.waited(refused, "5 days").await;
    joel.work().await;
    let mut threads = Vec::new();
    for delivery in [given_up, refused] {
        let (message, thread) = sent(&joel, delivery).await;
        delete_message(&db, joel.mailbox, message).await;
        threads.push(thread);
    }

    postfix.bring(&report_on(given_up, &[ANN_IS_UNKNOWN])).await;
    assert!(finished(joel.work().await));

    let reports = reports(&joel).await;
    assert_eq!(reports.len(), 2);
    for report in &reports {
        assert_eq!(report.labels, ["inbox"]);
        assert!(!threads.contains(&report.thread_id));
    }
    assert_ne!(reports[0].thread_id, reports[1].thread_id);
    assert!(raw(&joel, &reports[1]).await.contains("ann@example.org"));
}

/// The person marked the message as Junk. Mail that comes later never joins its Thread.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_report_about_a_message_in_junk_starts_a_thread(db: PgPool) {
    let (joel, delivery) = handed_over(&db).await;
    let postfix = Listening::start(&joel).await;
    joel.sql("UPDATE threads SET junk = true").await;

    let answer = postfix.bring(&report_on(delivery, &[ANN_IS_UNKNOWN])).await;

    assert_eq!(answer, "250 2.0.0 Delivered");
    let report = report(&joel).await;
    assert_ne!(report.thread_id, sent(&joel, delivery).await.1);
    assert_eq!(report.labels, ["inbox"]);
    let own = "SELECT count(*) FROM threads WHERE NOT junk";
    assert_eq!(count(&db, own).await, 1);
}

/// Undone or marked as not Junk, the Action is the same.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_report_taken_out_of_junk_goes_back_to_the_message_it_is_about(db: PgPool) {
    let (joel, delivery) = handed_over(&db).await;
    let postfix = Listening::start(&joel).await;
    postfix.bring(&report_on(delivery, &[ANN_IS_UNKNOWN])).await;
    let junk = label(&db, joel.mailbox, "Junk", Some("junk")).await;
    let (app, user, token) = signed_in_user(&db).await;
    member(&db, joel.workspace, user).await;
    give_access(&db, joel.workspace, joel.mailbox, user).await;
    let swap = async |message: Uuid, add: Uuid, remove: Uuid| {
        let batch = json!({ "history": mail::history(&db).await, "actions": [{
            "id": Uuid::now_v7(), "type": "change_labels",
            "message_ids": [message], "add": [add], "remove": [remove]
        }] });
        let request = request("POST", &format!("/v1/mailboxes/{}/actions", joel.mailbox))
            .header("authorization", format!("Bearer {token}"))
            .header("content-type", "application/json")
            .body(Body::from(batch.to_string()))
            .unwrap();
        let response = send(&app, request).await;
        assert_eq!(response.body["results"][0]["status"], "applied");
    };
    let filed = report(&joel).await;
    let (message, thread) = sent(&joel, delivery).await;

    swap(filed.id, junk, joel.inbox).await;
    assert_ne!(report(&joel).await.thread_id, thread);
    swap(filed.id, joel.inbox, junk).await;

    assert_eq!(report(&joel).await.thread_id, thread);
    assert_eq!(count(&db, "SELECT count(*) FROM threads").await, 1);

    // While the message it is about is in Junk itself, it starts a Thread.
    swap(filed.id, junk, joel.inbox).await;
    swap(message, junk, joel.inbox).await;
    swap(filed.id, joel.inbox, junk).await;
    let own = report(&joel).await.thread_id;
    assert_ne!(own, sent(&joel, delivery).await.1);
    let genuine = "SELECT count(*) FROM threads WHERE NOT junk";
    assert_eq!(count(&db, genuine).await, 1);
}

/// It is filed, never sent, so nothing about it can fail. It says that no
/// person wrote it, and that there is nobody to answer.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_report_is_never_answered_with_another(db: PgPool) {
    let (joel, _) = failed_before_postfix_had_it(&db).await;
    assert!(finished(joel.work().await));

    let raw = raw(&joel, &report(&joel).await).await;
    assert!(raw.starts_with("Return-Path: <>\r\n"), "{raw}");
    assert!(
        raw.contains("\r\nAuto-Submitted: auto-replied\r\n"),
        "{raw}"
    );
    assert_eq!(joel.work().await, None);
    assert_eq!(count(&db, "SELECT count(*) FROM deliveries").await, 1);
    assert_eq!(joel.postfix.handed(), []);
}

/// A restore makes them uncertain, and tells only Joel.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_restore_tells_no_sender(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let delivery = joel.send(MESSAGE).await.unwrap();
    restore(&db).await;
    history::current(&mut db.acquire().await.unwrap())
        .await
        .unwrap();
    assert_eq!(joel.state(delivery).await, "uncertain");

    while joel.work().await.is_some() {}

    assert_eq!(reports(&joel).await.len(), 0);
}
