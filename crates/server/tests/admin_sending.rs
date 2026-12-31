//! The admin pages that settle uncertain Deliveries and clear Suppressed addresses
//! (docs/sending-mail.md). Who is let in is tested in `admin.rs`, and what settling and clearing do
//! to mail in `handing_over.rs` and `suppressed.rs`.

mod common;

use axum::body::Body;
use axum::http::StatusCode;
use common::admin::{COLLEAGUE, OPERATOR, ORIGIN, assert_in_order, from, open, pages_at, submit};
use common::mail::{history, restore, until_blocked, workspace};
use common::postfix::OnData;
use common::reports::{Listening, NO_SUCH, report_on};
use common::sender::{MESSAGE, Sender};
use common::setup;
use common::web::{Page, load};
use posthouse_server::db::MIGRATOR;
use posthouse_server::deliver::Settle;
use posthouse_server::sending;
use serde_json::{Value, json};
use sqlx::PgPool;
use std::collections::BTreeSet;
use uuid::Uuid;

/// Words only the ordinary steps have, and words only those for one first tried before a restore do.
const ORDINARY: &str = "from before the Delivery was made";
const DOUBTFUL: &str = "Not finding this one in the log proves nothing";

const CHOICES: [(&str, &str); 3] = [
    ("resend", "waiting"),
    ("close-as-sent", "handed_over"),
    ("close-as-not-sent", "failed"),
];

/// Settles it from a page made in this History.
async fn choose_in(
    db: &PgPool,
    login: &str,
    made_in: Uuid,
    name: &str,
    choice: &str,
    reason: &str,
) -> Page {
    let made_in = made_in.to_string();
    let fields = [("history", &*made_in), ("reason", reason)];
    let path = format!("/sending/{name}/{choice}");
    submit(db, login, &path, &fields, Some(ORIGIN)).await
}

/// Settles it from a page made just before.
async fn choose(db: &PgPool, login: &str, name: &str, choice: &str, reason: &str) -> Page {
    choose_in(db, login, history(db).await, name, choice, reason).await
}

/// This many uncertain Deliveries, `apart` from each other, the first the oldest.
async fn many_uncertain(joel: &Sender, count: i32, apart: &str) {
    sqlx::query(
        "INSERT INTO deliveries (workspace_id, mailbox_id, message_id, raw_hash, sender, recipients,
                                 state, handovers, state_changed_at)
         SELECT $1, $2, gen_random_uuid(), sha256('x'), 'joel@example.com',
                array_fill('ann@example.org'::text, ARRAY[n]), 'uncertain', 1,
                now() - interval '1 day' + n * $4::text::interval
         FROM generate_series(1, $3) n",
    )
    .bind(joel.workspace)
    .bind(joel.mailbox)
    .bind(count)
    .bind(apart)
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

/// `bin/operator` acts on production, whichever server's page names it.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_command_is_for_the_server_the_page_is_about(db: PgPool) {
    const WARNING: &str = "<code>bin/operator</code> acts on the production server";
    let joel = Sender::on_a_new_server(&db).await;
    many_uncertain(&joel, 1, "0").await;
    let id: Uuid = sqlx::query_scalar("UPDATE deliveries SET first_tried_in = NULL RETURNING id")
        .fetch_one(&db)
        .await
        .unwrap();
    let read = async |origin: &str, path: &str| {
        let request = from(OPERATOR, "GET", path).body(Body::empty()).unwrap();
        load(&pages_at(&db, origin), request).await
    };
    let delivery = format!("/sending/{id}:1");
    for origin in [
        "http://localhost:8091",
        "http://127.0.0.1:8091",
        "http://[::1]:8091",
        "http://admin.localhost",
    ] {
        let page = read(origin, "/sending").await;
        assert_in_order(&page, &["<code>bin/dev operator turn-sending-on "]);
        assert!(!page.text.contains("bin/operator"), "{}", page.text);
        for doubtful in ["NULL", "gen_random_uuid()"] {
            let sql = format!("UPDATE deliveries SET first_tried_in = {doubtful}");
            sqlx::query(sqlx::AssertSqlSafe(sql))
                .execute(&db)
                .await
                .unwrap();
            let page = read(origin, &delivery).await;
            assert_in_order(&page, &["<code>bin/dev logs "]);
            for production in ["journalctl", "systemctl", "sudo", "postfix-outbound"] {
                assert!(
                    !page.text.contains(production),
                    "{production}: {}",
                    page.text
                );
            }
        }
    }
    for origin in [ORIGIN, "https://localhost.example.net"] {
        let page = read(origin, "/sending").await;
        assert_in_order(
            &page,
            &[
                WARNING,
                "Run it only if this page is production's",
                "leave sending off",
                "<code>bin/operator turn-sending-on ",
            ],
        );
        for doubtful in ["NULL", "gen_random_uuid()"] {
            let sql = format!("UPDATE deliveries SET first_tried_in = {doubtful}");
            sqlx::query(sqlx::AssertSqlSafe(sql))
                .execute(&db)
                .await
                .unwrap();
            let page = read(origin, &delivery).await;
            assert_in_order(
                &page,
                &["the server this page is about", "sudo journalctl "],
            );
            for local in ["bin/dev", "docker"] {
                assert!(!page.text.contains(local), "{local}: {}", page.text);
            }
        }
    }
}

