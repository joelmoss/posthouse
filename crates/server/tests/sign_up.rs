//! Signing up on the website: the Address someone wants and a password make
//! their User, Workspace, Domain, Mailbox and Address in one go
//! (docs/build-plan.md, step 4).

mod common;

use axum::Router;
use axum::http::StatusCode;
use common::web::*;
use common::*;
use serde_json::json;
use sqlx::PgPool;

const NEW_ADDRESS: &str = "joel@example.com";

async fn sign_in_as(app: &Router, address: &str, password: &str) -> Response {
    post(
        app,
        "/v1/auth/password",
        json!({ "sign_in_address": address, "password": password, "device": device() }),
    )
    .await
}

#[sqlx::test(migrator = "posthouse_server::db::MIGRATOR")]
async fn someone_who_signs_up_can_open_their_new_mailbox_from_the_app(db: PgPool) {
    let app = app(db);

    let page = submit(
        &app,
        "/sign-up",
        &[
            ("name", "  Zoë   O'Neil "),
            ("address", "Joel@Example.com"),
            ("password", PASSWORD),
        ],
        None,
    )
    .await;
    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.text);
    assert_eq!(page.location(), "/sign-up/passkey");

    let signed_in = sign_in_as(&app, NEW_ADDRESS, PASSWORD).await;
    assert_eq!(signed_in.status, StatusCode::OK, "{}", signed_in.body);
    let token = signed_in.body["access_token"].as_str().unwrap();
    let me = get_signed_in(&app, "/v1/me", token).await.body;
    assert_eq!(me["workspaces"][0]["name"], "example.com");
    let mailbox = &me["mailboxes"][0];
    assert_eq!(mailbox["primary_address"], NEW_ADDRESS);
    assert_eq!(mailbox["name"], "Zoë O'Neil");
    assert_eq!(mailbox["workspace_id"], me["workspaces"][0]["id"]);

    let path = format!("/v1/mailboxes/{}/labels", mailbox["id"].as_str().unwrap());
    let labels = get_signed_in(&app, &path, token).await.body;
    let roles: Vec<&str> = labels["labels"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|label| label["role"].as_str())
        .collect();
    assert_eq!(roles.len(), 6, "{labels}");
    for role in ["inbox", "archive", "sent", "drafts", "junk", "trash"] {
        assert!(roles.contains(&role), "no {role} label: {labels}");
    }
    assert_eq!(labels["version"], mailbox["version"]);
}

#[sqlx::test(migrator = "posthouse_server::db::MIGRATOR")]
async fn a_bad_address_or_short_password_shows_the_form_again_and_makes_nothing(db: PgPool) {
    let app = app(db);
    // Each part is allowed, but together they're over 254 characters.
    let label = "a".repeat(63);
    let too_long = format!("{}@{label}.{label}.{label}.com", "j".repeat(64));
    let cases = [
        ("joel", PASSWORD, "Enter the whole address"),
        (too_long.as_str(), PASSWORD, "at most 254 characters"),
        (
            "joel..moss@example.com",
            PASSWORD,
            "start or end with a dot",
        ),
        // Mail to joel+anything@ reaches joel@ (docs/adr/0019).
        ("joel+news@example.com", PASSWORD, "without the +"),
        ("joel@localhost", PASSWORD, "a domain name, such as"),
        ("joel@192.168.1.1", PASSWORD, "a domain name, such as"),
        ("joel@-example.com", PASSWORD, "a domain name, such as"),
        ("joel@mail.posthouse.email", PASSWORD, "your own domain"),
        ("joel@posthouse.email", PASSWORD, "your own domain"),
        ("joel@posthousemail.net", PASSWORD, "your own domain"),
        // The Kelvin sign, which lowercases to an ASCII k.
        (
            "\u{212A}joel@example.com",
            PASSWORD,
            "start or end with a dot",
        ),
        (
            "joel@\u{212A}example.com",
            PASSWORD,
            "a domain name, such as",
        ),
        (NEW_ADDRESS, "too short", "at least 12 characters"),
        (NEW_ADDRESS, &"x".repeat(257), "at most 256 characters"),
    ];
    for (address, password, message) in cases {
        let page = submit(
            &app,
            "/sign-up",
            &[("name", NAME), ("address", address), ("password", password)],
            None,
        )
        .await;
        assert_eq!(page.status, StatusCode::UNPROCESSABLE_ENTITY, "{address}");
        assert!(page.text.contains(message), "{address}: {}", page.text);
        assert!(page.session().is_none(), "{address}");
    }

    let signed_in = sign_in_as(&app, NEW_ADDRESS, "too short").await;
    assert_eq!(signed_in.problem(), "sign-in-failed");
}

