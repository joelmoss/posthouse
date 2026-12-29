//! What a Review does to its Domain's sending (docs/domain-checks.md): it
//! refuses new sends and holds waiting Deliveries, until a person clears it or
//! decides against the Domain. What opens one is in `domain_checks.rs` and
//! `checker.rs`, and the page where it is decided in `admin.rs`.

mod common;

use common::device::{Device, rejected, send_draft};
use common::mail::{history, restore, until_blocked};
use common::postfix::OnData;
use common::reviews::{clear, decide, decide_against, domain, open, open_on};
use common::sender::{MESSAGE, Sender};
use posthouse_server::audit::{self, Actor};
use posthouse_server::checks::dbl::Listing;
use posthouse_server::checks::reviews::{Decided, Decision, Reason, State, raise_listing};
use posthouse_server::db::MIGRATOR;
use posthouse_server::deliver::{Refused, Settle};
use posthouse_server::jobs::Ran;
use sqlx::PgPool;
use uuid::Uuid;

const DRAFT: &[u8] = b"From: Joel <joel@example.com>\r\nTo: ann@example.org\r\n\
    Subject: Lunch\r\nMessage-ID: <lunch@example.com>\r\n\r\nHello\r\n";

/// Makes the Review one that was opened this long ago.
async fn opened_ago(db: &PgPool, review: Uuid, how_long: &str) {
    sqlx::query("UPDATE domain_reviews SET raised_at = now() - $2::text::interval WHERE id = $1")
        .bind(review)
        .bind(how_long)
        .execute(&mut common::setup(db).await)
        .await
        .unwrap();
}

/// How many days the one Delivery has been tried for.
async fn days_tried(db: &PgPool) -> f64 {
    sqlx::query_scalar(
        "SELECT extract(epoch FROM clock_timestamp() - trying_since)::float8 / 86400 FROM deliveries",
    )
    .fetch_one(db)
    .await
    .unwrap()
}

/// What each report in the Mailbox says, oldest first.
async fn reports(joel: &Sender) -> Vec<String> {
    let hashes: Vec<Vec<u8>> =
        sqlx::query_scalar("SELECT raw_hash FROM delivery_reports ORDER BY created_at")
            .fetch_all(&joel.db)
            .await
            .unwrap();
    let storage = joel.stand_ins.storage();
    let mut conn = joel.db.acquire().await.unwrap();
    let key = storage.key(&mut conn, joel.workspace).await.unwrap();
    let mut said = Vec::new();
    for hash in hashes {
        let hash = (&hash[..]).try_into().unwrap();
        let stored = storage.find(key.as_ref().unwrap(), &hash).await.unwrap();
        let stored = stored.unwrap();
        let raw = storage.read(&stored, 0..stored.len()).await.unwrap();
        said.push(String::from_utf8(raw).unwrap());
    }
    said
}

fn finished(ran: &Ran) -> bool {
    matches!(ran, Ran::Finished(_))
}

/// Every due job is run, and each finishes.
async fn work_on(joel: &Sender) {
    while let Some(ran) = joel.work().await {
        assert!(finished(&ran), "{ran:?}");
    }
}

// New sends.

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_draft_waits_as_it_is_until_its_domains_reviews_are_cleared(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let mac = Device::new(&joel).await;
    let id = mac.draft(DRAFT).await;
    let before = mac.everything().await;
    let first = open(&db, Reason::NewDomain).await;

    assert_eq!(rejected(&mac.send(id, DRAFT).await), "domain-in-review");
    let second = open(&db, Reason::AgeUnknown).await;
    decide_against(&db, second).await;
    // One open and one decided against.
    assert_eq!(rejected(&mac.send(id, DRAFT).await), "domain-refused");
    clear(&db, second).await;
    assert_eq!(rejected(&mac.send(id, DRAFT).await), "domain-in-review");
    assert_eq!(mac.everything().await, before);

    clear(&db, first).await;
    assert_eq!(mac.send(id, DRAFT).await["status"], "applied");
}

