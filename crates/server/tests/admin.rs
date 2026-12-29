//! The admin pages (docs/adr/0029): who is let in, the audit trail's filters,
//! the job queue, running a dead job again, and deciding a Review.

mod common;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use common::reports::{Listening, NO_SUCH, report_on};
use common::reviews;
use common::sender::{MESSAGE, Sender};
use common::web::{Page, load, sign_up};
use common::{PASSWORD, app, setup};
use posthouse_server::admin::{self, Listener, Settings};
use posthouse_server::audit::{self, Actor};
use posthouse_server::checks::reviews::{Reason, raise};
use posthouse_server::db::MIGRATOR;
use posthouse_server::deliver::{self, DELIVER_JOB, Settle};
use posthouse_server::jobs::{self, Kinds, NewJob, Ran, RunAgain};
use posthouse_server::state::{AppState, Settings as ServerSettings};
use posthouse_server::{sending, suppressed};
use serde_json::{Value, json};
use sqlx::{PgPool, Postgres, Transaction};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use uuid::Uuid;

const ORIGIN: &str = "https://mx1.example.ts.net:8443";
const OPERATOR: &str = "operator@example.com";

fn settings() -> Settings {
    Settings {
        socket: "/nowhere".into(),
        origin: ORIGIN.into(),
        logins: vec![OPERATOR.into()],
    }
}

fn pages(db: &PgPool) -> Router {
    let state = AppState::new(db.clone(), ServerSettings::default()).expect("valid settings");
    admin::router(state, settings())
}

/// A request as `tailscale serve` passes it on from this person.
fn from(login: &str, method: &str, path: &str) -> axum::http::request::Builder {
    Request::builder()
        .method(method)
        .uri(path)
        .header("tailscale-user-login", login)
        .header("x-forwarded-for", "100.64.0.7")
}

async fn open(db: &PgPool, path: &str) -> Page {
    let request = from(OPERATOR, "GET", path).body(Body::empty()).unwrap();
    load(&pages(db), request).await
}

/// Submits a form that holds a reason, and the state its page showed if it names one.
async fn post_reason(
    db: &PgPool,
    path: &str,
    reason: &str,
    seen: Option<&str>,
    origin: Option<&str>,
) -> Page {
    let fields = [Some(("reason", reason)), seen.map(|seen| ("seen", seen))];
    let body = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(fields.into_iter().flatten())
        .finish();
    let mut request = from(OPERATOR, "POST", path)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
    if let Some(origin) = origin {
        request = request.header(header::ORIGIN, origin);
    }
    load(&pages(db), request.body(Body::from(body)).unwrap()).await
}

async fn run_again_from(db: &PgPool, id: Uuid, reason: &str, origin: Option<&str>) -> Page {
    post_reason(db, &format!("/jobs/{id}/run-again"), reason, None, origin).await
}

async fn run_again(db: &PgPool, id: Uuid, reason: &str) -> Page {
    run_again_from(db, id, reason, Some(ORIGIN)).await
}

/// A job, due now, or one that has died. A real death leaves the job's next run an hour away, as its
/// last failure set it.
async fn job(db: &PgPool, kind: &str, key: Option<&str>, attempts: i32, dead: bool) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO jobs (kind, key, payload, attempts, last_error, dead_at, run_at)
         VALUES ($1, $2, '{\"to\": \"payload@example.net\"}', $3,
                 CASE WHEN $3 > 0 THEN 'the error of ' || $1 END,
                 CASE WHEN $4 THEN now() END,
                 CASE WHEN $4 THEN now() + interval '1 hour' ELSE now() END)
         RETURNING id",
    )
    .bind(kind)
    .bind(key)
    .bind(attempts)
    .bind(dead)
    .fetch_one(db)
    .await
    .unwrap()
}

/// A job's whole row.
async fn row(db: &PgPool, id: Uuid) -> Value {
    sqlx::query_scalar("SELECT to_jsonb(j) FROM jobs j WHERE id = $1")
        .bind(id)
        .fetch_one(db)
        .await
        .unwrap()
}

async fn is_due(db: &PgPool, id: Uuid) -> bool {
    sqlx::query_scalar("SELECT run_at <= now() FROM jobs WHERE id = $1")
        .bind(id)
        .fetch_one(db)
        .await
        .unwrap()
}

/// The audit trail's entries about jobs.
async fn job_entries(db: &PgPool) -> Vec<Value> {
    sqlx::query_scalar("SELECT to_jsonb(e) FROM audit_entries e WHERE table_name = 'jobs'")
        .fetch_all(db)
        .await
        .unwrap()
}