#[sqlx::test(migrator = "posthouse_server::db::MIGRATOR")]
async fn the_form_keeps_the_address_but_never_the_password(db: PgPool) {
    let app = app(db);
    let page = submit(
        &app,
        "/sign-up",
        &[
            ("name", NAME),
            ("address", "<b>joel</b>@example.com"),
            ("password", "short secret"),
        ],
        None,
    )
    .await;
    assert!(
        page.text.contains("joel&#60;/b&#62;@example.com"),
        "{}",
        page.text
    );
    assert!(!page.text.contains("<b>joel"));
    assert!(!page.text.contains("short secret"));
}

#[sqlx::test(migrator = "posthouse_server::db::MIGRATOR")]
async fn signing_up_again_while_the_domain_is_unverified_replaces_the_first_sign_up(db: PgPool) {
    let app = app(db);
    let first = sign_up(&app, NEW_ADDRESS, PASSWORD).await;

    let second = sign_up(&app, NEW_ADDRESS, "another long passphrase").await;

    assert_eq!(
        sign_in_as(&app, NEW_ADDRESS, PASSWORD).await.problem(),
        "sign-in-failed"
    );
    let signed_in = sign_in_as(&app, NEW_ADDRESS, "another long passphrase").await;
    assert_eq!(signed_in.status, StatusCode::OK, "{}", signed_in.body);
    let token = signed_in.body["access_token"].as_str().unwrap();
    let me = get_signed_in(&app, "/v1/me", token).await.body;
    assert_eq!(me["workspaces"].as_array().unwrap().len(), 1, "{me}");

    let replaced = get_page(&app, "/sign-up/passkey", Some(&first)).await;
    assert_eq!(replaced.location(), "/sign-in");
    let kept = get_page(&app, "/sign-up/passkey", Some(&second)).await;
    assert_eq!(kept.status, StatusCode::OK);
}

#[sqlx::test(migrator = "posthouse_server::db::MIGRATOR")]
async fn no_one_can_sign_up_at_a_domain_once_it_is_verified(db: PgPool) {
    let app = app(db.clone());
    sign_up(&app, NEW_ADDRESS, PASSWORD).await;
    // Step 6 proves ownership; until it exists, the test does.
    sqlx::query("UPDATE domains SET stage = 'verified' WHERE name = 'example.com'")
        .execute(&mut setup(&db).await)
        .await
        .unwrap();

    for address in [NEW_ADDRESS, "someone.else@example.com"] {
        let page = submit(
            &app,
            "/sign-up",
            &[
                ("name", NAME),
                ("address", address),
                ("password", "another long passphrase"),
            ],
            None,
        )
        .await;
        assert_eq!(
            page.status,
            StatusCode::CONFLICT,
            "{address}: {}",
            page.text
        );
        assert!(page.text.contains("already on Posthouse"), "{}", page.text);
        assert!(page.session().is_none());
    }
    let signed_in = sign_in_as(&app, NEW_ADDRESS, PASSWORD).await;
    assert_eq!(signed_in.status, StatusCode::OK, "{}", signed_in.body);
}

#[sqlx::test(migrator = "posthouse_server::db::MIGRATOR")]
async fn others_can_sign_up_at_a_domain_while_it_is_unverified(db: PgPool) {
    let app = app(db);
    sign_up(&app, NEW_ADDRESS, PASSWORD).await;

    sign_up(&app, "someone.else@example.com", "another long passphrase").await;

    for (address, password) in [
        (NEW_ADDRESS, PASSWORD),
        ("someone.else@example.com", "another long passphrase"),
    ] {
        let signed_in = sign_in_as(&app, address, password).await;
        assert_eq!(signed_in.status, StatusCode::OK, "{address}");
    }
}