/// The person is told what they can do something about first.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_pause_is_said_before_a_review_and_a_review_before_the_records(db: PgPool) {
    let joel = Sender::new(&db).await;
    joel.stage("verified").await;
    let review = open(&db, Reason::NewDomain).await;

    let refused = joel.send(MESSAGE).await;
    assert!(matches!(refused, Err(Refused::NotAllowed)), "{refused:?}");
    joel.allow().await;
    let refused = joel.send(MESSAGE).await;
    assert!(matches!(refused, Err(Refused::InReview)), "{refused:?}");
    decide_against(&db, review).await;
    let refused = joel.send(MESSAGE).await;
    assert!(
        matches!(refused, Err(Refused::DomainRefused)),
        "{refused:?}"
    );
    clear(&db, review).await;
    let refused = joel.send(MESSAGE).await;
    assert!(
        matches!(refused, Err(Refused::NotSendingReady)),
        "{refused:?}"
    );
    // Nothing was stored for any of them.
    assert!(joel.stand_ins.blobs.objects().is_empty());
}

/// Refusing one that may have gone would have the person send a second copy.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_send_first_tried_before_a_restore_is_never_refused_for_a_review(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let mac = Device::new(&joel).await;
    let before = history(&db).await;
    let in_review = mac.draft(DRAFT).await;
    let other = String::from_utf8(DRAFT.to_vec())
        .unwrap()
        .replace("Hello", "Bye");
    let refused = mac.draft(other.as_bytes()).await;
    restore(&db).await;
    let review = open(&db, Reason::NewDomain).await;

    let result = mac.act(send_draft(in_review, DRAFT, before)).await;
    assert_eq!(result["status"], "applied", "{result}");
    decide_against(&db, review).await;
    let result = mac.act(send_draft(refused, other.as_bytes(), before)).await;
    assert_eq!(result["status"], "applied", "{result}");
}

// Waiting Deliveries.

#[sqlx::test(migrator = "MIGRATOR")]
async fn an_open_review_holds_a_delivery_and_clearing_it_lets_it_go(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let delivery = joel.send(MESSAGE).await.unwrap();
    let review = open(&db, Reason::DblAbused).await;

    assert!(finished(&joel.work().await.unwrap()));
    assert_eq!(joel.state(delivery).await, "waiting");
    assert_eq!(joel.jobs().await, [(0, None, false)]);
    assert_eq!(joel.postfix.handed(), []);

    clear(&db, review).await;
    // It is due at once.
    work_on(&joel).await;
    assert_eq!(joel.state(delivery).await, "handed_over");
    assert_eq!(joel.postfix.handed().len(), 1);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_delivery_is_held_until_every_review_of_its_domain_is_cleared(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let delivery = joel.send(MESSAGE).await.unwrap();
    let one = open(&db, Reason::NewDomain).await;
    let other = open(&db, Reason::DblAbused).await;
    joel.work().await;

    clear(&db, one).await;
    assert_eq!(joel.jobs().await, [(0, None, false)]);
    assert!(finished(&joel.work_again().await));
    assert_eq!(joel.state(delivery).await, "waiting");

    clear(&db, other).await;
    work_on(&joel).await;
    assert_eq!(joel.state(delivery).await, "handed_over");
}

/// If neither saw the other, the Delivery would wait for the job to look again.
#[sqlx::test(migrator = "MIGRATOR")]
async fn two_reviews_cleared_at_once_let_a_delivery_go(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let delivery = joel.send(MESSAGE).await.unwrap();
    let one = open(&db, Reason::NewDomain).await;
    let other = open(&db, Reason::DblAbused).await;
    joel.work().await;

    tokio::join!(clear(&db, one), clear(&db, other));

    work_on(&joel).await;
    assert_eq!(joel.state(delivery).await, "handed_over");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_review_of_another_workspaces_domain_holds_nothing(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let delivery = joel.send(MESSAGE).await.unwrap();
    let mut conn = common::setup(&db).await;
    // Unverified, so it can have the same name.
    let theirs: Uuid = sqlx::query_scalar(
        "WITH w AS (INSERT INTO workspaces (name) VALUES ('Theirs') RETURNING id)
         INSERT INTO domains (workspace_id, name) SELECT id, 'example.com' FROM w RETURNING id",
    )
    .fetch_one(&mut conn)
    .await
    .unwrap();
    open_on(&mut conn, theirs, Reason::NewDomain).await;
    let review: Uuid = sqlx::query_scalar("SELECT id FROM domain_reviews")
        .fetch_one(&db)
        .await
        .unwrap();

    decide_against(&db, review).await;

    work_on(&joel).await;
    assert_eq!(joel.state(delivery).await, "handed_over");
}

// One opened as a Delivery is handed over.

/// Such as after the job read it, while Postfix is being asked.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_review_opened_just_before_the_mark_holds_it(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let delivery = joel.send(MESSAGE).await.unwrap();
    joel.postfix.on_data(OnData::Wait);
    let run = joel.start();
    joel.postfix.until_asked(1).await;
    open(&db, Reason::DblListed).await;
    joel.postfix.go_on();

    assert!(finished(&run.await.unwrap().unwrap()));

    assert_eq!(joel.state(delivery).await, "waiting");
    assert_eq!(joel.postfix.handed(), []);
    assert_eq!(joel.jobs().await, [(0, None, false)]);
}

/// The mark comes to wait for the Review, and must look for it again after.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_review_that_commits_while_the_mark_waits_holds_it(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let delivery = joel.send(MESSAGE).await.unwrap();
    let domain = domain(&db).await;
    let mut opening = audit::begin(&db, &Actor::Operator("tests".into()).into())
        .await
        .unwrap();
    open_on(&mut opening, domain, Reason::DblListed).await;
    let run = joel.start();
    until_blocked(&db, 1).await;
    opening.commit().await.unwrap();

    assert!(finished(&run.await.unwrap().unwrap()));

    assert_eq!(joel.state(delivery).await, "waiting");
    assert_eq!(joel.postfix.handed(), []);
}