async fn is_dead(db: &PgPool, id: Uuid) -> bool {
    sqlx::query_scalar("SELECT dead_at IS NOT NULL FROM jobs WHERE id = $1")
        .bind(id)
        .fetch_one(db)
        .await
        .unwrap()
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_request_that_does_not_say_who_it_is_from_is_refused(db: PgPool) {
    let app = pages(&db);
    for path in ["/", "/audit", "/jobs", "/assets/admin.css", "/nothing"] {
        // As serve passes on a tagged device's request: with no login.
        let request = Request::builder()
            .uri(path)
            .header("x-forwarded-for", "100.64.0.7")
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            load(&app, request).await.status,
            StatusCode::FORBIDDEN,
            "{path}"
        );
    }
    let twice = from(OPERATOR, "GET", "/audit")
        .header("tailscale-user-login", "someone@example.com")
        .body(Body::empty())
        .unwrap();
    assert_eq!(load(&app, twice).await.status, StatusCode::FORBIDDEN);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn only_someone_on_the_list_is_let_in(db: PgPool) {
    let app = pages(&db);
    for (login, status) in [
        (OPERATOR, StatusCode::OK),
        ("Operator@Example.com", StatusCode::OK),
        ("someone@example.com", StatusCode::FORBIDDEN),
        ("operator@example.com.example.net", StatusCode::FORBIDDEN),
        ("", StatusCode::FORBIDDEN),
    ] {
        let request = from(login, "GET", "/audit").body(Body::empty()).unwrap();
        assert_eq!(load(&app, request).await.status, status, "{login:?}");
    }
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn the_website_and_its_session_give_no_way_in(db: PgPool) {
    let website = app(db.clone());
    let session = sign_up(&website, OPERATOR, PASSWORD).await;

    let request = Request::builder()
        .uri("/audit")
        .header(header::COOKIE, &session)
        .header("x-forwarded-for", "100.64.0.7")
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        load(&pages(&db), request).await.status,
        StatusCode::FORBIDDEN
    );

    for path in ["/audit", "/jobs", "/assets/admin.css"] {
        let request = from(OPERATOR, "GET", path)
            .header(header::COOKIE, &session)
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            load(&website, request).await.status,
            StatusCode::NOT_FOUND,
            "{path}"
        );
    }
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_change_asked_for_by_another_site_is_refused(db: PgPool) {
    let id = job(&db, "rdap-age", None, 8, true).await;
    for origin in [Some("https://example.net"), Some("null"), None] {
        let page = run_again_from(&db, id, "testing", origin).await;
        assert_eq!(page.status, StatusCode::FORBIDDEN, "{origin:?}");
    }
    assert!(is_dead(&db, id).await);
    // Nor can another site show the pages in a frame, to have a click stolen.
    let policy = &open(&db, "/jobs").await.headers[header::CONTENT_SECURITY_POLICY];
    assert!(policy.to_str().unwrap().contains("frame-ancestors 'none'"));
}

/// An entry of its own, so each filter has something to leave out. `marker`
/// is the Workspace name it shows.
async fn entry(
    db: &PgPool,
    at: &str,
    workspace: Uuid,
    user: Option<Uuid>,
    actor: &str,
    marker: &str,
) {
    sqlx::query(
        "INSERT INTO audit_entries (at, actor, workspace_id, user_id, table_name, row_id, action, after)
         VALUES ($1::timestamptz, $2, $3, $4, 'workspaces', $3::text, 'create',
                 jsonb_build_object('name', $5::text))",
    )
    .bind(at)
    .bind(actor)
    .bind(workspace)
    .bind(user)
    .bind(marker)
    .execute(db)
    .await
    .unwrap();
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn the_audit_trail_is_filtered_by_workspace_person_table_and_time(db: PgPool) {
    let website = app(db.clone());
    sign_up(&website, "ann@one.example", PASSWORD).await;
    let ann: Uuid = sqlx::query_scalar("SELECT id FROM users")
        .fetch_one(&db)
        .await
        .unwrap();
    let (one, two) = (Uuid::now_v7(), Uuid::now_v7());
    let now: String = sqlx::query_scalar("SELECT to_char(now() AT TIME ZONE 'UTC', 'YYYY-MM-DD')")
        .fetch_one(&db)
        .await
        .unwrap();
    let morning = format!("{now} 09:00Z");
    let evening = format!("{now} 21:00Z");
    entry(&db, &morning, one, None, "clean-up", "First Workspace").await;
    entry(&db, &evening, two, Some(ann), "clean-up", "About Ann").await;
    let by_ann = format!("user:{ann} web-session:{}", Uuid::now_v7());
    entry(&db, &evening, two, None, &by_ann, "By Ann").await;

    let markers = ["First Workspace", "About Ann", "By Ann"];
    let cases = [
        ("table=workspaces".to_owned(), vec![0, 1, 2]),
        ("workspace=first+workspace".to_owned(), vec![0]),
        (format!("workspace={two}"), vec![1, 2]),
        // What was done to them, and what they did.
        (
            "person=Ann@one.example&table=workspaces".to_owned(),
            vec![1, 2],
        ),
        ("table=users".to_owned(), vec![]),
        (format!("table=workspaces&until={now}T12:00"), vec![0]),
        (
            format!("table=workspaces&from={now}T21:00&until={now}T21:01"),
            vec![1, 2],
        ),
        (format!("workspace={two}&until={now}T12:00"), vec![]),
    ];
    for (query, expected) in cases {
        let page = open(&db, &format!("/audit?{query}")).await;
        assert_eq!(page.status, StatusCode::OK, "{query}: {}", page.text);
        for (n, marker) in markers.iter().enumerate() {
            let shown = page.text.contains(&format!("<code>{marker}</code>"));
            assert_eq!(shown, expected.contains(&n), "{marker} for {query}");
        }
    }
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_filter_that_means_nothing_is_an_error_not_an_empty_list(db: PgPool) {
    for (query, says) in [
        ("workspace=nobody", "no Workspace with that name"),
        (
            "person=nobody@example.com",
            "Nobody has signed up with that address",
        ),
        ("table=messages", "doesn&#39;t cover that table"),
        ("from=yesterday", "Give a date and time"),
        (
            "from=2026-12-02T00:00&until=2026-12-01T00:00",
            "later than the first",
        ),
    ] {
        let page = open(&db, &format!("/audit?{query}")).await;
        assert_eq!(page.status, StatusCode::UNPROCESSABLE_ENTITY, "{query}");
        assert!(page.text.contains(says), "{query}: {}", page.text);
        assert!(!page.text.contains("No entries match"), "{query}");
    }
    let odd = open(&db, "/audit?older_than=x").await;
    assert_eq!(odd.status, StatusCode::BAD_REQUEST);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn the_audit_trail_is_paged_without_missing_or_repeating_an_entry(db: PgPool) {
    let workspace = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO audit_entries (actor, workspace_id, table_name, row_id, action)
         SELECT 'clean-up', $1, 'workspaces', 'row-' || n || '-', 'update'
         FROM generate_series(1, 120) n",
    )
    .bind(workspace)
    .execute(&db)
    .await
    .unwrap();

    let mut path = format!("/audit?workspace={workspace}");
    let mut found = Vec::new();
    for expected in [50, 50, 20] {
        let page = open(&db, &path).await;
        let rows: Vec<u32> = page
            .text
            .split("<code>row-")
            .skip(1)
            .map(|rest| rest.split('-').next().unwrap().parse().unwrap())
            .collect();
        assert_eq!(rows.len(), expected, "{path}");
        found.extend(rows);
        let older = page
            .text
            .split("href=\"")
            .find(|link| link.contains("older_than="));
        match older {
            Some(link) => {
                path = link
                    .split('"')
                    .next()
                    .unwrap()
                    .replace("&#38;", "&")
                    .replace("&amp;", "&")
            }
            None => assert_eq!(found.len(), 120),
        }
    }
    assert_eq!(found, (1..=120).rev().collect::<Vec<u32>>());
}

// Such as a list of addresses not to send to, whose key names one.
#[sqlx::test(migrator = "MIGRATOR")]
async fn an_entry_about_a_table_nobody_has_checked_shows_no_values(db: PgPool) {
    sqlx::raw_sql(
        "CREATE TABLE unchecked (recipient text PRIMARY KEY, subject text);
         CREATE TRIGGER audit AFTER INSERT ON unchecked
             FOR EACH ROW EXECUTE FUNCTION audit_row('', '');",
    )
    .execute(&db)
    .await
    .unwrap();
    sqlx::query("INSERT INTO unchecked VALUES ('someone@example.net', 'Lunch on Friday')")
        .execute(&mut setup(&db).await)
        .await
        .unwrap();

    let page = open(&db, "/audit?table=unchecked").await;

    assert_eq!(page.status, StatusCode::OK);
    assert!(page.text.contains("not shown"), "{}", page.text);
    for hidden in ["someone@example.net", "Lunch on Friday"] {
        assert!(!page.text.contains(hidden), "{}", page.text);
    }
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn who_let_a_workspace_send_or_paused_it_is_shown_with_when(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    joel.pause().await;
    let limit = std::num::NonZeroU32::new(76543);
    posthouse_server::daily_limit::set(&db, joel.workspace, limit, "many bounces")
        .await
        .unwrap();
    let times: Vec<String> = sqlx::query_scalar(
        "SELECT unnest(ARRAY[to_jsonb(sending_first_allowed_at), to_jsonb(sending_paused_at)]) #>> '{}'
         FROM workspaces",
    )
    .fetch_all(&db)
    .await
    .unwrap();

    let page = open(&db, "/audit?table=workspaces").await;

    for shown in ["operator: placement tests", "operator: looks like spam"]
        .into_iter()
        .chain(times.iter().map(String::as_str))
        .chain(["sending_allowed", "operator: many bounces", "76543"])
    {
        assert!(page.text.contains(shown), "{shown}: {}", page.text);
    }
    assert!(!page.text.contains("not shown"), "{}", page.text);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn turning_sending_on_is_shown_with_when_and_for_which_history(db: PgPool) {
    sending::turn_on(&db, "settled what the backup had")
        .await
        .unwrap();
    let (history, at): (Uuid, String) =
        sqlx::query_as("SELECT history_id, to_jsonb(turned_on_at) #>> '{}' FROM sending_histories")
            .fetch_one(&db)
            .await
            .unwrap();

    let page = open(&db, "/audit?table=sending_histories").await;

    for shown in [
        "operator: settled what the backup had",
        &history.to_string(),
        &at,
    ] {
        assert!(page.text.contains(shown), "{shown}: {}", page.text);
    }
    assert!(!page.text.contains("not shown"), "{}", page.text);
}

/// Both that a report suppressed an address, and that an operator cleared it.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_suppressed_address_shows_when_and_why_but_not_whose(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let delivery = joel.send(MESSAGE).await.unwrap();
    joel.work().await;
    let failed = [("ann@example.org", "5.1.1", NO_SUCH)];
    Listening::start(&joel)
        .await
        .bring(&report_on(delivery, &failed))
        .await;
    let (id, at): (Uuid, String) =
        sqlx::query_as("SELECT id, to_jsonb(suppressed_at) #>> '{}' FROM suppressed_addresses")
            .fetch_one(&db)
            .await
            .unwrap();
    let cleared = suppressed::clear(&db, joel.workspace, "ann@example.org", "she is back").await;
    assert!(cleared.unwrap());

    let page = open(&db, "/audit?table=suppressed_addresses").await;

    assert_eq!(page.status, StatusCode::OK, "{}", page.text);
    for shown in [
        &id.to_string(),
        &at,
        "Moss household",
        "ingest",
        "operator: she is back",
        "Created",
        "Deleted",
    ] {
        assert!(page.text.contains(shown), "{shown}: {}", page.text);
    }
    assert!(!page.text.contains("ann@"), "{}", page.text);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_settled_delivery_shows_its_states_and_nothing_else(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let delivery = joel.send(MESSAGE).await.unwrap();
    sqlx::query("UPDATE deliveries SET state = 'uncertain'")
        .execute(&db)
        .await
        .unwrap();
    assert!(joel.settle(delivery, 0, Settle::Sent).await);

    let page = open(&db, "/audit?table=deliveries").await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.text);
    for shown in [
        &delivery.to_string(),
        "Moss household",
        "operator: looked in the log",
        "<code>uncertain</code>",
        "<code>handed_over</code>",
    ] {
        assert!(page.text.contains(shown), "{shown}: {}", page.text);
    }
    assert!(!page.text.contains("not shown"), "{}", page.text);

    // Should an entry ever hold the envelope, it stays hidden.
    sqlx::query(
        "INSERT INTO audit_entries (actor, table_name, row_id, action, after)
         SELECT 'clean-up', 'deliveries', id::text, 'create', to_jsonb(d) FROM deliveries d",
    )
    .execute(&db)
    .await
    .unwrap();
    let page = open(&db, "/audit?table=deliveries").await;
    assert!(page.text.contains("recipients"), "{}", page.text);
    for hidden in ["joel@example.com", "ann@example.org", "cat@example.net"] {
        assert!(!page.text.contains(hidden), "{hidden}: {}", page.text);
    }
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn the_job_queue_shows_what_is_waiting_failing_and_dead(db: PgPool) {
    job(&db, "rdap-age", Some("waiting-key"), 0, false).await;
    job(&db, "dbl-lookup", Some("failing-key"), 3, false).await;
    job(&db, "domain-check", Some("dead-key"), 8, true).await;

    for (show, key, error) in [
        ("waiting", "waiting-key", None),
        ("failing", "failing-key", Some("the error of dbl-lookup")),
        ("dead", "dead-key", Some("the error of domain-check")),
    ] {
        let page = open(&db, &format!("/jobs?show={show}")).await;
        assert_eq!(page.status, StatusCode::OK);
        for other in ["waiting-key", "failing-key", "dead-key"] {
            assert_eq!(page.text.contains(other), other == key, "{other} in {show}");
        }
        if let Some(error) = error {
            assert!(page.text.contains(error), "{}", page.text);
        }
    }
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_job_that_may_read_mail_shows_no_key_payload_or_error(db: PgPool) {
    for kind in ["read-mail", DELIVER_JOB] {
        let id = job(&db, kind, Some("key@example.net"), 8, true).await;
        for path in ["/jobs".to_owned(), format!("/jobs/{id}")] {
            let page = open(&db, &path).await;
            assert!(page.text.contains(kind), "{}", page.text);
            for hidden in ["key@example.net", "payload@example.net", "the error of"] {
                assert!(!page.text.contains(hidden), "{hidden} on {path}");
            }
        }
    }
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_dead_job_is_run_again_by_the_operator_with_a_reason(db: PgPool) {
    let id = job(&db, "rdap-age", None, 8, true).await;
    let dead = row(&db, id).await;

    for reason in ["", "  ", "two\nlines", &"x".repeat(201)] {
        let page = run_again(&db, id, reason).await;
        assert_eq!(page.status, StatusCode::UNPROCESSABLE_ENTITY, "{reason:?}");
    }
    assert!(is_dead(&db, id).await);

    let page = run_again(&db, id, "the registry is back").await;
    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.text);

    let entries = job_entries(&db).await;
    assert_eq!(entries.len(), 1, "{entries:#?}");
    let entry = &entries[0];
    assert_eq!(
        entry["actor"],
        format!("operator: {OPERATOR}: the registry is back")
    );
    assert_eq!(entry["row_id"], json!(id));
    assert_eq!(entry["ip"], "100.64.0.7");
    let again = row(&db, id).await;
    assert_eq!(again["attempts"], 0, "it doesn't have all its tries again");
    for (side, job) in [("before", &dead), ("after", &again)] {
        assert_eq!(
            entry[side],
            json!({
                "kind": "rdap-age",
                "attempts": job["attempts"],
                "dead_at": job["dead_at"],
                "run_at": job["run_at"],
            }),
            "{side}"
        );
    }

    // A worker takes it straight away.
    let kinds = Kinds::default().add("rdap-age", |_, _| Box::pin(async { Ok(()) }));
    assert_eq!(
        jobs::run_next(&db, &kinds).await.unwrap(),
        Some(Ran::Finished(id))
    );
}

/// Refuses to run a dead `deliver` job again, and changes nothing.
async fn assert_refused(joel: &Sender, id: Uuid) {
    let everything = "SELECT jsonb_build_object(
             'jobs', (SELECT jsonb_agg(to_jsonb(j) ORDER BY j.id) FROM jobs j),
             'deliveries', (SELECT jsonb_agg(to_jsonb(d) ORDER BY d.id) FROM deliveries d),
             'audit', (SELECT count(*) FROM audit_entries))";
    let before: Value = sqlx::query_scalar(everything)
        .fetch_one(&joel.db)
        .await
        .unwrap();

    let page = run_again(&joel.db, id, "try once more").await;

    assert_eq!(page.status, StatusCode::CONFLICT, "{}", page.text);
    assert!(
        page.text
            .contains("This kind of job can&#39;t be run again, so nothing was changed"),
        "{}",
        page.text
    );
    let after: Value = sqlx::query_scalar(everything)
        .fetch_one(&joel.db)
        .await
        .unwrap();
    assert_eq!(after, before);
}

/// What a dead `deliver` job's page says, by the state its Delivery is in now. Each is on the page
/// for that state only.
const ADVICE: [(&str, &str); 7] = [
    ("waiting", "Its Delivery is still waiting"),
    (
        "handing_over",
        "Its Delivery is marked as being handed over",
    ),
    ("handed_over", "Postfix has the message"),
    ("uncertain", "Postfix may or may not have the message"),
    ("failed", "Its Delivery failed, and was not sent"),
    (
        "failed after a handover",
        "Postfix may have the message all the same",
    ),
    ("gone", "Its Delivery is gone"),
];

/// The page of a dead `deliver` job, which offers no way to run it again, and says what to do about
/// a Delivery in this state, and no other.
async fn dead_deliver_page(db: &PgPool, id: Uuid, state: &str) -> String {
    let page = open(db, &format!("/jobs/{id}")).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.text);
    for (other, advice) in ADVICE {
        assert_eq!(
            page.text.contains(advice),
            other == state,
            "{advice}, when {state}: {}",
            page.text
        );
    }
    for only_uncertain in [
        "posthouse-server list-uncertain",
        "Check Postfix's log before you resend it",
        "docs/sending-mail.md",
    ] {
        assert_eq!(
            page.text.contains(only_uncertain),
            state == "uncertain",
            "{only_uncertain}, when {state}: {}",
            page.text
        );
    }
    for hidden in ["<form", "resend-delivery", "@example"] {
        assert!(!page.text.contains(hidden), "{hidden}: {}", page.text);
    }
    page.text
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_dead_deliver_job_cannot_be_run_again(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    for (being_handed_over, state) in [(false, "failed"), (true, "uncertain")] {
        let delivery = joel.send(MESSAGE).await.unwrap();
        if being_handed_over {
            // Postfix takes the message, and that can't be recorded.
            joel.sql(
                "CREATE FUNCTION fail_record() RETURNS trigger LANGUAGE plpgsql AS
                     $$ BEGIN RAISE EXCEPTION 'it cannot be recorded'; END $$;
                 CREATE TRIGGER fail_record BEFORE UPDATE ON deliveries FOR EACH ROW
                     WHEN (NEW.state = 'handed_over') EXECUTE FUNCTION fail_record();",
            )
            .await;
            joel.postfix.refuse(None);
        } else {
            joel.postfix.refuse(Some(("bob@example.org", "550 5.1.1")));
        }
        joel.last_attempt().await;
        let Some(Ran::Failed { id, dead: true, .. }) = joel.work().await else {
            panic!("the job didn't die");
        };
        assert_eq!(joel.state(delivery).await, state);
        // The clean-up has nothing to do for either.
        deliver::queue_missing(&db).await.unwrap();
        let pending: Vec<String> =
            sqlx::query_scalar("SELECT kind FROM jobs WHERE dead_at IS NULL")
                .fetch_all(&db)
                .await
                .unwrap();
        // Only telling the sender that it failed.
        let told = if state == "failed" {
            vec!["report-failure"]
        } else {
            vec![]
        };
        assert_eq!(pending, told);
        joel.work().await;

        let page = dead_deliver_page(&db, id, state).await;
        assert!(!page.contains("clean-up"), "{page}");
        assert!(page.contains(&delivery.to_string()), "{page}");
        for uncertain in deliver::list_uncertain(&db).await.unwrap() {
            let name = format!("<code>{}:{}</code>", uncertain.id, uncertain.handover);
            assert!(page.contains(&name), "{name}: {page}");
        }
        assert_refused(&joel, id).await;
    }
}

/// A Delivery whose job is dead, and that job.
async fn dead_deliver(joel: &Sender) -> (Uuid, Uuid) {
    let delivery = joel.send(MESSAGE).await.unwrap();
    let dead = sqlx::query_scalar(
        "UPDATE jobs SET dead_at = now(), attempts = 8,
                         last_error = 'panicked: ann@example.org'
         WHERE kind = $1 RETURNING id",
    )
    .bind(DELIVER_JOB)
    .fetch_one(&joel.db)
    .await
    .unwrap();
    (delivery, dead)
}

// Joel may have settled it since the job died, or its Mailbox may have been deleted.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_dead_deliver_job_says_what_its_delivery_is_now(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let (delivery, dead) = dead_deliver(&joel).await;
    for state in ["uncertain", "handed_over", "failed"] {
        sqlx::query("UPDATE deliveries SET state = $1, handovers = 3")
            .bind(state)
            .execute(&db)
            .await
            .unwrap();
        // Joel may have closed it as not sent with no log to check.
        let advice = match state {
            "failed" => "failed after a handover",
            _ => state,
        };
        let page = dead_deliver_page(&db, dead, advice).await;
        assert!(page.contains(&format!("{delivery}:3")), "{page}");
        assert!(!page.contains("before a restore"), "{page}");
    }
    joel.sql("UPDATE deliveries SET first_tried_in = gen_random_uuid()")
        .await;
    let page = dead_deliver_page(&db, dead, "failed after a handover").await;
    assert!(page.contains("before a restore"), "{page}");
    joel.sql("DELETE FROM deliveries").await;
    let page = dead_deliver_page(&db, dead, "gone").await;
    assert!(page.contains(&delivery.to_string()), "{page}");
    assert_refused(&joel, dead).await;
}

// The job's death couldn't settle the Delivery, so the clean-up queues a new job.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_dead_deliver_job_with_an_unsettled_delivery_points_to_the_new_one(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let (_, dead) = dead_deliver(&joel).await;
    for state in ["waiting", "handing_over"] {
        joel.sql("DELETE FROM jobs WHERE dead_at IS NULL").await;
        sqlx::query("UPDATE deliveries SET state = $1")
            .bind(state)
            .execute(&db)
            .await
            .unwrap();
        let page = dead_deliver_page(&db, dead, state).await;
        assert!(page.contains("clean-up will queue a new job"), "{page}");
        let done = page.contains("There is nothing to do here");
        assert_eq!(done, state == "waiting", "{page}");
        assert_refused(&joel, dead).await;

        deliver::queue_missing(&db).await.unwrap();
        let new: Uuid = sqlx::query_scalar("SELECT id FROM jobs WHERE dead_at IS NULL")
            .fetch_one(&db)
            .await
            .unwrap();
        for (wait, says) in [("0", "is due already"), ("1 hour", "is waiting, due")] {
            sqlx::query("UPDATE jobs SET run_at = now() + $1::interval WHERE id = $2")
                .bind(wait)
                .bind(new)
                .execute(&db)
                .await
                .unwrap();
            let page = dead_deliver_page(&db, dead, state).await;
            for shown in [&format!("/jobs/{new}"), says] {
                assert!(page.contains(shown), "{shown}: {page}");
            }
            assert!(!page.contains("clean-up"), "{page}");
            assert_refused(&joel, dead).await;
        }
    }
}

fn by_hand() -> Actor {
    Actor::Operator("testing".into())
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_dead_job_run_again_twice_at_once_runs_once(db: PgPool) {
    let id = job(&db, "rdap-age", None, 8, true).await;
    let acting = by_hand().into();

    let (first, second) = tokio::join!(
        jobs::run_again(&db, id, &acting),
        jobs::run_again(&db, id, &acting)
    );

    let mut outcomes = [first.unwrap(), second.unwrap()];
    outcomes.sort_by_key(|outcome| *outcome != RunAgain::Queued);
    // The second may look while the first is at work, or after it.
    assert_eq!(outcomes[0], RunAgain::Queued);
    assert!(
        matches!(outcomes[1], RunAgain::NotDead | RunAgain::SomeoneElse),
        "{outcomes:?}"
    );
    assert_eq!(job_entries(&db).await.len(), 1);
}

const DAY: Duration = Duration::from_secs(24 * 60 * 60);

/// Queues a pending job with this key, due after `wait`.
async fn pending(db: &PgPool, key: &str, wait: Duration) -> Uuid {
    let mut conn = db.acquire().await.unwrap();
    jobs::queue(&mut conn, NewJob::new("domain-check").key(key).after(wait))
        .await
        .unwrap()
        .expect("queued")
}

// As a `domain-check` leaves things: once dead, it has queued a fresh one a day later.
#[sqlx::test(migrator = "MIGRATOR")]
async fn running_a_dead_job_again_brings_the_waiting_one_with_its_key_forward(db: PgPool) {
    let id = job(&db, "domain-check", Some("domain-check:1"), 8, true).await;
    let waiting = pending(&db, "domain-check:1", DAY).await;
    let other = pending(&db, "domain-check:2", DAY).await;
    sqlx::query("UPDATE jobs SET attempts = 2 WHERE id = $1")
        .bind(waiting)
        .execute(&db)
        .await
        .unwrap();
    let (dead, before) = (row(&db, id).await, row(&db, waiting).await);

    let page = open(&db, &format!("/jobs/{id}")).await;
    for shown in [
        &format!("/jobs/{waiting}"),
        "makes that one due now",
        "Run again</button>",
    ] {
        assert!(page.text.contains(shown), "{shown}: {}", page.text);
    }
    let page = run_again(&db, id, "the nameservers are back").await;
    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.text);
    let next = open(&db, page.headers[header::LOCATION].to_str().unwrap()).await;
    assert!(
        next.text
            .contains("The waiting job with the same key is due now"),
        "{}",
        next.text
    );

    assert!(is_due(&db, waiting).await);
    assert!(!is_due(&db, other).await);
    // Only its time changed, and the dead job is still there to show why it failed.
    let after = row(&db, waiting).await;
    let mut expected = before.clone();
    expected["run_at"] = after["run_at"].clone();
    assert_eq!(after, expected);
    assert_eq!(row(&db, id).await, dead);

    let entries = job_entries(&db).await;
    assert_eq!(entries.len(), 1, "{entries:#?}");
    let entry = &entries[0];
    assert_eq!(
        entry["actor"],
        format!("operator: {OPERATOR}: the nameservers are back")
    );
    assert_eq!(entry["row_id"], json!(waiting));
    assert_eq!(
        entry["before"],
        json!({ "kind": "domain-check", "run_at": before["run_at"] })
    );
    assert_eq!(
        entry["after"],
        json!({ "kind": "domain-check", "run_at": after["run_at"] })
    );
    // The audit page shows both times.
    let trail = open(&db, "/audit?table=jobs").await;
    for time in [&before["run_at"], &after["run_at"]] {
        assert!(
            trail.text.contains(time.as_str().unwrap()),
            "{}",
            trail.text
        );
    }
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_waiting_job_that_is_due_already_is_left_alone(db: PgPool) {
    let id = job(&db, "domain-check", Some("domain-check:1"), 8, true).await;
    let waiting = pending(&db, "domain-check:1", Duration::ZERO).await;
    let before = (row(&db, id).await, row(&db, waiting).await);

    let page = open(&db, &format!("/jobs/{id}")).await;
    assert!(page.text.contains("is due already"), "{}", page.text);
    assert!(!page.text.contains("<form"), "{}", page.text);
    let page = run_again(&db, id, "testing").await;
    assert_eq!(page.status, StatusCode::CONFLICT);
    assert!(
        page.text.contains("is due already, so nothing was changed"),
        "{}",
        page.text
    );

    assert_eq!((row(&db, id).await, row(&db, waiting).await), before);
    assert!(job_entries(&db).await.is_empty());
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_waiting_job_brought_forward_twice_at_once_moves_once(db: PgPool) {
    let id = job(&db, "domain-check", Some("domain-check:1"), 8, true).await;
    pending(&db, "domain-check:1", DAY).await;
    let acting = by_hand().into();

    let (first, second) = tokio::join!(
        jobs::run_again(&db, id, &acting),
        jobs::run_again(&db, id, &acting)
    );

    let mut outcomes = [first.unwrap(), second.unwrap()];
    outcomes.sort_by_key(|outcome| *outcome != RunAgain::BroughtForward);
    assert_eq!(outcomes[0], RunAgain::BroughtForward);
    assert!(
        matches!(outcomes[1], RunAgain::AlreadyDue | RunAgain::SomeoneElse),
        "{outcomes:?}"
    );
    assert_eq!(job_entries(&db).await.len(), 1);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_running_job_with_the_same_key_is_left_alone(db: PgPool) {
    let id = job(&db, "domain-check", Some("domain-check:1"), 8, true).await;
    let running = pending(&db, "domain-check:1", Duration::ZERO).await;
    // As a worker does first.
    let mut worker = db.begin().await.unwrap();
    sqlx::query("DELETE FROM jobs WHERE id = $1")
        .bind(running)
        .execute(&mut *worker)
        .await
        .unwrap();

    let page = run_again(&db, id, "testing").await;
    assert_eq!(page.status, StatusCode::CONFLICT);
    assert!(
        page.text.contains("A job with the same key is running"),
        "{}",
        page.text
    );
    let outcome = jobs::run_again(&db, id, &by_hand().into()).await.unwrap();
    assert_eq!(outcome, RunAgain::Busy);
    assert!(job_entries(&db).await.is_empty());

    // Once it has finished, with nothing waiting, the dead one itself runs.
    worker.commit().await.unwrap();
    let outcome = jobs::run_again(&db, id, &by_hand().into()).await.unwrap();
    assert_eq!(outcome, RunAgain::Queued);
}

/// Waits until something in this test's database waits for a lock.
async fn until_waiting(db: &PgPool) {
    let waiting = "SELECT EXISTS (SELECT FROM pg_stat_activity
                                  WHERE datname = current_database() AND wait_event_type = 'Lock')";
    tokio::time::timeout(Duration::from_secs(4), async {
        while !sqlx::query_scalar::<_, bool>(waiting)
            .fetch_one(db)
            .await
            .unwrap()
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("nothing waited");
}

/// Runs a dead job again while `other` holds its locks, and commits `other` once that waits.
async fn run_again_during(db: &PgPool, id: Uuid, other: Transaction<'_, Postgres>) -> RunAgain {
    let acting = by_hand().into();
    let (outcome, ()) = tokio::join!(jobs::run_again(db, id, &acting), async {
        until_waiting(db).await;
        other.commit().await.unwrap();
    });
    outcome.unwrap()
}

// Two people press the button. Before the first is done, a worker finishes the job it brought
// forward, and may queue its next run. The second must not move that run, nor run the dead job.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_job_someone_else_is_running_again_is_left_alone(db: PgPool) {
    for has_next in [true, false] {
        let key = format!("domain-check:{has_next}");
        let id = job(&db, "domain-check", Some(&key), 8, true).await;
        let waiting = pending(&db, &key, DAY).await;
        let dead = row(&db, id).await;
        let mut first = db.begin().await.unwrap();
        sqlx::query("SELECT FROM jobs WHERE id = $1 FOR UPDATE")
            .bind(id)
            .execute(&mut *first)
            .await
            .unwrap();

        let second = tokio::spawn({
            let db = db.clone();
            async move { run_again(&db, id, "testing").await }
        });
        // It either answers at once, or waits for the first.
        tokio::select! {
            () = until_waiting(&db) => {}
            () = async {
                while !second.is_finished() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            } => {}
        }
        sqlx::query("DELETE FROM jobs WHERE id = $1")
            .bind(waiting)
            .execute(&mut *first)
            .await
            .unwrap();
        let mut next = None;
        if has_next {
            let new = NewJob::new("domain-check").key(&key).after(DAY);
            next = jobs::queue(&mut first, new).await.unwrap();
        }
        first.commit().await.unwrap();

        let page = second.await.unwrap();
        assert_eq!(page.status, StatusCode::CONFLICT, "{}", page.text);
        assert!(
            page.text
                .contains("Someone else is running this job again right now"),
            "{}",
            page.text
        );
        assert_eq!(row(&db, id).await, dead);
        if let Some(next) = next {
            assert!(!is_due(&db, next).await);
        }
        assert!(job_entries(&db).await.is_empty());
    }
}

// Such as by a `dkim-publish`, which brings its Domain's `domain-check` forward.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_job_brought_forward_while_this_waited_is_not_moved_again(db: PgPool) {
    let id = job(&db, "domain-check", Some("domain-check:1"), 8, true).await;
    let waiting = pending(&db, "domain-check:1", DAY).await;
    let mut first = db.begin().await.unwrap();
    sqlx::query("SELECT FROM jobs WHERE id = $1 FOR UPDATE")
        .bind(waiting)
        .execute(&mut *first)
        .await
        .unwrap();
    let acting = by_hand().into();

    let (outcome, ()) = tokio::join!(jobs::run_again(&db, id, &acting), async {
        until_waiting(&db).await;
        sqlx::query("UPDATE jobs SET run_at = clock_timestamp() WHERE id = $1")
            .bind(waiting)
            .execute(&mut *first)
            .await
            .unwrap();
        first.commit().await.unwrap();
    });

    assert_eq!(outcome.unwrap(), RunAgain::AlreadyDue);
    assert!(job_entries(&db).await.is_empty());
}

// A `domain-check` queues its next run as it finishes. The work has just been done, so that one
// keeps its time.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_job_whose_twin_finishes_while_this_waits_changes_nothing(db: PgPool) {
    let id = job(&db, "domain-check", Some("domain-check:1"), 8, true).await;
    let running = pending(&db, "domain-check:1", Duration::ZERO).await;
    let mut worker = db.begin().await.unwrap();
    sqlx::query("DELETE FROM jobs WHERE id = $1")
        .bind(running)
        .execute(&mut *worker)
        .await
        .unwrap();
    let next = NewJob::new("domain-check").key("domain-check:1").after(DAY);
    let next = jobs::queue(&mut worker, next).await.unwrap().unwrap();

    assert_eq!(run_again_during(&db, id, worker).await, RunAgain::Busy);
    assert!(is_dead(&db, id).await);
    assert!(!is_due(&db, next).await);
    assert!(job_entries(&db).await.is_empty());
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_job_queued_with_the_same_key_while_this_waits_leaves_one_pending(db: PgPool) {
    let id = job(&db, "domain-check", Some("domain-check:1"), 8, true).await;
    let mut other = db.begin().await.unwrap();
    let new = NewJob::new("domain-check").key("domain-check:1").after(DAY);
    jobs::queue(&mut other, new).await.unwrap().unwrap();

    assert_eq!(run_again_during(&db, id, other).await, RunAgain::Busy);
    assert!(is_dead(&db, id).await);
    assert!(job_entries(&db).await.is_empty());
}

// Reviews.

/// What a Review's page that is open in a browser has: the state in its forms.
async fn seen_on_page(db: &PgPool, review: Uuid) -> String {
    let page = open(db, &format!("/reviews/{review}")).await;
    match page.text.split_once("name=\"seen\" value=\"") {
        Some((_, rest)) => rest.split('"').next().unwrap().to_owned(),
        None => "open".to_owned(),
    }
}

/// Decides the Review from a page that showed this state, as `clear` or `decide-against`.
async fn decide_seen(db: &PgPool, review: Uuid, seen: &str, decision: &str, reason: &str) -> Page {
    let path = format!("/reviews/{review}/{decision}");
    post_reason(db, &path, reason, Some(seen), Some(ORIGIN)).await
}

/// Decides the Review on its page, opened just before.
async fn decide(db: &PgPool, review: Uuid, decision: &str, reason: &str) -> Page {
    let seen = seen_on_page(db, review).await;
    decide_seen(db, review, &seen, decision, reason).await
}

async fn state_of(db: &PgPool, review: Uuid) -> String {
    sqlx::query_scalar("SELECT state FROM domain_reviews WHERE id = $1")
        .bind(review)
        .fetch_one(db)
        .await
        .unwrap()
}

/// Opens a Review of a new Domain with this name, in a Workspace of its own, that found this.
async fn review_of(db: &PgPool, name: &str, reason: Reason, details: Value) -> Uuid {
    let mut conn = setup(db).await;
    let domain: Uuid = sqlx::query_scalar(
        "WITH w AS (INSERT INTO workspaces (name) VALUES ('Workspace of ' || $1) RETURNING id)
         INSERT INTO domains (workspace_id, name) SELECT id, $1 FROM w RETURNING id",
    )
    .bind(name)
    .fetch_one(&mut conn)
    .await
    .unwrap();
    raise(&mut conn, domain, reason, details).await.unwrap();
    sqlx::query_scalar("SELECT id FROM domain_reviews WHERE domain_id = $1")
        .bind(domain)
        .fetch_one(db)
        .await
        .unwrap()
}

/// Asserts that the page has each of these, one after another.
#[track_caller]
fn assert_in_order(page: &Page, wanted: &[&str]) {
    let mut rest = page.text.as_str();
    for wanted in wanted {
        let Some((_, after)) = rest.split_once(wanted) else {
            panic!("no {wanted:?} where it should be: {}", page.text);
        };
        rest = after;
    }
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn reviews_are_listed_the_open_ones_first_and_say_what_was_found(db: PgPool) {
    let empty = open(&db, "/reviews").await;
    assert_in_order(
        &empty,
        &["No Reviews are open", "No Reviews have been decided"],
    );

    let found = [
        (
            Reason::DblListed,
            json!({ "name": "registered.test", "listing": "phishing" }),
            "Spamhaus&#39;s domain blocklist has registered.test for phishing.",
        ),
        (
            Reason::DblAbused,
            json!({ "name": "two.test", "listing": "abused_spam" }),
            "has two.test as a legitimate domain that was abused to send spam.",
        ),
        (
            Reason::DblUnknown,
            json!({ "last_error": "it failed" }),
            "look three.test up in Spamhaus&#39;s domain blocklist",
        ),
        (
            Reason::NewDomain,
            json!({ "registered_domain": "four.test", "registered_at": "2026-12-01T00:00:00Z" }),
            "four.test was registered on 2026-12-01, less than 30 days",
        ),
        (
            Reason::AgeUnknown,
            json!({ "why": "its registry has no RDAP server" }),
            "when five.test was registered: its registry has no RDAP server.",
        ),
    ];
    let names = [
        "one.test",
        "two.test",
        "three.test",
        "four.test",
        "five.test",
    ];
    let mut ids = Vec::new();
    for (name, (reason, details, _)) in names.iter().zip(&found) {
        ids.push(review_of(&db, name, *reason, details.clone()).await);
    }
    let page = open(&db, "/reviews").await;
    for (name, (_, _, says)) in names.iter().zip(&found) {
        let workspace = format!("Workspace of {name}");
        assert_in_order(
            &page,
            &[&format!(">{name}</a>"), says, &workspace, "Unverified"],
        );
    }
    let in_order: Vec<String> = names.iter().map(|name| format!(">{name}</a>")).collect();
    let in_order: Vec<&str> = in_order.iter().map(String::as_str).collect();
    assert_in_order(&page, &in_order);

    decide(&db, ids[1], "clear", "we have talked").await;
    decide(&db, ids[2], "decide-against", "a known spammer").await;
    assert_in_order(
        &open(&db, "/reviews").await,
        &[
            "Open",
            ">one.test</a>",
            ">five.test</a>",
            "Decided",
            ">three.test</a>",
            "Decided against",
            "operator@example.com: a known spammer",
            ">two.test</a>",
            "Cleared",
            "operator@example.com: we have talked",
        ],
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_review_says_how_much_mail_waits_and_nothing_about_it(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    // One that has gone, two that wait, and one that waits at another Domain of the Workspace.
    joel.send(MESSAGE).await.unwrap();
    joel.work().await;
    let elsewhere = joel.send(MESSAGE).await.unwrap();
    for _ in 0..2 {
        joel.send(MESSAGE).await.unwrap();
    }
    sqlx::query("INSERT INTO domains (workspace_id, name) VALUES ($1, 'example.net')")
        .bind(joel.workspace)
        .execute(&mut setup(&db).await)
        .await
        .unwrap();
    sqlx::query("UPDATE deliveries SET sender = 'joel@example.net' WHERE id = $1")
        .bind(elsewhere)
        .execute(&db)
        .await
        .unwrap();
    let review = reviews::open(&db, Reason::NewDomain).await;

    let list = open(&db, "/reviews").await;
    let page = open(&db, &format!("/reviews/{review}")).await;

    assert_in_order(&list, &["Waiting Deliveries", "<dd>2</dd>"]);
    assert_in_order(
        &page,
        &["The 2 Deliveries that wait fail, and can't be brought back"],
    );
    for page in [list, page] {
        for hidden in ["ann@", "bob@", "cat@", "joel@", "Lunch", "Hello"] {
            assert!(!page.text.contains(hidden), "{hidden}: {}", page.text);
        }
    }
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_review_is_decided_with_a_reason_by_the_one_who_is_signed_in(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let delivery = joel.send(MESSAGE).await.unwrap();
    let review = reviews::open(&db, Reason::NewDomain).await;
    let state = async || {
        sqlx::query_scalar::<_, String>("SELECT state FROM domain_reviews")
            .fetch_one(&db)
            .await
            .unwrap()
    };

    for decision in ["clear", "decide-against"] {
        for reason in ["", "  \t ", &"x".repeat(201), "one\ntwo"] {
            let page = decide(&db, review, decision, reason).await;
            assert_eq!(page.status, StatusCode::UNPROCESSABLE_ENTITY);
            // Only the form that was sent says so.
            for form in page.text.split("<form ").skip(1) {
                let sent = form.contains(&format!("/{decision}\""));
                for says in ["aria-invalid", "class=\"error\"", "autofocus"] {
                    assert_eq!(form.contains(says), sent, "{decision}: {form}");
                }
            }
        }
        let path = format!("/reviews/{review}/{decision}");
        let elsewhere =
            post_reason(&db, &path, "x", Some("open"), Some("https://example.net")).await;
        assert_eq!(elsewhere.status, StatusCode::FORBIDDEN);
    }
    assert_eq!(state().await, "open");

    let done = decide(&db, review, "decide-against", " a known spammer ").await;
    assert_eq!(done.location(), "/reviews?done=decide-against");
    assert_eq!(state().await, "decided_against");
    assert_eq!(joel.state(delivery).await, "failed");
    let trail = open(&db, "/audit?table=domain_reviews").await;
    for shown in [
        "operator: operator@example.com: a known spammer",
        "decided_against",
        "decided_at",
        "100.64.0.7",
    ] {
        assert!(trail.text.contains(shown), "{shown}: {}", trail.text);
    }
    assert!(!trail.text.contains("not shown"), "{}", trail.text);

    // It can be cleared, but not decided against again.
    let page = open(&db, &format!("/reviews/{review}")).await;
    assert!(page.text.contains("/clear\""), "{}", page.text);
    assert!(!page.text.contains("/decide-against\""), "{}", page.text);
    let done = decide(&db, review, "clear", "they were hacked").await;
    assert_eq!(done.location(), "/reviews?done=clear");
    assert_eq!(state().await, "cleared");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn the_second_to_decide_a_review_is_told_what_the_first_did(db: PgPool) {
    let review = review_of(&db, "one.test", Reason::NewDomain, json!({})).await;
    decide(&db, review, "clear", "we have talked").await;

    let page = decide(&db, review, "decide-against", "a known spammer").await;

    assert_eq!(page.status, StatusCode::CONFLICT);
    assert_in_order(
        &page,
        &[
            "This Review had been cleared already, so nothing was changed.",
            "operator@example.com: we have talked",
        ],
    );
    assert!(!page.text.contains("<form"), "{}", page.text);
    let nobodys = decide(&db, Uuid::now_v7(), "clear", "testing").await;
    assert_eq!(nobodys.status, StatusCode::NOT_FOUND);
}

/// The page was opened before somebody decided against the Domain.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_page_opened_before_a_decision_cant_undo_it(db: PgPool) {
    let review = review_of(&db, "one.test", Reason::NewDomain, json!({})).await;
    let seen = seen_on_page(&db, review).await;
    decide(&db, review, "decide-against", "a known spammer").await;

    let page = decide_seen(&db, review, &seen, "clear", "looks fine").await;

    assert_eq!(page.status, StatusCode::CONFLICT);
    assert_in_order(
        &page,
        &[
            "The Domain had been decided against already, so nothing was changed.",
            "operator@example.com: a known spammer",
        ],
    );
    assert_eq!(state_of(&db, review).await, "decided_against");
    // That page shows it, so it can be cleared from there.
    let (_, form) = page.text.split_once("/clear\"").unwrap();
    assert!(
        form.contains("name=\"seen\" value=\"decided_against\""),
        "{form}"
    );
    let done = decide_seen(&db, review, "decided_against", "clear", "looks fine").await;
    assert_eq!(done.location(), "/reviews?done=clear");
    assert_eq!(state_of(&db, review).await, "cleared");
    // A form that doesn't say what its page showed is none of ours.
    let path = format!("/reviews/{review}/clear");
    let odd = post_reason(&db, &path, "x", None, Some(ORIGIN)).await;
    assert_eq!(odd.status, StatusCode::BAD_REQUEST);
}

/// What happened comes before what is wrong with the reason, which no longer matters.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_blank_reason_for_a_review_decided_meanwhile_says_what_happened(db: PgPool) {
    for (first, says) in [
        ("clear", "This Review had been cleared already"),
        (
            "decide-against",
            "The Domain had been decided against already",
        ),
    ] {
        let review = review_of(&db, &format!("{first}.test"), Reason::NewDomain, json!({})).await;
        decide(&db, review, first, "the first reason").await;

        for decision in ["clear", "decide-against"] {
            let page = decide_seen(&db, review, "open", decision, " ").await;
            assert_eq!(page.status, StatusCode::CONFLICT, "{first} {decision}");
            assert_in_order(&page, &[says, "the first reason"]);
            assert!(!page.text.contains("aria-invalid"), "{}", page.text);
        }
    }
}

/// The one who presses twice is told the same, whoever was first.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_button_pressed_twice_blames_nobody_else(db: PgPool) {
    let review = review_of(&db, "one.test", Reason::NewDomain, json!({})).await;
    decide_seen(&db, review, "open", "decide-against", "a known spammer").await;

    let page = decide_seen(&db, review, "open", "decide-against", "a known spammer").await;

    assert_eq!(page.status, StatusCode::CONFLICT);
    assert!(!page.text.contains("Someone else"), "{}", page.text);
}

/// A decision's entry has the time its transaction began, which may be before another's that was
/// made first.
#[sqlx::test(migrator = "MIGRATOR")]
async fn who_decided_last_is_the_last_to_have_done_it(db: PgPool) {
    let review = review_of(&db, "one.test", Reason::NewDomain, json!({})).await;
    let acting = Actor::Operator("bob@example.net: they were hacked".into()).into();
    let mut slow = audit::begin(&db, &acting).await.unwrap();
    decide(&db, review, "decide-against", "a known spammer").await;
    sqlx::query("UPDATE domain_reviews SET state = 'cleared', decided_at = now()")
        .execute(&mut *slow)
        .await
        .unwrap();
    slow.commit().await.unwrap();

    let page = open(&db, &format!("/reviews/{review}")).await;

    assert!(
        page.text.contains("bob@example.net: they were hacked"),
        "{}",
        page.text
    );
}

/// Each of two Reviews of a listing stops an Unverified Domain, so clearing one isn't enough.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_review_says_when_another_still_stops_the_domain_becoming_verified(db: PgPool) {
    const PROMISE: &str = "can become Verified, even while it is listed";
    const STOPPED: &str = "still can't become Verified";
    let one = review_of(&db, "one.test", Reason::DblListed, json!({})).await;
    let domain = reviews::domain(&db).await;
    let mut conn = setup(&db).await;
    for reason in [Reason::DblUnknown, Reason::DblListed] {
        raise(&mut conn, domain, reason, json!({})).await.unwrap();
    }
    let all: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM domain_reviews ORDER BY raised_at")
        .fetch_all(&db)
        .await
        .unwrap();
    let (unknown, other) = (all[1], all[2]);
    let says = async |review: Uuid| {
        let page = open(&db, &format!("/reviews/{review}")).await;
        (page.text.contains(PROMISE), page.text.contains(STOPPED))
    };

    for review in all {
        assert_eq!(says(review).await, (false, true));
    }
    decide(&db, one, "clear", "we have talked").await;
    // The Domain now counts as clean, and the other listing alone stops it.
    assert_eq!(says(other).await, (true, false));
    assert_eq!(says(unknown).await, (false, false));
    // Past Unverified, there is nothing to say.
    sqlx::query("UPDATE domains SET stage = 'verified'")
        .execute(&mut conn)
        .await
        .unwrap();
    assert_eq!(says(other).await, (false, false));
}

/// It is said before it is pressed.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_review_says_when_clearing_it_lets_the_domain_become_verified(db: PgPool) {
    const SAYS: &str = "Clearing this counts as a clean one";
    for (name, reason, says) in [
        ("one.test", Reason::DblListed, true),
        ("two.test", Reason::DblUnknown, true),
        ("three.test", Reason::DblAbused, false),
        ("four.test", Reason::NewDomain, false),
    ] {
        let review = review_of(&db, name, reason, json!({})).await;
        let path = format!("/reviews/{review}");
        assert_eq!(open(&db, &path).await.text.contains(SAYS), says, "{name}");
        // Nor once it has had one.
        sqlx::query("UPDATE domains SET dbl_clean_at = now()")
            .execute(&mut setup(&db).await)
            .await
            .unwrap();
        assert!(!open(&db, &path).await.text.contains(SAYS), "{name}");
    }
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn reviews_are_paged_without_missing_or_repeating_one(db: PgPool) {
    sqlx::query(
        "WITH w AS (INSERT INTO workspaces (name) VALUES ('Many') RETURNING id),
              d AS (INSERT INTO domains (workspace_id, name)
                    SELECT id, 'n' || n || '.test' FROM w, generate_series(1, 120) n
                    RETURNING id, workspace_id, name)
         INSERT INTO domain_reviews (workspace_id, domain_id, reason, state, decided_at)
         SELECT workspace_id, id, 'new_domain',
                CASE WHEN n <= 110 THEN 'open' ELSE 'cleared' END,
                CASE WHEN n <= 110 THEN NULL ELSE now() END
         FROM d, substring(name FROM '[0-9]+') AS digits, CAST(digits AS int) AS n",
    )
    .execute(&mut setup(&db).await)
    .await
    .unwrap();

    let mut found = std::collections::BTreeSet::new();
    for (number, expected) in [(1, 50), (2, 50), (3, 20), (4, 0)] {
        let page = open(&db, &format!("/reviews?page={number}")).await;
        let names: Vec<&str> = page
            .text
            .split("</a></h3>")
            .filter_map(|before| before.rsplit_once('>'))
            .map(|(_, name)| name)
            .filter(|name| name.ends_with(".test"))
            .collect();
        assert_eq!(names.len(), expected, "{number}");
        found.extend(names.into_iter().map(str::to_owned));
        let more = page.text.contains(&format!("page={}\"", number + 1));
        assert_eq!(more, number < 3, "{number}");
        // Said only where there are none, and nothing is said to follow.
        let no_more = page.text.contains("There are no more Reviews");
        assert_eq!(no_more, number == 4, "{number}");
    }
    assert_eq!(found.len(), 120);
}

#[test]
fn the_settings_are_all_there_or_the_pages_are_off() {
    let all = [
        ("POSTHOUSE_ADMIN_SOCKET", "/run/posthouse/admin.sock"),
        ("POSTHOUSE_ADMIN_ORIGIN", "https://mx1.example.ts.net:8443/"),
        ("POSTHOUSE_ADMIN_LOGINS", "a@example.com, b@example.com"),
    ];
    let read = |vars: &[(&str, &str)]| {
        Settings::from_vars(|name| {
            vars.iter()
                .find(|(set, _)| *set == name)
                .map(|(_, value)| (*value).to_owned())
        })
    };
    assert_eq!(read(&[]), Ok(None));
    assert_eq!(
        read(&all),
        Ok(Some(Settings {
            socket: "/run/posthouse/admin.sock".into(),
            origin: ORIGIN.into(),
            logins: vec!["a@example.com".into(), "b@example.com".into()],
        }))
    );
    for left_out in 0..all.len() {
        let mut some = all.to_vec();
        some.remove(left_out);
        read(&some).expect_err("some settings are missing");
    }
    let mut nobody = all;
    nobody[2].1 = " , ";
    read(&nobody).expect_err("nobody is allowed in");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn the_pages_are_served_on_a_unix_socket(db: PgPool) {
    // Short, since a socket's path has a limit of about 100 characters.
    let path = std::env::temp_dir().join(format!("ph-{}.sock", Uuid::now_v7().simple()));
    // What a server that was killed leaves behind.
    drop(std::os::unix::net::UnixListener::bind(&path).unwrap());

    let listener = Listener::bind(&path).unwrap();
    assert!(
        Listener::bind(&path).is_err(),
        "took a running server's socket"
    );
    let server = tokio::spawn(axum::serve(listener, pages(&db)).into_future());
    let mut stream = tokio::net::UnixStream::connect(&path).await.unwrap();
    let request = format!(
        "GET /jobs HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\
         Tailscale-User-Login: {OPERATOR}\r\nX-Forwarded-For: 100.64.0.7\r\n\r\n"
    );
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut answer = String::new();
    tokio::time::timeout(Duration::from_secs(10), stream.read_to_string(&mut answer))
        .await
        .unwrap()
        .unwrap();
    server.abort();
    std::fs::remove_file(&path).unwrap();
    assert!(answer.starts_with("HTTP/1.1 200 OK"), "{answer}");
    assert!(answer.contains("Job queue"), "{answer}");
}