/// The page finds out about the restore by itself, if nothing has yet.
#[sqlx::test(migrator = "MIGRATOR")]
async fn after_a_restore_it_says_to_settle_the_uncertain_ones_first(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    joel.send(MESSAGE).await.unwrap();
    joel.send(MESSAGE).await.unwrap();
    restore(&db).await;

    open(&db, "/sending").await;
    sqlx::query(
        "UPDATE histories SET began_at = CASE WHEN timeline = (SELECT max(timeline) FROM histories)
                                              THEN timestamptz '2026-12-24 23:03:55Z'
                                              ELSE timestamptz '2026-12-01 08:00:00Z' END",
    )
    .execute(&db)
    .await
    .unwrap();
    let page = open(&db, "/sending").await;
    assert_in_order(
        &page,
        &[
            "Sending is off",
            "The database was restored",
            "24 Dec 2026, 23:03:55",
            "<dt>Uncertain Deliveries</dt><dd>2</dd>",
            "<dt>Waiting Deliveries</dt><dd>0</dd>",
            "Settle the 2 uncertain Deliveries below first",
            "bin/operator turn-sending-on \"restored on 2026-12-24\"",
        ],
    );
    assert!(!page.text.contains("on 1 Dec 2026"), "{}", page.text);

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
    let newer = joel.uncertain().await;
    let older = joel.uncertain().await;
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
    // A restore makes them all uncertain at one moment.
    for apart in ["1 minute", "0"] {
        joel.sql("DELETE FROM deliveries").await;
        many_uncertain(&joel, 120, apart).await;
        assert_paged(&db).await;
    }
}

