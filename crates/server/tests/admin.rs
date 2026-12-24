//! The admin pages (docs/adr/0029): who is let in, the audit trail's filters,
//! the job queue, and running a dead job again.

mod common;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use common::web::{Page, load, sign_up};
use common::{PASSWORD, app, setup};
use posthouse_server::admin::{self, Listener, Settings};
use posthouse_server::audit::Actor;
use posthouse_server::db::MIGRATOR;
use posthouse_server::jobs::{self, Kinds, NewJob, Ran, RunAgain};
use posthouse_server::state::{AppState, Settings as ServerSettings};
use serde_json::{Value, json};
use sqlx::PgPool;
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

async fn run_again_from(db: &PgPool, id: Uuid, reason: &str, origin: Option<&str>) -> Page {
    let body = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("reason", reason)
        .finish();
    let mut request = from(OPERATOR, "POST", &format!("/jobs/{id}/run-again"))
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
    if let Some(origin) = origin {
        request = request.header(header::ORIGIN, origin);
    }
    load(&pages(db), request.body(Body::from(body)).unwrap()).await
}

async fn run_again(db: &PgPool, id: Uuid, reason: &str) -> Page {
    run_again_from(db, id, reason, Some(ORIGIN)).await
}

async fn job(db: &PgPool, kind: &str, key: Option<&str>, attempts: i32, dead: bool) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO jobs (kind, key, payload, attempts, last_error, dead_at)
         VALUES ($1, $2, '{\"to\": \"payload@example.net\"}', $3,
                 CASE WHEN $3 > 0 THEN 'the error of ' || $1 END,
                 CASE WHEN $4 THEN now() END)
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
    let id = job(&db, "read-mail", Some("key@example.net"), 8, true).await;
    for path in ["/jobs".to_owned(), format!("/jobs/{id}")] {
        let page = open(&db, &path).await;
        assert!(page.text.contains("read-mail"), "{}", page.text);
        for hidden in ["key@example.net", "payload@example.net", "the error of"] {
            assert!(!page.text.contains(hidden), "{hidden} on {path}");
        }
    }
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_dead_job_is_run_again_by_the_operator_with_a_reason(db: PgPool) {
    let id = job(&db, "rdap-age", None, 8, true).await;

    for reason in ["", "  ", "two\nlines", &"x".repeat(201)] {
        let page = run_again(&db, id, reason).await;
        assert_eq!(page.status, StatusCode::UNPROCESSABLE_ENTITY, "{reason:?}");
    }
    assert!(is_dead(&db, id).await);

    let page = run_again(&db, id, "the registry is back").await;
    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.text);

    let entries: Vec<Value> =
        sqlx::query_scalar("SELECT to_jsonb(e) FROM audit_entries e WHERE table_name = 'jobs'")
            .fetch_all(&db)
            .await
            .unwrap();
    assert_eq!(entries.len(), 1, "{entries:#?}");
    let entry = &entries[0];
    assert_eq!(
        entry["actor"],
        format!("operator: {OPERATOR}: the registry is back")
    );
    assert_eq!(entry["row_id"], json!(id));
    assert_eq!(entry["ip"], "100.64.0.7");
    assert_eq!(
        entry["after"],
        json!({ "kind": "rdap-age", "attempts": 0, "dead_at": null })
    );

    // A worker takes it straight away.
    let kinds = Kinds::default().add("rdap-age", |_, _| Box::pin(async { Ok(()) }));
    assert_eq!(
        jobs::run_next(&db, &kinds).await.unwrap(),
        Some(Ran::Finished(id))
    );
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
    assert_eq!(outcomes, [RunAgain::Queued, RunAgain::NotDead]);
    let recorded: i64 =
        sqlx::query_scalar("SELECT count(*) FROM audit_entries WHERE table_name = 'jobs'")
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(recorded, 1);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_dead_job_is_not_run_again_while_its_key_is_pending(db: PgPool) {
    let id = job(&db, "rdap-age", Some("rdap-age:1"), 8, true).await;
    let mut conn = db.acquire().await.unwrap();
    let pending = jobs::queue(&mut conn, NewJob::new("rdap-age").key("rdap-age:1"))
        .await
        .unwrap()
        .expect("queued");

    let before = open(&db, &format!("/jobs/{id}")).await;
    assert!(
        before.text.contains(&format!("/jobs/{pending}")),
        "{}",
        before.text
    );
    let page = run_again(&db, id, "testing").await;
    assert_eq!(page.status, StatusCode::CONFLICT, "{}", page.text);
    assert!(is_dead(&db, id).await);

    // While the pending one runs, whether its key will be free isn't known.
    let mut running = db.begin().await.unwrap();
    sqlx::query("DELETE FROM jobs WHERE id = $1")
        .bind(pending)
        .execute(&mut *running)
        .await
        .unwrap();
    let outcome = jobs::run_again(&db, id, &by_hand().into()).await.unwrap();
    assert_eq!(outcome, RunAgain::Busy);
    running.commit().await.unwrap();
    let outcome = jobs::run_again(&db, id, &by_hand().into()).await.unwrap();
    assert_eq!(outcome, RunAgain::Queued);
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