#[sqlx::test(migrator = "posthouse_server::db::MIGRATOR")]
async fn too_many_sign_ups_from_one_caller_make_it_wait(db: PgPool) {
    let settings = posthouse_server::state::Settings {
        limits: posthouse_server::auth::limits::Limits {
            sign_ups_per_ip: 2,
            ..Default::default()
        },
        ..Default::default()
    };
    let app = app_with(db, settings, CALLER.into());
    sign_up(&app, "one@example.com", PASSWORD).await;
    let refused = submit(
        &app,
        "/sign-up",
        &[("name", NAME), ("address", "two"), ("password", PASSWORD)],
        None,
    )
    .await;
    assert_eq!(refused.status, StatusCode::UNPROCESSABLE_ENTITY);

    let page = submit(
        &app,
        "/sign-up",
        &[
            ("name", NAME),
            ("address", "three@example.com"),
            ("password", PASSWORD),
        ],
        None,
    )
    .await;

    assert_eq!(page.status, StatusCode::TOO_MANY_REQUESTS, "{}", page.text);
    assert!(page.text.contains("Too many sign-ups"), "{}", page.text);
    assert!(page.session().is_none());
}

#[sqlx::test(migrator = "posthouse_server::db::MIGRATOR")]
async fn a_sign_up_never_replaces_a_workspace_whose_domain_was_verified_while_it_waited(
    db: PgPool,
) {
    let app = app(db.clone());
    sign_up(&app, NEW_ADDRESS, PASSWORD).await;
    let counts = "SELECT ARRAY[(SELECT count(*) FROM workspaces), (SELECT count(*) FROM domains),
                              (SELECT count(*) FROM mailboxes), (SELECT count(*) FROM addresses)]";
    let before: Vec<i64> = sqlx::query_scalar(counts).fetch_one(&db).await.unwrap();
    // A Check verifies the Domain but hasn't committed yet, so the sign-up
    // still finds it Unverified until it waits on the Domain's lock.
    let mut check = setup(&db).await;
    sqlx::query("BEGIN").execute(&mut check).await.unwrap();
    sqlx::query("UPDATE domains SET stage = 'verified' WHERE name = 'example.com'")
        .execute(&mut check)
        .await
        .unwrap();
    let check_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut check)
        .await
        .unwrap();

    let commit_once_the_sign_up_waits = async {
        let mut watch = setup(&db).await;
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let waiting: bool = sqlx::query_scalar(
                    "SELECT EXISTS (SELECT 1 FROM pg_stat_activity
                                    WHERE $1 = ANY (pg_blocking_pids(pid)))",
                )
                .bind(check_pid)
                .fetch_one(&mut watch)
                .await
                .unwrap();
                if waiting {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the sign-up never waited on the Domain");
        sqlx::query("COMMIT").execute(&mut check).await.unwrap();
    };
    let (page, ()) = tokio::join!(
        submit(
            &app,
            "/sign-up",
            &[
                ("name", NAME),
                ("address", NEW_ADDRESS),
                ("password", "another long passphrase"),
            ],
            None,
        ),
        commit_once_the_sign_up_waits
    );

    assert_eq!(page.status, StatusCode::CONFLICT, "{}", page.text);
    assert!(page.text.contains("already on Posthouse"), "{}", page.text);
    assert!(page.session().is_none());
    let signed_in = sign_in_as(&app, NEW_ADDRESS, PASSWORD).await;
    assert_eq!(signed_in.status, StatusCode::OK, "{}", signed_in.body);
    let after: Vec<i64> = sqlx::query_scalar(counts).fetch_one(&db).await.unwrap();
    assert_eq!(after, before);
    let stage: String =
        sqlx::query_scalar("SELECT stage::text FROM domains WHERE name = 'example.com'")
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(stage, "verified");
}