async fn assert_paged(db: &PgPool) {
    let mut found = BTreeSet::new();
    for (number, expected) in [(1, 50), (2, 50), (3, 20), (4, 0)] {
        let page = open(db, &format!("/sending?page={number}")).await;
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
    let delivery = joel.uncertain().await;

    let page = open(&db, &format!("/sending/{delivery}:1")).await;

    assert_eq!(page.status, StatusCode::OK, "{}", page.text);
    assert_in_order(
        &page,
        &[
            &format!("<code>{delivery}:1</code>"),
            "Moss household",
            "<dd>3</dd>",
            // What to find, and what it means.
            &format!("sudo journalctl -u posthouse-postfix-outbound | grep {delivery}"),
            "sudo journalctl -u posthouse-postfix-outbound | grep QUEUE_ID",
            "<code>(queue active)</code>, for any of them:",
            "Postfix took the message. Close it as sent.",
            // Before anybody concludes that it didn't, from what the log hasn't got.
            "Otherwise, check all of these",
            "systemctl is-active posthouse-postfix-outbound",
            &format!(
                "sudo grep -rlF {delivery} \
                 /var/spool/postfix-outbound/{{incoming,active,deferred,hold}}"
            ),
            "don't settle it yet",
            "the server that handed it over",
            ORDINARY,
            "-o short-iso | head -n 2",
            "Postfix didn't stop, crash or start",
            "daemon started",
            "<strong>If every one is so:</strong>",
            "Postfix didn't take it. Send it again, or close it as not sent.",
            "<strong>If any isn't, or you can't tell:</strong>",
            "nobody can know. Close it as not sent, unless a second copy does less harm than none.",
        ],
    );
    assert_offers_each_choice(&page, &format!("{delivery}:1"));
    assert!(!page.text.contains(DOUBTFUL), "{}", page.text);
    assert_says_nothing_of_the_mail(&page);
}

/// Each choice with its own heading, what it does, its form and its button.
fn assert_offers_each_choice(page: &Page, name: &str) {
    let sections: Vec<&str> = page.text.split("<section ").skip(2).collect();
    let choices = [
        [
            ">Send it again</h2>",
            "<strong>If it did go the first time, they all get a second copy.</strong>",
            "/resend\"",
            "Reason for sending it again</label>",
            ">Send it again</button>",
        ],
        [
            ">Close it as sent</h2>",
            "<strong>If it didn't go, they won't find out from us.</strong>",
            "/close-as-sent\"",
            "Reason for closing it as sent</label>",
            ">Close it as sent</button>",
        ],
        [
            ">Close it as not sent</h2>",
            "<strong>Its sender is told</strong>",
            "/close-as-not-sent\"",
            "Reason for closing it as not sent</label>",
            ">Close it as not sent</button>",
        ],
    ];
    assert_eq!(sections.len(), choices.len(), "{}", page.text);
    for (section, [heading, does, action, label, button]) in sections.into_iter().zip(choices) {
        let action = format!("action=\"/sending/{name}{action}");
        let mut rest = section;
        for wanted in [heading, does, "can't be undone", &action, label, button] {
            let found = rest.split_once(wanted);
            rest = found
                .unwrap_or_else(|| panic!("no {wanted:?}: {section}"))
                .1;
        }
    }
}

/// The ordinary steps would have it sent a second time.
#[sqlx::test(migrator = "MIGRATOR")]
async fn one_first_tried_before_a_restore_has_steps_of_its_own(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let delivery = joel.uncertain().await;
    let before = history(&db).await;
    let path = format!("/sending/{delivery}:1");
    joel.sql("UPDATE deliveries SET first_tried_in = (SELECT id FROM histories)")
        .await;
    let none = open(&db, &path).await;
    assert_in_order(
        &none,
        &[
            DOUBTFUL,
            "No restore is on record",
            "Unless step 1 shows that it went, close it as not sent",
            &format!("sudo journalctl -u posthouse-postfix-outbound | grep {delivery}"),
            "<code>(queue active)</code>, close this as sent",
        ],
    );
    assert!(!none.text.contains("Send it again if"), "{}", none.text);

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
            &format!("sudo journalctl -u posthouse-postfix-outbound | grep {delivery}"),
            "<code>(queue active)</code>, close this as sent",
            "has the whole of each time that a restore lost",
            "-o short-iso | head -n 2",
            "didn't stop, crash or start",
            "daemon started",
            "systemctl is-active posthouse-postfix-outbound",
            "<strong>If any of this isn't so, or you can't tell, stop here and close this as \
             not sent.</strong>",
            "For each of those times, list the IDs",
            "| grep X-Posthouse-Delivery",
            "sudo grep -rhao",
            "Look each up in the database's table <code>deliveries</code>",
            "If every one is there, or there were none, this message never went: send it again.",
            "If any isn't, close this as not sent, unless",
        ],
    );
    assert_offers_each_choice(&page, &format!("{delivery}:1"));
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
        let delivery = joel.uncertain().await;
        let name = format!("{delivery}:1");

        for reason in [
            "",
            "  \t ",
            &"x".repeat(201),
            "one\ntwo",
            "ann@example.org has it",
        ] {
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
        let page = choose(&db, OPERATOR, &name, choice, "ann@example.org has it").await;
        assert_in_order(
            &page,
            &["no address in it", "since the audit trail keeps it"],
        );
        let path = format!("/sending/{name}/{choice}");
        // A form that doesn't say when its page was made is none of ours.
        let odd = submit(&db, OPERATOR, &path, &[("reason", "x")], Some(ORIGIN)).await;
        assert_eq!(odd.status, StatusCode::BAD_REQUEST);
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
        let name = format!("{}:1", joel.uncertain().await);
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
        assert_says_nothing_of_the_mail(&page);
        assert!(!page.text.contains("nothing was changed"), "{}", page.text);
    }
}

/// Both have asked before either is answered.
#[sqlx::test(migrator = "MIGRATOR")]
async fn of_two_who_settle_one_at_once_the_second_changes_nothing(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let delivery = joel.uncertain().await;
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
    let delivery = joel.uncertain().await;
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
    let delivery = joel.uncertain().await;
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
    let delivery = joel.uncertain().await;
    assert!(joel.settle(delivery, 1, Settle::Sent).await);
    joel.sql("TRUNCATE audit_entries").await;

    let page = open(&db, &format!("/sending/{delivery}:1")).await;

    assert_in_order(&page, &["The audit trail doesn&#39;t say.", "Handed over"]);
}

