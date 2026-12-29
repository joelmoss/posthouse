//! The admin pages that settle uncertain Deliveries and clear Suppressed addresses
//! (docs/sending-mail.md). Who is let in is tested in `admin.rs`, and what settling and clearing do
//! to mail in `handing_over.rs` and `suppressed.rs`.

mod common;

use axum::http::StatusCode;
use common::admin::{COLLEAGUE, OPERATOR, ORIGIN, assert_in_order, open, submit};
use common::mail::{history, restore, until_blocked, workspace};
use common::postfix::OnData;
use common::reports::{Listening, NO_SUCH, report_on};
use common::sender::{MESSAGE, Sender};
use common::setup;
use common::web::Page;
use posthouse_server::db::MIGRATOR;
use posthouse_server::deliver::Settle;
use posthouse_server::sending;
use serde_json::{Value, json};
use sqlx::PgPool;
use std::collections::BTreeSet;
use uuid::Uuid;

/// Words only the ordinary steps have, and words only those for one first tried before a restore do.
const ORDINARY: &str = "its first line is from before";
const DOUBTFUL: &str = "Not finding this one in the log proves nothing";

const CHOICES: [(&str, &str); 3] = [
    ("resend", "waiting"),
    ("close-as-sent", "handed_over"),
    ("close-as-not-sent", "failed"),
];

/// A Delivery of Joel's that is uncertain as of its first handover.
async fn uncertain(joel: &Sender) -> Uuid {
    let delivery = joel.send(MESSAGE).await.unwrap();
    joel.postfix.on_data(OnData::CloseAfter);
    while joel.state(delivery).await == "waiting" {
        joel.work_again().await;
    }
    assert_eq!(joel.state(delivery).await, "uncertain");
    joel.postfix.on_data(OnData::Take);
    delivery
}

async fn choose(db: &PgPool, login: &str, name: &str, choice: &str, reason: &str) -> Page {
    let path = format!("/sending/{name}/{choice}");
    submit(db, login, &path, &[("reason", reason)], Some(ORIGIN)).await
}

/// This many uncertain Deliveries, a minute apart, the first the oldest and to one recipient.
async fn many_uncertain(joel: &Sender, count: i32) {
    sqlx::query(
        "INSERT INTO deliveries (workspace_id, mailbox_id, message_id, raw_hash, sender, recipients,
                                 state, handovers, state_changed_at)
         SELECT $1, $2, gen_random_uuid(), sha256('x'), 'joel@example.com',
                array_fill('ann@example.org'::text, ARRAY[n]), 'uncertain', 1,
                now() - interval '1 day' + n * interval '1 minute'
         FROM generate_series(1, $3) n",
    )
    .bind(joel.workspace)
    .bind(joel.mailbox)
    .bind(count)
    .execute(&joel.db)
    .await
    .unwrap();
}

fn assert_says_nothing_of_the_mail(page: &Page) {
    // The one who is signed in is somebody@example.com, so only what comes before the @ tells.
    for hidden in ["ann@", "bob@", "cat@", "joel@", "Lunch", "Hello"] {
        assert!(!page.text.contains(hidden), "{hidden}: {}", page.text);
    }
}

