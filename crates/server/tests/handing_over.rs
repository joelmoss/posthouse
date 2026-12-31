//! Handing a Delivery over once, and only once (docs/sending-mail.md): faults
//! at each point of the `deliver` job, what a dead job leaves, how long a
//! Delivery is tried for, and how Joel settles an uncertain one.

mod common;

use common::operator::{operator, said};
use common::postfix::{OnData, TAKEN};
use common::sender::{MESSAGE, Sender};
use posthouse_server::cleanup;
use posthouse_server::db::MIGRATOR;
use posthouse_server::deliver::{self, Edge, Settle};
use posthouse_server::jobs::Ran;
use serde_json::{Value, json};
use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;
use std::time::Duration;
use uuid::Uuid;

/// Makes the last commit of a job that finishes fail, and nothing before it.
const FAIL_LAST_COMMIT: &str = "
    CREATE FUNCTION fail_commit() RETURNS trigger LANGUAGE plpgsql AS
        $$ BEGIN RAISE EXCEPTION 'the last commit fails'; END $$;
    CREATE CONSTRAINT TRIGGER fail_commit AFTER DELETE ON jobs
        DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION fail_commit();";
const LET_COMMITS_PASS: &str = "DROP TRIGGER fail_commit ON jobs";

/// Makes the database refuse to record that a Delivery was handed over.
const FAIL_TO_RECORD: &str = "
    CREATE FUNCTION fail_record() RETURNS trigger LANGUAGE plpgsql AS
        $$ BEGIN RAISE EXCEPTION 'it cannot be recorded'; END $$;
    CREATE TRIGGER fail_record BEFORE UPDATE ON deliveries FOR EACH ROW
        WHEN (NEW.state = 'handed_over') EXECUTE FUNCTION fail_record();";

fn finished(ran: &Ran) -> bool {
    matches!(ran, Ran::Finished(_))
}

fn dead(ran: &Ran) -> bool {
    matches!(ran, Ran::Failed { dead: true, .. })
}

/// Ends the connection the running job holds, as a network fault would. The
/// run goes on, not knowing.
async fn drop_the_jobs_connection(db: &PgPool) {
    let ended: Vec<bool> = sqlx::query_scalar(
        "SELECT pg_terminate_backend(pid) FROM pg_stat_activity
         WHERE datname = current_database() AND state = 'idle in transaction'",
    )
    .fetch_all(db)
    .await
    .unwrap();
    assert_eq!(ended, [true]);
}

// A run that stops part-way.