/// The mark waits for the Delivery's own row, having looked for a Review. None can be opened until
/// it is done, so the Delivery went before there was one.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_review_cant_be_opened_while_a_mark_waits_for_its_delivery(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let delivery = joel.send(MESSAGE).await.unwrap();
    let mut holding = db.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM deliveries FOR UPDATE")
        .execute(&mut *holding)
        .await
        .unwrap();
    let run = joel.start();
    until_blocked(&db, 1).await;
    let opening = tokio::spawn({
        let db = db.clone();
        async move { open(&db, Reason::DblListed).await }
    });
    until_blocked(&db, 2).await;
    let opened: i64 = sqlx::query_scalar("SELECT count(*) FROM domain_reviews")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(opened, 0);
    holding.rollback().await.unwrap();

    opening.await.unwrap();
    assert!(finished(&run.await.unwrap().unwrap()));
    assert_eq!(joel.state(delivery).await, "handed_over");
}

/// Clearing waits for the job, which waits for its mark. So the mark can't wait for the clearing.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_review_is_cleared_while_its_delivery_is_on_its_way(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let delivery = joel.send(MESSAGE).await.unwrap();
    joel.postfix.on_data(OnData::Wait);
    let run = joel.start();
    joel.postfix.until_asked(1).await;
    let review = open(&db, Reason::DblListed).await;
    let clearing = tokio::spawn({
        let db = db.clone();
        async move { clear(&db, review).await }
    });
    until_blocked(&db, 1).await;
    joel.postfix.go_on();

    assert!(finished(&run.await.unwrap().unwrap()));
    clearing.await.unwrap();
    assert_eq!(joel.state(delivery).await, "waiting");
    joel.postfix.on_data(OnData::Take);
    work_on(&joel).await;
    assert_eq!(joel.state(delivery).await, "handed_over");
}

// The 5 days.

/// What holds a Delivery in a way that doesn't count.
#[derive(Clone, Copy)]
enum Hold {
    Pause,
    Review,
}