// Whether sending is on.

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_new_server_says_that_sending_is_off_and_how_to_turn_it_on(db: PgPool) {
    let page = open(&db, "/sending").await;

    assert_eq!(page.status, StatusCode::OK, "{}", page.text);
    assert_in_order(
        &page,
        &[
            "Sending is off",
            "This server is new",
            "bin/operator turn-sending-on",
            "No Delivery is uncertain",
        ],
    );
    for not_so in ["was restored", "Settle", "<form"] {
        assert!(!page.text.contains(not_so), "{not_so}: {}", page.text);
    }
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn it_says_since_when_sending_is_on_and_who_turned_it_on_and_why(db: PgPool) {
    sending::turn_on(&db, "the server is ready").await.unwrap();
    sqlx::query("UPDATE sending_histories SET turned_on_at = '2026-12-24 17:03:55Z'")
        .execute(&mut setup(&db).await)
        .await
        .unwrap();

    let page = open(&db, "/sending").await;
    assert_in_order(
        &page,
        &[
            "Sending is on",
            "24 Dec 2026, 17:03:55",
            "the server is ready",
        ],
    );
    assert!(!page.text.contains("turn-sending-on"), "{}", page.text);

    sqlx::query("TRUNCATE audit_entries")
        .execute(&db)
        .await
        .unwrap();
    let page = open(&db, "/sending").await;
    assert_in_order(
        &page,
        &["Sending is on", "The audit trail doesn&#39;t say."],
    );
}

/// The page finds out about the restore by itself, if nothing has yet.
#[sqlx::test(migrator = "MIGRATOR")]
async fn after_a_restore_it_says_to_settle_the_uncertain_ones_first(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    joel.send(MESSAGE).await.unwrap();
    joel.send(MESSAGE).await.unwrap();
    restore(&db).await;

    let page = open(&db, "/sending").await;
    let began: String = sqlx::query_scalar(
        "SELECT to_char(max(began_at) AT TIME ZONE 'UTC', 'FMDD Mon YYYY, HH24:MI:SS')
         FROM histories",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert_in_order(
        &page,
        &[
            "Sending is off",
            "The database was restored",
            &began,
            "<dt>Uncertain Deliveries</dt><dd>2</dd>",
            "<dt>Waiting Deliveries</dt><dd>0</dd>",
            "Settle the 2 uncertain Deliveries below first",
            "bin/operator turn-sending-on",
        ],
    );

    // One made since waits, and with none uncertain there is nothing to do first.
    joel.send(MESSAGE).await.unwrap();
    joel.sql("UPDATE deliveries SET state = 'failed' WHERE state = 'uncertain'")
        .await;
    let page = open(&db, "/sending").await;
    assert_in_order(
        &page,
        &["<dd>0</dd>", "<dd>1</dd>", "bin/operator turn-sending-on"],
    );
    assert!(!page.text.contains("below first"), "{}", page.text);
}

// The list.

#[sqlx::test(migrator = "MIGRATOR")]
async fn uncertain_deliveries_are_listed_the_oldest_first_and_say_nothing_of_the_mail(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let newer = uncertain(&joel).await;
    let older = uncertain(&joel).await;
    sqlx::query("UPDATE deliveries SET state_changed_at = '2026-12-24 17:03:55Z' WHERE id = $1")
        .bind(older)
        .execute(&db)
        .await
        .unwrap();
    sqlx::query("UPDATE deliveries SET first_tried_in = gen_random_uuid() WHERE id = $1")
        .bind(newer)
        .execute(&db)
        .await
        .unwrap();

    let page = open(&db, "/sending").await;

    let marked = "First tried before a restore";
    assert_in_order(
        &page,
        &[
            &format!("href=\"/sending/{older}:1\">{older}:1</a>"),
            "24 Dec 2026, 17:03:55",
            "Moss household",
            "<dd>3</dd>",
            &format!("href=\"/sending/{newer}:1\">{newer}:1</a>"),
            marked,
        ],
    );
    assert_eq!(page.text.matches(marked).count(), 1, "{}", page.text);
    assert_says_nothing_of_the_mail(&page);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn uncertain_deliveries_are_paged_without_missing_or_repeating_one(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    many_uncertain(&joel, 120).await;

    let mut found = BTreeSet::new();
    for (number, expected) in [(1, 50), (2, 50), (3, 20), (4, 0)] {
        let page = open(&db, &format!("/sending?page={number}")).await;
        let names: Vec<&str> = page
            .text
            .split("href=\"/sending/")
            .skip(1)
            .filter_map(|rest| rest.split_once('"'))
            .map(|(name, _)| name)
            .collect();
        assert_eq!(names.len(), expected, "{number}");
        found.extend(names.into_iter().map(str::to_owned));
        let more = page.text.contains(&format!("page={}\"", number + 1));
        assert_eq!(more, number < 3, "{number}");
        let no_more = page.text.contains("no more uncertain Deliveries");
        assert_eq!(no_more, number == 4, "{number}");
        // How many there are in all, whichever page it is.
        assert_in_order(&page, &["<dt>Uncertain Deliveries</dt><dd>120</dd>"]);
    }
    assert_eq!(found.len(), 120);
}

// A Delivery's own page.

#[sqlx::test(migrator = "MIGRATOR")]
async fn an_uncertain_delivery_says_how_to_find_out_and_offers_three_choices(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let delivery = uncertain(&joel).await;

    let page = open(&db, &format!("/sending/{delivery}:1")).await;

    assert_eq!(page.status, StatusCode::OK, "{}", page.text);
    assert_in_order(
        &page,
        &[
            &format!("<code>{delivery}:1</code>"),
            "Moss household",
            "<dd>3</dd>",
            &format!("journalctl -u posthouse-postfix-outbound | grep {delivery}"),
            "(queue active)",
            ORDINARY,
            &format!("action=\"/sending/{delivery}:1/resend\""),
            &format!("action=\"/sending/{delivery}:1/close-as-sent\""),
            &format!("action=\"/sending/{delivery}:1/close-as-not-sent\""),
        ],
    );
    assert!(!page.text.contains(DOUBTFUL), "{}", page.text);
    assert_says_nothing_of_the_mail(&page);
}

/// The ordinary steps would have it sent a second time.
#[sqlx::test(migrator = "MIGRATOR")]
async fn one_first_tried_before_a_restore_has_steps_of_its_own(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let delivery = uncertain(&joel).await;
    let before = history(&db).await;
    let path = format!("/sending/{delivery}:1");
    joel.sql("UPDATE deliveries SET first_tried_in = (SELECT id FROM histories)")
        .await;
    let none = open(&db, &path).await;
    assert_in_order(&none, &[DOUBTFUL, "No restore is on record"]);

    for at in ["2126-12-24 17:03:55Z", "2126-12-25 08:00:01Z"] {
        restore(&db).await;
        history(&db).await;
        sqlx::query(
            "UPDATE histories SET began_at = $1::timestamptz
             WHERE id = (SELECT id FROM histories WHERE id <> $2 ORDER BY timeline DESC LIMIT 1)",
        )
        .bind(at)
        .bind(before)
        .execute(&db)
        .await
        .unwrap();
    }
    let page = open(&db, &path).await;

    assert_in_order(
        &page,
        &[
            DOUBTFUL,
            "24 Dec 2126, 17:03:55",
            "25 Dec 2126, 08:00:01",
            "/resend\"",
        ],
    );
    for not_so in [ORDINARY, "No restore is on record"] {
        assert!(!page.text.contains(not_so), "{not_so}: {}", page.text);
    }

    // Resent, it goes under its own ID, so the ordinary steps settle it from then on.
    joel.sql("UPDATE deliveries SET handovers = 2").await;
    let page = open(&db, &format!("/sending/{delivery}:2")).await;
    assert_in_order(&page, &[ORDINARY]);
    assert!(!page.text.contains(DOUBTFUL), "{}", page.text);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn each_choice_settles_it_with_a_reason_by_the_one_who_is_signed_in(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    for (choice, state) in CHOICES {
        let delivery = uncertain(&joel).await;
        let name = format!("{delivery}:1");

        for reason in ["", "  \t ", &"x".repeat(201), "one\ntwo"] {
            let page = choose(&db, OPERATOR, &name, choice, reason).await;
            assert_eq!(page.status, StatusCode::UNPROCESSABLE_ENTITY);
            // Only the form that was sent says so.
            assert_eq!(page.text.matches("<form ").count(), 3, "{}", page.text);
            for form in page.text.split("<form ").skip(1) {
                let sent = form.contains(&format!("/{choice}\""));
                for says in ["aria-invalid", "class=\"error\"", "autofocus"] {
                    assert_eq!(form.contains(says), sent, "{choice}: {form}");
                }
            }
        }
        let path = format!("/sending/{name}/{choice}");
        let elsewhere = Some("https://example.net");
        let refused = submit(&db, OPERATOR, &path, &[("reason", "x")], elsewhere).await;
        assert_eq!(refused.status, StatusCode::FORBIDDEN);
        assert_eq!(joel.state(delivery).await, "uncertain");

        let done = choose(&db, OPERATOR, &name, choice, " the log says ").await;

        assert_eq!(done.status, StatusCode::SEE_OTHER, "{}", done.text);
        assert_eq!(done.location(), format!("/sending?done={choice}"));
        assert_eq!(joel.state(delivery).await, state);
        let entry: Value = sqlx::query_scalar(
            "SELECT to_jsonb(e) FROM audit_entries e
             WHERE table_name = 'deliveries' AND row_id = $1",
        )
        .bind(delivery.to_string())
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(
            entry["actor"],
            "operator: operator@example.com: the log says"
        );
        assert_eq!(entry["after"], json!({ "state": state, "handovers": 1 }));
        assert_eq!(entry["ip"], "100.64.0.7");
        let list = open(&db, done.location()).await;
        assert_in_order(&list, &["role=\"status\"", "Uncertain Deliveries"]);
        assert!(!list.text.contains(&name), "{}", list.text);
    }
}

// One that is settled already.

#[sqlx::test(migrator = "MIGRATOR")]
async fn the_second_to_settle_one_is_told_what_the_first_did(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    for (choice, did, state) in [
        ("resend", "Sent again", "Waiting"),
        ("close-as-sent", "Closed as sent", "Handed over"),
        ("close-as-not-sent", "Closed as not sent", "Failed"),
    ] {
        let name = format!("{}:1", uncertain(&joel).await);
        choose(&db, COLLEAGUE, &name, choice, "the log says").await;

        // What happened matters more than a reason that is missing.
        for reason in ["I looked too", " "] {
            for (second, _) in CHOICES {
                let page = choose(&db, OPERATOR, &name, second, reason).await;
                assert_eq!(page.status, StatusCode::CONFLICT, "{choice}, {second}");
                assert_in_order(
                    &page,
                    &[
                        "settled already, so nothing was changed",
                        did,
                        "colleague@example.com: the log says",
                        state,
                    ],
                );
                for not_so in ["<form", "omeone else", "I looked too", ORDINARY] {
                    assert!(!page.text.contains(not_so), "{not_so}: {}", page.text);
                }
            }
        }
        // Opened afresh, nobody tried to change anything.
        let page = open(&db, &format!("/sending/{name}")).await;
        assert_eq!(page.status, StatusCode::OK);
        assert_in_order(&page, &[did, "colleague@example.com: the log says"]);
        assert!(!page.text.contains("nothing was changed"), "{}", page.text);
    }
}

/// Both have asked before either is answered.
#[sqlx::test(migrator = "MIGRATOR")]
async fn of_two_who_settle_one_at_once_the_second_changes_nothing(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let delivery = uncertain(&joel).await;
    let name = format!("{delivery}:1");
    let mut held = db.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM deliveries WHERE id = $1 FOR UPDATE")
        .bind(delivery)
        .execute(&mut *held)
        .await
        .unwrap();

    let (sent, not_sent, ()) = tokio::join!(
        choose(&db, OPERATOR, &name, "close-as-sent", "it went"),
        choose(&db, COLLEAGUE, &name, "close-as-not-sent", "it never went"),
        async {
            until_blocked(&db, 2).await;
            held.rollback().await.unwrap();
        }
    );

    let (state, second, first) = match sent.status {
        StatusCode::SEE_OTHER => ("handed_over", not_sent, "operator@example.com: it went"),
        _ => ("failed", sent, "colleague@example.com: it never went"),
    };
    assert_eq!(second.status, StatusCode::CONFLICT, "{}", second.text);
    assert_in_order(&second, &["nothing was changed", first]);
    assert_eq!(joel.state(delivery).await, state);
    let entries: i64 =
        sqlx::query_scalar("SELECT count(*) FROM audit_entries WHERE table_name = 'deliveries'")
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(entries, 1);
}

/// Postfix's report proves that it had the message.
#[sqlx::test(migrator = "MIGRATOR")]
async fn one_that_postfixs_report_settled_says_that_nobody_did(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let delivery = uncertain(&joel).await;
    let failed = [("ann@example.org", "5.1.1", NO_SUCH)];
    let answer = Listening::start(&joel)
        .await
        .bring(&report_on(delivery, &failed))
        .await;
    assert_eq!(answer, "250 2.0.0 Delivered");

    let page = choose(&db, OPERATOR, &format!("{delivery}:1"), "resend", "x").await;

    assert_eq!(page.status, StatusCode::CONFLICT, "{}", page.text);
    assert_in_order(
        &page,
        &["nothing was changed", "Nobody. Postfix said", "Handed over"],
    );
    assert_eq!(joel.state(delivery).await, "handed_over");
}

/// It has been resent, and that is in doubt too.
#[sqlx::test(migrator = "MIGRATOR")]
async fn an_old_page_never_settles_a_later_handover(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let delivery = uncertain(&joel).await;
    let first = format!("{delivery}:1");
    choose(&db, COLLEAGUE, &first, "resend", "no line in the log").await;
    joel.postfix.on_data(OnData::CloseAfter);
    joel.work_again().await;
    assert_eq!(joel.state(delivery).await, "uncertain");

    let page = choose(&db, OPERATOR, &first, "close-as-not-sent", "x").await;

    assert_eq!(page.status, StatusCode::CONFLICT);
    assert_in_order(
        &page,
        &[
            "nothing was changed",
            "Sent again",
            "colleague@example.com: no line in the log",
            &format!("href=\"/sending/{delivery}:2\""),
        ],
    );
    assert_eq!(joel.state(delivery).await, "uncertain");

    // Nor is what was done to the first said of the second, and the other way round.
    joel.sql("UPDATE deliveries SET state = 'handed_over', taken_handovers = '{2}', handovers = 2")
        .await;
    let second = open(&db, &format!("/sending/{delivery}:2")).await;
    assert_in_order(&second, &["Nobody. Postfix said"]);
    assert!(!second.text.contains("no line in"), "{}", second.text);
    joel.sql("UPDATE deliveries SET state = 'uncertain', taken_handovers = '{}'")
        .await;
    assert!(joel.settle(delivery, 2, Settle::NotSent).await);
    let first = open(&db, &format!("/sending/{first}")).await;
    assert_in_order(&first, &["colleague@example.com: no line", "Failed"]);
    assert!(!first.text.contains("looked in the log"), "{}", first.text);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn one_the_audit_trail_no_longer_has_says_so(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let delivery = uncertain(&joel).await;
    assert!(joel.settle(delivery, 1, Settle::Sent).await);
    joel.sql("TRUNCATE audit_entries").await;

    let page = open(&db, &format!("/sending/{delivery}:1")).await;

    assert_in_order(&page, &["The audit trail doesn&#39;t say.", "Handed over"]);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_name_that_names_no_handover_is_no_page(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let delivery = uncertain(&joel).await;
    for name in [
        format!("{delivery}"),
        format!("{delivery}:0"),
        format!("{delivery}:2"),
        format!("{delivery}:x"),
        format!("{}:1", Uuid::new_v4()),
        "x:1".to_owned(),
    ] {
        let page = open(&db, &format!("/sending/{name}")).await;
        assert_eq!(page.status, StatusCode::NOT_FOUND, "{name}");
        let page = choose(&db, OPERATOR, &name, "resend", "x").await;
        assert_eq!(page.status, StatusCode::NOT_FOUND, "{name}");
    }
    assert_eq!(joel.state(delivery).await, "uncertain");
}

// Suppressed addresses.

/// Suppresses this address, an hour after the one before, and gives its ID.
async fn suppress(db: &PgPool, workspace: Uuid, address: &str) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO suppressed_addresses (workspace_id, address, suppressed_at)
         SELECT $1, $2, timestamptz '2026-12-24 17:03:55Z' + count(*) * interval '1 hour'
         FROM suppressed_addresses
         RETURNING id",
    )
    .bind(workspace)
    .bind(address)
    .fetch_one(&mut setup(db).await)
    .await
    .unwrap()
}

async fn suppressed(db: &PgPool) -> Vec<String> {
    sqlx::query_scalar("SELECT address FROM suppressed_addresses ORDER BY address")
        .fetch_all(db)
        .await
        .unwrap()
}

async fn clear(db: &PgPool, workspace: Uuid, id: Uuid, reason: &str) -> Page {
    let workspace = workspace.to_string();
    let fields = [
        ("workspace", &*workspace),
        ("page", "1"),
        ("reason", reason),
    ];
    let path = format!("/suppressed/{id}/clear");
    submit(db, OPERATOR, &path, &fields, Some(ORIGIN)).await
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_workspaces_suppressed_addresses_are_listed_the_oldest_first(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let elsewhere = workspace(&db, "Elsewhere").await;
    suppress(&db, joel.workspace, "zoe@example.org").await;
    suppress(&db, joel.workspace, "ann@example.org").await;
    suppress(&db, elsewhere, "bob@example.org").await;

    for asked in [&joel.workspace.to_string(), "example.com", "+Example.COM+"] {
        let page = open(&db, &format!("/suppressed?workspace={asked}")).await;
        assert_eq!(page.status, StatusCode::OK, "{asked}: {}", page.text);
        assert_in_order(
            &page,
            &[
                "Moss household",
                "zoe@example.org",
                "24 Dec 2026, 17:03:55",
                "ann@example.org",
                "24 Dec 2026, 18:03:55",
            ],
        );
        assert!(!page.text.contains("bob@"), "{}", page.text);
        // No address of a page has one, nor what a form sends.
        for attribute in ["href=\"", "action=\"", "value=\"", "<title>"] {
            for rest in page.text.split(attribute).skip(1) {
                let value = rest.split(['"', '<']).next().unwrap();
                assert!(!value.contains('@'), "{attribute}{value}");
            }
        }
    }
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn nothing_asked_nobody_there_and_none_each_say_so(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    const ASK: &str = "Give a Workspace to see its Suppressed addresses";
    const UNKNOWN: &str = "No Workspace has that ID, or has that Domain past Unverified";
    const ADDRESS: &str = "Give the Domain alone";
    const NONE: &str = "has no Suppressed addresses";
    sqlx::query("INSERT INTO domains (workspace_id, name) VALUES ($1, 'unverified.test')")
        .bind(joel.workspace)
        .execute(&mut setup(&db).await)
        .await
        .unwrap();
    let nobody = Uuid::now_v7().to_string();
    let wrong = StatusCode::UNPROCESSABLE_ENTITY;
    for (asked, status, says) in [
        ("", StatusCode::OK, ASK),
        ("?workspace=", StatusCode::OK, ASK),
        ("?workspace=example.com", StatusCode::OK, NONE),
        ("?workspace=unverified.test", wrong, UNKNOWN),
        ("?workspace=example.net", wrong, UNKNOWN),
        ("?workspace=%00", StatusCode::OK, ASK),
        (&format!("?workspace={nobody}"), wrong, UNKNOWN),
        ("?workspace=ann@example.com", wrong, ADDRESS),
    ] {
        let page = open(&db, &format!("/suppressed{asked}")).await;
        assert_eq!(page.status, status, "{asked}: {}", page.text);
        for one in [ASK, UNKNOWN, ADDRESS, NONE] {
            assert_eq!(page.text.contains(one), one == says, "{asked}, {one}");
        }
        assert!(!page.text.contains("ann@"), "{}", page.text);
    }
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn suppressed_addresses_are_paged_without_missing_or_repeating_one(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    sqlx::query(
        "INSERT INTO suppressed_addresses (workspace_id, address)
         SELECT $1, 'n' || n || '@example.org' FROM generate_series(1, 120) n",
    )
    .bind(joel.workspace)
    .execute(&mut setup(&db).await)
    .await
    .unwrap();

    let mut found = BTreeSet::new();
    let mut last = Uuid::nil();
    for (number, expected) in [(1, 50), (2, 50), (3, 20), (4, 0)] {
        let page = open(
            &db,
            &format!("/suppressed?workspace=example.com&page={number}"),
        )
        .await;
        let ids: Vec<Uuid> = page
            .text
            .split("action=\"/suppressed/")
            .skip(1)
            .map(|rest| rest.split('/').next().unwrap().parse().unwrap())
            .collect();
        assert_eq!(ids.len(), expected, "{number}");
        last = ids.last().copied().unwrap_or(last);
        found.extend(ids);
        let next = format!("workspace={}&amp;page={}\"", joel.workspace, number + 1);
        assert_eq!(page.text.contains(&next), number < 3, "{number}");
        let no_more = page.text.contains("no more Suppressed addresses");
        assert_eq!(no_more, number == 4, "{number}");
    }
    assert_eq!(found.len(), 120);

    // Refused, one is shown again, though it isn't on the page that was asked for.
    let refused = clear(&db, joel.workspace, last, "").await;
    assert_eq!(refused.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_in_order(
        &refused,
        &["<details class=\"changes\" open>", &last.to_string()],
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn one_is_cleared_with_a_reason_that_holds_no_address(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let ann = suppress(&db, joel.workspace, "ann@example.org").await;
    suppress(&db, joel.workspace, "bob@example.org").await;
    let long = "x".repeat(201);
    for (reason, says) in [
        ("", "Say why"),
        (" \t ", "Say why"),
        (&*long, "Keep the reason to 200"),
        ("one\ntwo", "one line"),
        ("ann@example.org wrote", "no address in it"),
    ] {
        let page = clear(&db, joel.workspace, ann, reason).await;
        assert_eq!(page.status, StatusCode::UNPROCESSABLE_ENTITY, "{reason}");
        assert_in_order(&page, &["ann@example.org", "aria-invalid", says]);
        // Only hers is open, and says so.
        assert_eq!(page.text.matches("aria-invalid").count(), 1, "{reason}");
        assert_eq!(page.text.matches("changes\" open").count(), 1, "{reason}");
    }
    let elsewhere = workspace(&db, "Elsewhere").await;
    let others = clear(&db, elsewhere, ann, "she is back").await;
    assert_eq!(others.status, StatusCode::CONFLICT);
    assert_eq!(suppressed(&db).await.len(), 2);

    let done = clear(&db, joel.workspace, ann, " she is back ").await;

    assert_eq!(done.status, StatusCode::SEE_OTHER, "{}", done.text);
    let list = format!("/suppressed?workspace={}&page=1&done=true", joel.workspace);
    assert_eq!(done.location(), list);
    assert_eq!(suppressed(&db).await, ["bob@example.org"]);
    let page = open(&db, done.location()).await;
    assert_in_order(&page, &["role=\"status\"", "bob@example.org"]);
    assert!(!page.text.contains("ann@"), "{}", page.text);
    let entry: Value = sqlx::query_scalar(
        "SELECT to_jsonb(e) FROM audit_entries e
         WHERE table_name = 'suppressed_addresses' AND action = 'delete'",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(
        entry["actor"],
        "operator: operator@example.com: she is back"
    );
    assert_eq!(entry["row_id"], json!(ann));
    assert!(!entry.to_string().contains("ann@"), "{entry}");
}

/// Both have asked before either is answered.
#[sqlx::test(migrator = "MIGRATOR")]
async fn of_two_who_clear_one_at_once_the_second_changes_nothing(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let ann = suppress(&db, joel.workspace, "ann@example.org").await;
    let mut held = setup(&db).await;
    for sql in ["BEGIN", "SELECT 1 FROM suppressed_addresses FOR UPDATE"] {
        sqlx::query(sql).execute(&mut held).await.unwrap();
    }

    let (one, other, ()) = tokio::join!(
        clear(&db, joel.workspace, ann, "she is back"),
        clear(&db, joel.workspace, ann, "she is back"),
        async {
            until_blocked(&db, 2).await;
            sqlx::query("ROLLBACK").execute(&mut held).await.unwrap();
        }
    );

    let (first, second) = match one.status {
        StatusCode::SEE_OTHER => (one, other),
        _ => (other, one),
    };
    assert_eq!(first.status, StatusCode::SEE_OTHER, "{}", first.text);
    assert_eq!(second.status, StatusCode::CONFLICT, "{}", second.text);
    assert_in_order(&second, &["so nothing was changed"]);
    for not_so in ["omeone else", "ann@"] {
        assert!(!second.text.contains(not_so), "{not_so}: {}", second.text);
    }
}

/// The page was opened before it was cleared, and before another report suppressed it again.
#[sqlx::test(migrator = "MIGRATOR")]
async fn an_old_page_never_clears_one_suppressed_again(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let old = suppress(&db, joel.workspace, "ann@example.org").await;
    clear(&db, joel.workspace, old, "she is back").await;
    let new = suppress(&db, joel.workspace, "ann@example.org").await;

    for reason in ["she is back", " "] {
        let page = clear(&db, joel.workspace, old, reason).await;
        assert_eq!(page.status, StatusCode::CONFLICT, "{}", page.text);
        assert_in_order(
            &page,
            &[
                "so nothing was changed",
                "ann@example.org",
                &new.to_string(),
            ],
        );
    }
    assert_eq!(suppressed(&db).await, ["ann@example.org"]);
}