/// Someone settled it, though Postfix is known to have taken it, or another handover.
#[sqlx::test(migrator = "MIGRATOR")]
async fn nobody_is_said_to_have_settled_one_only_if_nobody_can_have(db: PgPool) {
    const NOBODY: &str = "Nobody. Postfix said";
    const UNKNOWN: &str = "The audit trail doesn&#39;t say.";
    const UNNUMBERED: &str =
        "has a settlement of this Delivery, but doesn&#39;t say of which handover";
    let joel = Sender::allowed(&db).await;
    let delivery = joel.uncertain().await;
    let says = async |handover: i32, wanted: &str| {
        let page = open(&db, &format!("/sending/{delivery}:{handover}")).await;
        for one in [NOBODY, UNKNOWN, UNNUMBERED] {
            let shown = page.text.contains(one);
            assert_eq!(shown, one == wanted, "{one}: {}", page.text);
        }
    };
    joel.sql("UPDATE deliveries SET state = 'handed_over', handovers = 3, taken_handovers = '{2}'")
        .await;
    says(2, NOBODY).await;
    // Only another was taken.
    says(1, UNKNOWN).await;
    says(3, UNKNOWN).await;

    // As an older build recorded it.
    sqlx::query(
        "INSERT INTO audit_entries (actor, table_name, row_id, action, before, after)
         VALUES ('operator: looked', 'deliveries', $1, 'update',
                 '{\"state\": \"uncertain\"}', '{\"state\": \"handed_over\"}')",
    )
    .bind(delivery.to_string())
    .execute(&db)
    .await
    .unwrap();
    for handover in 1..=3 {
        says(handover, UNNUMBERED).await;
    }

    // Its entry may have expired, since entries are kept for 12 months.
    joel.sql("TRUNCATE audit_entries").await;
    joel.sql("UPDATE deliveries SET created_at = now() - interval '13 months'")
        .await;
    says(2, UNKNOWN).await;
}

/// A backup can have as uncertain a Delivery that was looked up, and sent again, after it was made.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_page_from_before_a_restore_settles_nothing(db: PgPool) {
    const RESTORED: &str = "The database was restored since this page was opened";
    let joel = Sender::allowed(&db).await;
    let delivery = joel.uncertain().await;
    let name = format!("{delivery}:1");
    let page = open(&db, &format!("/sending/{name}")).await;
    let made_in = history(&db).await;
    let field = format!("name=\"history\" value=\"{made_in}\"");
    assert_eq!(page.text.matches(&field).count(), 3, "{}", page.text);
    restore(&db).await;

    for (choice, _) in CHOICES {
        for reason in ["the log says", " "] {
            let page = choose_in(&db, OPERATOR, made_in, &name, choice, reason).await;
            assert_eq!(page.status, StatusCode::CONFLICT, "{}", page.text);
            assert_in_order(
                &page,
                &[RESTORED, "nothing was changed", "Look at the log again"],
            );
            // It can be settled from here, once they have looked, with nothing filled in.
            let now = format!("name=\"history\" value=\"{}\"", history(&db).await);
            assert_eq!(page.text.matches(&now).count(), 3, "{}", page.text);
            for not_so in ["the log says", "aria-invalid", &field] {
                assert!(!page.text.contains(not_so), "{not_so}: {}", page.text);
            }
        }
    }
    assert_eq!(joel.state(delivery).await, "uncertain");

    // The backup may have it as settled, or not at all.
    joel.sql("UPDATE deliveries SET state = 'failed'").await;
    let settled = choose_in(&db, OPERATOR, made_in, &name, "resend", "x").await;
    assert_eq!(settled.status, StatusCode::CONFLICT);
    assert_in_order(&settled, &[RESTORED, "Failed"]);
    joel.sql("DELETE FROM deliveries").await;
    let gone = choose_in(&db, OPERATOR, made_in, &name, "resend", "x").await;
    assert_eq!(gone.status, StatusCode::CONFLICT);
    assert_in_order(&gone, &["The database was restored", "nothing was changed"]);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_name_that_names_no_handover_is_no_page(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let delivery = joel.uncertain().await;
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