#[sqlx::test(migrator = "MIGRATOR")]
async fn stopped_before_the_mark_it_goes_once_on_the_next_run(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let delivery = joel.send(MESSAGE).await.unwrap();
    joel.postfix.on_data(OnData::Silent);
    let run = joel.start();
    joel.postfix.until_asked(1).await;
    assert_eq!(joel.state(delivery).await, "waiting");
    run.abort();

    joel.postfix.on_data(OnData::Take);
    assert!(finished(&joel.work_again().await));

    assert_eq!(joel.state(delivery).await, "handed_over");
    assert_eq!(joel.postfix.handed().len(), 1);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn stopped_after_the_mark_it_is_uncertain_and_never_sent(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let delivery = joel.send(MESSAGE).await.unwrap();
    joel.postfix.on_data(OnData::Deaf);
    let run = joel.start();
    // The mark is committed while the job's own transaction is still open.
    joel.until(delivery, "handing_over").await;
    run.abort();

    joel.postfix.on_data(OnData::Take);
    assert!(finished(&joel.work_again().await));

    assert_eq!(joel.state(delivery).await, "uncertain");
    assert_eq!(joel.postfix.handed().len(), 0);
    assert_eq!(joel.jobs().await, []);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn stopped_after_postfixs_answer_it_is_uncertain_and_not_sent_again(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let delivery = joel.send(MESSAGE).await.unwrap();
    joel.postfix.on_data(OnData::Hold(TAKEN));
    let run = joel.start();
    joel.postfix.until_handed(1).await;
    // Hold the row, so the answer is read but can't be recorded.
    let mut holding = db.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM deliveries FOR UPDATE")
        .execute(&mut *holding)
        .await
        .unwrap();
    joel.postfix.go_on();
    joel.postfix.until_goodbyes(1).await;
    run.abort();
    let _ = run.await;
    // Its last statement may still be waiting for the row: end that too, as
    // the server's death would.
    sqlx::query(
        "SELECT pg_terminate_backend(pid) FROM pg_stat_activity
         WHERE datname = current_database() AND wait_event_type = 'Lock'",
    )
    .execute(&db)
    .await
    .unwrap();
    holding.rollback().await.unwrap();

    joel.postfix.on_data(OnData::Take);
    assert!(finished(&joel.work_again().await));

    assert_eq!(joel.state(delivery).await, "uncertain");
    assert_eq!(joel.postfix.handed().len(), 1);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn stopped_before_the_jobs_own_commit_it_isnt_sent_again(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let delivery = joel.send(MESSAGE).await.unwrap();
    joel.sql(FAIL_LAST_COMMIT).await;
    assert!(matches!(joel.work().await, Some(Ran::Failed { .. })));
    assert_eq!(joel.state(delivery).await, "handed_over");

    joel.sql(LET_COMMITS_PASS).await;
    assert!(finished(&joel.work_again().await));

    assert_eq!(joel.state(delivery).await, "handed_over");
    assert_eq!(joel.postfix.handed().len(), 1);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn an_answer_that_cant_be_recorded_never_sends_it_again(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let delivery = joel.send(MESSAGE).await.unwrap();
    joel.sql(FAIL_TO_RECORD).await;
    assert!(matches!(joel.work().await, Some(Ran::Failed { .. })));
    assert_eq!(joel.state(delivery).await, "handing_over");

    assert!(finished(&joel.work_again().await));

    assert_eq!(joel.state(delivery).await, "uncertain");
    assert_eq!(joel.postfix.handed().len(), 1);
}

/// Whatever Postfix said is certain, so it is worth more of a wait than a request gives.
#[sqlx::test(migrator = "MIGRATOR")]
async fn its_answer_is_recorded_though_no_connection_is_free_at_first(db: PgPool) {
    let mut joel = Sender::allowed(&db).await;
    // One for the job, and one for what it records.
    let two_connections = PgPoolOptions::new()
        .max_connections(2)
        .acquire_timeout(Duration::from_millis(50))
        .connect_with((*db.connect_options()).clone())
        .await
        .unwrap();
    let answers = [
        (TAKEN, "handed_over"),
        ("451 4.3.0 Try again later", "waiting"),
    ];
    for (count, (answer, state)) in (1..).zip(answers) {
        joel.db = db.clone();
        let delivery = joel.send(MESSAGE).await.unwrap();
        joel.postfix.on_data(OnData::Hold(answer));
        joel.db = two_connections.clone();
        let run = joel.start();
        joel.postfix.until_handed(count).await;
        let busy = two_connections.acquire().await.unwrap();

        joel.postfix.go_on();
        tokio::time::sleep(Duration::from_millis(500)).await;
        drop(busy);

        assert!(finished(&run.await.unwrap().unwrap()), "{answer}");
        joel.db = db.clone();
        assert_eq!(joel.state(delivery).await, state, "{answer}");
    }
    two_connections.close().await;
}

// Postfix's answers.

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_lost_answer_makes_it_uncertain(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    for (count, on_data) in [(1, OnData::CloseAfter), (2, OnData::Reply("what?"))] {
        let delivery = joel.send(MESSAGE).await.unwrap();
        joel.postfix.on_data(on_data);

        assert!(finished(&joel.work().await.unwrap()));

        assert_eq!(joel.state(delivery).await, "uncertain", "{on_data:?}");
        assert_eq!(joel.postfix.handed().len(), count);
        assert_eq!(joel.jobs().await, []);
    }
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_message_refused_once_given_is_tried_again(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let delivery = joel.send(MESSAGE).await.unwrap();

    // For now: it uses up no try.
    joel.postfix.on_data(OnData::Reply("451 4.3.0 Later"));
    assert!(finished(&joel.work().await.unwrap()));
    assert_eq!(joel.state(delivery).await, "waiting");
    assert_eq!(joel.jobs().await, [(0, None, false)]);

    // For good: it does.
    joel.postfix.on_data(OnData::Reply("554 5.6.0 No"));
    assert!(matches!(
        joel.work_again().await,
        Ran::Failed { attempts: 1, .. }
    ));
    assert_eq!(joel.state(delivery).await, "waiting");

    joel.postfix.on_data(OnData::Take);
    assert!(finished(&joel.work_again().await));
    assert_eq!(joel.state(delivery).await, "handed_over");
    let handed = joel.postfix.handed();
    let ids: Vec<&str> = handed
        .iter()
        .map(|h| h.message.lines().next().unwrap())
        .collect();
    // Each handover has its own number, so Postfix's log tells them apart.
    assert_eq!(
        ids,
        [1, 2, 3].map(|n| format!("X-Posthouse-Delivery: {delivery}:{n}"))
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_connection_lost_before_the_whole_message_is_given_is_tried_again(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    // More than the connection can hold unread.
    let long = MESSAGE.to_owned() + &"A line of a long message.\r\n".repeat(600_000);
    let delivery = joel.send(&long).await.unwrap();
    joel.postfix.on_data(OnData::Close);

    assert!(finished(&joel.work().await.unwrap()));

    assert_eq!(joel.state(delivery).await, "waiting");
    assert_eq!(joel.jobs().await, [(0, None, false)]);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_temporary_refusal_or_no_postfix_uses_up_no_try(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let delivery = joel.send(MESSAGE).await.unwrap();
    joel.postfix.refuse(Some(("bob@example.org", "450 4.2.0")));
    assert!(finished(&joel.work().await.unwrap()));
    assert_eq!(joel.jobs().await, [(0, None, false)]);

    // Nothing listens at port 1.
    let nowhere = Edge {
        outbound: posthouse_server::outbound::Outbound::at("127.0.0.1:1"),
        ..joel.edge()
    };
    let kinds = deliver::kinds(Default::default(), &db, &joel.stand_ins.storage(), &nowhere);
    joel.make_due().await;
    let ran = posthouse_server::jobs::run_next(&db, &kinds).await.unwrap();
    assert!(finished(&ran.unwrap()));

    assert_eq!(joel.jobs().await, [(0, None, false)]);
    assert_eq!(joel.state(delivery).await, "waiting");
    assert_eq!(joel.postfix.handed(), []);
}

// Two runs at once.

/// A run whose database connection drops goes on, while its job is free for
/// another. The second never sends. The first's answer, when it comes, is
/// certain, so it settles the Delivery.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_late_answer_settles_what_another_run_made_uncertain(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let delivery = joel.send(MESSAGE).await.unwrap();
    joel.postfix.on_data(OnData::Hold(TAKEN));
    let first = joel.start();
    joel.postfix.until_handed(1).await;
    drop_the_jobs_connection(&db).await;

    assert!(finished(&joel.work_again().await));
    assert_eq!(joel.state(delivery).await, "uncertain");

    joel.postfix.go_on();
    joel.until(delivery, "handed_over").await;
    let _ = first.await;
    assert_eq!(joel.postfix.handed().len(), 1);
}

/// Only Joel puts an uncertain Delivery back to waiting, even once the first
/// run learns that Postfix didn't take it.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_late_refusal_leaves_it_uncertain(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let delivery = joel.send(MESSAGE).await.unwrap();
    joel.postfix.on_data(OnData::Hold("451 4.3.0 Later"));
    let first = joel.start();
    joel.postfix.until_handed(1).await;
    drop_the_jobs_connection(&db).await;
    joel.work_again().await;

    joel.postfix.go_on();
    let _ = first.await;

    assert_eq!(joel.state(delivery).await, "uncertain");
}

/// Joel resends it, not knowing the first run is still going, and Postfix then
/// says it took the first.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_late_answer_stops_a_resend_that_hasnt_gone_yet(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let delivery = joel.send(MESSAGE).await.unwrap();
    joel.postfix.on_data(OnData::Hold(TAKEN));
    let first = joel.start();
    joel.postfix.until_handed(1).await;
    drop_the_jobs_connection(&db).await;
    joel.work_again().await;
    assert!(joel.settle(delivery, 1, Settle::Resend).await);

    joel.postfix.go_on();
    let _ = first.await;
    assert_eq!(joel.state(delivery).await, "handed_over");
    joel.work_again().await;

    assert_eq!(joel.postfix.handed().len(), 1);
}

/// The first run's refusal is about its own handover. It mustn't take the mark
/// off the second, or a third could follow.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_late_refusal_leaves_a_later_handovers_mark(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let delivery = joel.send(MESSAGE).await.unwrap();
    joel.postfix.on_data(OnData::Hold("451 4.3.0 Later"));
    let first = joel.start();
    joel.postfix.until_handed(1).await;
    drop_the_jobs_connection(&db).await;
    joel.work_again().await;
    assert!(joel.settle(delivery, 1, Settle::Resend).await);
    joel.postfix.on_data(OnData::Deaf);
    let second = joel.start();
    joel.until(delivery, "handing_over").await;

    joel.postfix.go_on();
    let _ = first.await;

    assert_eq!(joel.state(delivery).await, "handing_over");
    second.abort();
}

// The last attempt, in each state.

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_dead_job_fails_a_delivery_that_is_waiting(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let delivery = joel.send(MESSAGE).await.unwrap();
    joel.postfix.refuse(Some(("bob@example.org", "550 5.1.1")));
    joel.last_attempt().await;

    assert!(dead(&joel.work().await.unwrap()));

    assert_eq!(joel.state(delivery).await, "failed");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_dead_job_makes_one_being_handed_over_uncertain(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let delivery = joel.send(MESSAGE).await.unwrap();
    joel.sql(FAIL_TO_RECORD).await;
    joel.last_attempt().await;

    assert!(dead(&joel.work().await.unwrap()));

    assert_eq!(joel.state(delivery).await, "uncertain");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn when_only_the_last_commit_fails_the_state_decides(db: PgPool) {
    let outcomes = [
        (OnData::Take, "handed_over"),
        (OnData::CloseAfter, "uncertain"),
        // It is waiting for its next run, which rolls back with the job.
        (OnData::Reply("451 4.3.0 Later"), "failed"),
    ];
    let joel = Sender::allowed(&db).await;
    joel.sql(FAIL_LAST_COMMIT).await;
    for (on_data, state) in outcomes {
        let delivery = joel.send(MESSAGE).await.unwrap();
        joel.postfix.on_data(on_data);
        joel.last_attempt().await;

        assert!(dead(&joel.work().await.unwrap()));

        assert_eq!(joel.state(delivery).await, state);
    }
    assert_eq!(joel.postfix.handed().len(), 3);
}

/// `jobs` lets a job die even when what its death leaves can't be written. The
/// clean-up then gives the Delivery a new job.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_delivery_whose_dead_job_couldnt_settle_it_gets_a_new_job(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let delivery = joel.send(MESSAGE).await.unwrap();
    joel.sql(
        "CREATE FUNCTION fail_death() RETURNS trigger LANGUAGE plpgsql AS
             $$ BEGIN RAISE EXCEPTION 'it cannot be settled'; END $$;
         CREATE TRIGGER fail_death BEFORE UPDATE ON deliveries FOR EACH ROW
             WHEN (NEW.state = 'failed') EXECUTE FUNCTION fail_death();",
    )
    .await;
    joel.postfix.refuse(Some(("bob@example.org", "550 5.1.1")));
    joel.last_attempt().await;
    assert!(dead(&joel.work().await.unwrap()));
    assert_eq!(joel.state(delivery).await, "waiting");
    assert_eq!(joel.work().await, None);

    cleanup::run(&db).await.unwrap();
    // One that has a job is left alone.
    cleanup::run(&db).await.unwrap();
    let new: i64 =
        sqlx::query_scalar("SELECT count(*) FROM jobs WHERE kind = 'deliver' AND dead_at IS NULL")
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(new, 1);

    joel.postfix.refuse(None);
    assert!(finished(&joel.work().await.unwrap()));
    assert_eq!(joel.state(delivery).await, "handed_over");
}

// How long it is tried for.

#[sqlx::test(migrator = "MIGRATOR")]
async fn it_is_tried_for_5_days_then_fails(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let delivery = joel.send(MESSAGE).await.unwrap();
    joel.postfix.refuse(Some(("bob@example.org", "450 4.2.0")));
    joel.waited(delivery, "4 days 23 hours 50 minutes").await;
    joel.work().await;
    assert_eq!(joel.state(delivery).await, "waiting");
    // It looks once more as the 5 days end, not after its usual wait.
    let next: f64 =
        sqlx::query_scalar("SELECT extract(epoch FROM run_at - now())::float8 / 60 FROM jobs")
            .fetch_one(&db)
            .await
            .unwrap();
    assert!((9.0..10.1).contains(&next), "{next}");

    joel.waited(delivery, "10 minutes").await;
    joel.postfix.refuse(None);
    assert!(finished(&joel.work_again().await));

    assert_eq!(joel.state(delivery).await, "failed");
    // Its sender is told.
    assert!(finished(&joel.work().await.unwrap()));
    assert_eq!(joel.jobs().await, []);
    assert_eq!(joel.postfix.handed(), []);
}

/// Tried for two days, then paused for 30, and allowed again.
async fn paused_for_30_days(db: &PgPool, a_worker_looks: bool) {
    let joel = Sender::allowed(db).await;
    let delivery = joel.send(MESSAGE).await.unwrap();
    joel.pause().await;
    sqlx::query("UPDATE deliveries SET trying_since = now() - interval '32 days'")
        .execute(db)
        .await
        .unwrap();
    joel.paused_for("30 days").await;
    if a_worker_looks {
        joel.work().await;
        assert_eq!(joel.state(delivery).await, "waiting");
    }

    joel.postfix.refuse(Some(("bob@example.org", "450 4.2.0")));
    joel.allow().await;
    joel.work().await;

    assert_eq!(joel.state(delivery).await, "waiting");
    let days: f64 = sqlx::query_scalar(
        "SELECT extract(epoch FROM now() - trying_since)::float8 / 86400 FROM deliveries",
    )
    .fetch_one(db)
    .await
    .unwrap();
    assert!((1.99..2.01).contains(&days), "{days}");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn time_paused_doesnt_count_towards_the_5_days(db: PgPool) {
    paused_for_30_days(&db, true).await;
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn time_paused_doesnt_count_when_no_worker_ran_meanwhile(db: PgPool) {
    paused_for_30_days(&db, false).await;
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_delivery_resent_during_a_pause_was_held_only_since_then(db: PgPool) {
    let (joel, delivery) = uncertain(&db).await;
    joel.pause().await;
    joel.paused_for("30 days").await;
    assert!(joel.settle(delivery, 1, Settle::Resend).await);

    joel.allow().await;

    let in_the_future: bool =
        sqlx::query_scalar("SELECT trying_since > now() + interval '1 minute' FROM deliveries")
            .fetch_one(&db)
            .await
            .unwrap();
    assert!(!in_the_future);
    joel.work().await;
    assert_eq!(joel.state(delivery).await, "handed_over");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn time_its_domain_isnt_sending_ready_does_count(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let delivery = joel.send(MESSAGE).await.unwrap();
    joel.stage("verified").await;
    joel.waited(delivery, "4 days").await;
    joel.work().await;
    assert_eq!(joel.state(delivery).await, "waiting");
    assert_eq!(joel.jobs().await, [(0, None, false)]);

    joel.waited(delivery, "1 day").await;
    joel.work_again().await;

    assert_eq!(joel.state(delivery).await, "failed");
}

/// A pause that comes while Postfix is being asked still holds it.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_pause_just_before_the_mark_holds_it(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let delivery = joel.send(MESSAGE).await.unwrap();
    joel.postfix.on_data(OnData::Wait);
    let run = joel.start();
    joel.postfix.until_asked(1).await;
    joel.pause().await;
    joel.postfix.go_on();

    assert!(finished(&run.await.unwrap().unwrap()));

    assert_eq!(joel.state(delivery).await, "waiting");
    assert_eq!(joel.postfix.handed(), []);
    assert_eq!(joel.jobs().await, [(0, None, false)]);
}

/// So does its Domain dropping back a stage.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_domain_that_drops_just_before_the_mark_holds_it(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let delivery = joel.send(MESSAGE).await.unwrap();
    joel.postfix.on_data(OnData::Wait);
    let run = joel.start();
    joel.postfix.until_asked(1).await;
    joel.stage("verified").await;
    joel.postfix.go_on();

    assert!(finished(&run.await.unwrap().unwrap()));

    assert_eq!(joel.state(delivery).await, "waiting");
    assert_eq!(joel.postfix.handed(), []);
    assert_eq!(joel.jobs().await, [(0, None, false)]);

    joel.stage("receiving").await;
    joel.postfix.on_data(OnData::Take);
    joel.work_again().await;
    assert_eq!(joel.state(delivery).await, "handed_over");
}

// Settling an uncertain Delivery.

/// A Delivery that is uncertain, and its sender.
async fn uncertain(db: &PgPool) -> (Sender, Uuid) {
    let joel = Sender::allowed(db).await;
    let delivery = joel.uncertain().await;
    (joel, delivery)
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn an_uncertain_delivery_is_listed_until_it_is_settled(db: PgPool) {
    let (joel, delivery) = uncertain(&db).await;

    let listed = deliver::list_uncertain(&db).await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!((listed[0].id, listed[0].handover), (delivery, 1));
    assert_eq!(listed[0].workspace_id, joel.workspace);
    assert_eq!(listed[0].recipients, 3);

    assert!(joel.settle(delivery, 1, Settle::Sent).await);
    assert!(deliver::list_uncertain(&db).await.unwrap().is_empty());
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn settling_records_the_reason_and_no_address(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    for (how, state) in [
        (Settle::Sent, "handed_over"),
        (Settle::NotSent, "failed"),
        (Settle::Resend, "waiting"),
    ] {
        let delivery = joel.uncertain().await;

        assert!(joel.settle(delivery, 1, how).await);

        assert_eq!(joel.state(delivery).await, state);
        let entries: Vec<(String, Value, Value)> = sqlx::query_as(
            "SELECT actor, before, after FROM audit_entries
             WHERE table_name = 'deliveries' AND row_id = $1 AND workspace_id = $2",
        )
        .bind(delivery.to_string())
        .bind(joel.workspace)
        .fetch_all(&db)
        .await
        .unwrap();
        assert_eq!(
            entries,
            [(
                "operator: looked in the log".to_owned(),
                json!({ "state": "uncertain", "handovers": 1 }),
                json!({ "state": state, "handovers": 1 })
            )]
        );
    }
}

/// The audit trail keeps the reason, and must never say who a message was to.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_command_takes_no_reason_with_an_address(db: PgPool) {
    let (joel, delivery) = uncertain(&db).await;
    let name = format!("{delivery}:1");
    for command in [
        &["resend-delivery", &name][..],
        &["close-delivery", &name, "sent"],
        &["close-delivery", &name, "not-sent"],
    ] {
        let ran = operator(&db, &[command, &["for", "ann@example.org"]].concat(), "").await;
        let error = String::from_utf8(ran.stderr).unwrap();
        assert!(!ran.status.success(), "{command:?}");
        assert!(error.contains("no address in it"), "{error}");
        assert_eq!(joel.state(delivery).await, "uncertain", "{command:?}");
    }
    said(&db, &["close-delivery", &name, "sent", "looked"], "").await;
    assert_eq!(joel.state(delivery).await, "handed_over");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn two_people_resending_one_send_it_once(db: PgPool) {
    let (joel, delivery) = uncertain(&db).await;

    let (one, other) = tokio::join!(
        joel.settle(delivery, 1, Settle::Resend),
        joel.settle(delivery, 1, Settle::Resend)
    );
    assert!(one ^ other, "{one} {other}");
    joel.postfix.on_data(OnData::CloseAfter);
    joel.work_again().await;
    assert_eq!(joel.state(delivery).await, "uncertain");

    // It is uncertain again, but about a handover this person hasn't looked at.
    assert!(!joel.settle(delivery, 1, Settle::Resend).await);
    assert_eq!(joel.state(delivery).await, "uncertain");
    assert_eq!(joel.jobs().await, []);
    assert_eq!(joel.postfix.handed().len(), 2);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn only_an_uncertain_delivery_can_be_settled(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let delivery = joel.send(MESSAGE).await.unwrap();
    for how in [Settle::Resend, Settle::Sent, Settle::NotSent] {
        assert!(!joel.settle(delivery, 0, how).await);
    }
    joel.work().await;
    for how in [Settle::Resend, Settle::Sent, Settle::NotSent] {
        assert!(!joel.settle(delivery, 1, how).await);
    }
    assert_eq!(joel.state(delivery).await, "handed_over");
    assert_eq!(joel.jobs().await, []);
}

/// It starts its 5 days again.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_resent_delivery_goes_however_old_it_is(db: PgPool) {
    let (joel, delivery) = uncertain(&db).await;
    joel.waited(delivery, "20 days").await;

    assert!(joel.settle(delivery, 1, Settle::Resend).await);
    assert!(finished(&joel.work().await.unwrap()));

    assert_eq!(joel.state(delivery).await, "handed_over");
}