/// Tries a Delivery for two days, and then holds it for 30, by holds that each began this long ago.
/// Ends them in this order, and returns how many days it has been tried for.
async fn held(db: &PgPool, holds: &[(Hold, &str)]) -> f64 {
    let joel = Sender::allowed(db).await;
    let delivery = joel.send(MESSAGE).await.unwrap();
    joel.waited(delivery, "32 days").await;
    let mut ending = Vec::new();
    for &(hold, how_long) in holds {
        match hold {
            Hold::Pause => {
                joel.pause().await;
                joel.paused_for(how_long).await;
                ending.push(None);
            }
            Hold::Review => {
                let review = open(db, Reason::NewDomain).await;
                opened_ago(db, review, how_long).await;
                ending.push(Some(review));
            }
        }
    }
    work_on(&joel).await;
    assert_eq!(joel.state(delivery).await, "waiting");
    joel.postfix.refuse(Some(("bob@example.org", "450 4.2.0")));
    for review in ending {
        match review {
            Some(review) => clear(db, review).await,
            None => assert_eq!(joel.allow().await, Some(1)),
        }
        assert!(days_tried(db).await >= 0.0);
    }
    work_on(&joel).await;
    assert_eq!(joel.state(delivery).await, "waiting");
    days_tried(db).await
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn time_in_review_doesnt_count_towards_the_5_days(db: PgPool) {
    let days = held(&db, &[(Hold::Review, "30 days")]).await;

    assert!((1.99..2.01).contains(&days), "{days}");
}

/// The time each hold took is never counted, though some of it may be taken off twice.
#[sqlx::test(migrator = "MIGRATOR")]
async fn time_in_review_and_paused_at_once_doesnt_count(db: PgPool) {
    let days = held(&db, &[(Hold::Pause, "30 days"), (Hold::Review, "20 days")]).await;

    assert!((0.0..2.01).contains(&days), "{days}");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn time_paused_within_a_review_doesnt_count(db: PgPool) {
    let days = held(&db, &[(Hold::Pause, "20 days"), (Hold::Review, "30 days")]).await;

    assert!((0.0..2.01).contains(&days), "{days}");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn time_in_two_reviews_doesnt_count(db: PgPool) {
    let days = held(&db, &[(Hold::Review, "30 days"), (Hold::Review, "10 days")]).await;

    assert!((0.0..2.01).contains(&days), "{days}");
}

/// The Review began in the pause, and went on for 5 days after it.
#[sqlx::test(migrator = "MIGRATOR")]
async fn time_in_review_after_a_pause_it_began_in_doesnt_count(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let delivery = joel.send(MESSAGE).await.unwrap();
    joel.waited(delivery, "12 days").await;
    joel.pause().await;
    joel.paused_for("10 days").await;
    let review = open(&db, Reason::NewDomain).await;
    joel.allow().await;
    joel.waited(delivery, "5 days").await;
    opened_ago(&db, review, "10 days").await;

    clear(&db, review).await;

    let days = days_tried(&db).await;
    assert!((0.0..2.01).contains(&days), "{days}");
}

// Deciding against.

#[sqlx::test(migrator = "MIGRATOR")]
async fn deciding_against_fails_what_waits_and_tells_the_sender_why(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let delivery = joel.send(MESSAGE).await.unwrap();
    let review = open(&db, Reason::DblListed).await;
    // It fails whatever else holds it.
    joel.pause().await;

    decide_against(&db, review).await;

    assert_eq!(joel.state(delivery).await, "failed");
    work_on(&joel).await;
    let reports = reports(&joel).await;
    assert_eq!(reports.len(), 1);
    for said in [
        "Your message wasn't sent.",
        "    ann@example.org\r\n",
        "example.com can't send mail with Posthouse",
        "postmaster@posthouse.email",
    ] {
        assert!(reports[0].contains(said), "{said}: {}", reports[0]);
    }
    assert!(!reports[0].contains("send it again"), "{}", reports[0]);
    assert_eq!(joel.postfix.handed(), []);

    // Nothing brings it back.
    clear(&db, review).await;
    joel.allow().await;
    joel.make_due().await;
    work_on(&joel).await;
    assert_eq!(joel.state(delivery).await, "failed");
    assert_eq!(joel.postfix.handed(), []);
}

/// What Postfix has, or may have, isn't called back.
#[sqlx::test(migrator = "MIGRATOR")]
async fn deciding_against_leaves_what_isnt_waiting(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let gone = joel.send(MESSAGE).await.unwrap();
    joel.work().await;
    joel.postfix.on_data(OnData::CloseAfter);
    let uncertain = joel.send(MESSAGE).await.unwrap();
    joel.work().await;
    joel.postfix.on_data(OnData::Deaf);
    let going = joel.send(MESSAGE).await.unwrap();
    let run = joel.start();
    joel.until(going, "handing_over").await;
    let review = open(&db, Reason::DblListed).await;

    decide_against(&db, review).await;

    for (delivery, state) in [
        (gone, "handed_over"),
        (uncertain, "uncertain"),
        (going, "handing_over"),
    ] {
        assert_eq!(joel.state(delivery).await, state);
    }
    run.abort();
}

/// Joel sends an uncertain one again, not knowing. The job itself fails it.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_delivery_resent_after_a_decision_against_fails(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let delivery = joel.send(MESSAGE).await.unwrap();
    joel.postfix.on_data(OnData::CloseAfter);
    joel.work().await;
    assert_eq!(joel.state(delivery).await, "uncertain");
    let review = open(&db, Reason::DblListed).await;
    decide_against(&db, review).await;
    joel.postfix.on_data(OnData::Take);

    assert!(joel.settle(delivery, 1, Settle::Resend).await);
    work_on(&joel).await;

    assert_eq!(joel.state(delivery).await, "failed");
    assert_eq!(joel.postfix.handed().len(), 1);
    let reports = reports(&joel).await;
    assert_eq!(reports.len(), 1);
    // Postfix may have had it the first time, so it isn't said for certain.
    for said in ["As far as we can tell", "example.com can't send mail with"] {
        assert!(reports[0].contains(said), "{said}: {}", reports[0]);
    }
}

/// A backup can list as waiting one that had gone, which mustn't be reported as never sent.
#[sqlx::test(migrator = "MIGRATOR")]
async fn after_a_restore_nothing_fails_that_may_have_gone(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let delivery = joel.send(MESSAGE).await.unwrap();
    let review = open(&db, Reason::DblListed).await;
    restore(&db).await;

    decide_against(&db, review).await;
    work_on(&joel).await;

    assert_eq!(joel.state(delivery).await, "uncertain");
    assert!(reports(&joel).await.is_empty());
}

// Two people.

#[sqlx::test(migrator = "MIGRATOR")]
async fn of_two_people_deciding_at_once_the_second_is_told_what_the_first_did(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let delivery = joel.send(MESSAGE).await.unwrap();
    let review = open(&db, Reason::NewDomain).await;

    let (one, other) = tokio::join!(
        decide(&db, review, Decision::Clear),
        decide(&db, review, Decision::Clear)
    );

    let mut both = [one, other];
    both.sort_by_key(|decided| *decided != Decided::Done);
    assert_eq!(both, [Decided::Done, Decided::Already(State::Cleared)]);
    // Cleared for good.
    assert_eq!(
        decide(&db, review, Decision::Against).await,
        Decided::Already(State::Cleared)
    );
    let recorded: Vec<(String, String)> = sqlx::query_as(
        "SELECT actor, after ->> 'state' FROM audit_entries
         WHERE table_name = 'domain_reviews' AND action = 'update'",
    )
    .fetch_all(&db)
    .await
    .unwrap();
    assert_eq!(
        recorded,
        [(
            "operator: ann@example.net: we have talked".to_owned(),
            "cleared".to_owned()
        )]
    );
    work_on(&joel).await;
    assert_eq!(joel.state(delivery).await, "handed_over");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_decision_against_can_only_be_cleared(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let review = open(&db, Reason::NewDomain).await;
    decide_against(&db, review).await;

    assert_eq!(
        decide(&db, review, Decision::Against).await,
        Decided::Already(State::DecidedAgainst)
    );
    clear(&db, review).await;

    joel.send(MESSAGE).await.unwrap();
    assert_eq!(
        decide(&db, Uuid::now_v7(), Decision::Clear).await,
        Decided::Gone
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_listing_is_raised_once_by_two_that_find_it_at_once(db: PgPool) {
    Sender::allowed(&db).await;
    let domain = domain(&db).await;
    let find = || async {
        let mut tx = audit::begin(&db, &Actor::Operator("tests".into()).into())
            .await
            .unwrap();
        raise_listing(&mut tx, domain, "example.com", Listing::Spam)
            .await
            .unwrap();
        tx.commit().await.unwrap();
    };

    tokio::join!(find(), find());

    let raised: i64 = sqlx::query_scalar("SELECT count(*) FROM domain_reviews")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(raised, 1);
}
