//! The domain checks at sign-up (docs/build-plan.md, step 6): Spamhaus's
//! domain blocklist, the registered domain's age, and the Reviews they
//! raise.

mod common;

use axum::Router;
use axum::http::StatusCode;
use common::checks::StandIns;
use common::web::*;
use common::*;
use posthouse_server::checks::rdap::{RdapFailed, Registration};
use posthouse_server::db::MIGRATOR;
use posthouse_server::jobs::{self, Ran};
use serde_json::{Value, json};
use sqlx::PgPool;
use std::time::Instant;

const SPAM: [u8; 4] = [127, 0, 1, 2];
const ABUSED: [u8; 4] = [127, 0, 1, 102];

async fn try_sign_up(app: &Router, address: &str) -> Page {
    submit(
        app,
        "/sign-up",
        &[("name", NAME), ("address", address), ("password", PASSWORD)],
        None,
    )
    .await
}

/// Each Review raised, as its reason and details.
async fn reviews(db: &PgPool) -> Vec<(String, Value)> {
    sqlx::query_as("SELECT reason, details FROM domain_reviews ORDER BY raised_at, id")
        .fetch_all(db)
        .await
        .unwrap()
}

/// The kinds of the sign-up checks' jobs waiting to run. Each Domain's
/// `domain-check` job is the records' Checks', tested in records.rs.
async fn jobs_waiting(db: &PgPool) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT kind FROM jobs WHERE dead_at IS NULL AND kind <> 'domain-check' ORDER BY kind",
    )
    .fetch_all(db)
    .await
    .unwrap()
}

/// Whether the Domain has had a clean blocklist lookup.
async fn clean(db: &PgPool, name: &str) -> bool {
    sqlx::query_scalar("SELECT dbl_clean_at IS NOT NULL FROM domains WHERE name = $1")
        .bind(name)
        .fetch_one(db)
        .await
        .unwrap()
}

/// Moves the Domain to Verified, as step 6's checker will.
async fn verify(db: &PgPool, name: &str) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE domains SET stage = 'verified' WHERE name = $1")
        .bind(name)
        .execute(&mut setup(db).await)
        .await
        .map(|_| ())
}

/// Runs the due jobs of the checks' kinds, until none is left.
async fn run_jobs(db: &PgPool, stand_ins: &StandIns) -> Vec<Ran> {
    let kinds = jobs::every_kind(&stand_ins.checks(), &stand_ins.storage());
    let mut ran = Vec::new();
    while let Some(one) = jobs::run_next(db, &kinds).await.unwrap() {
        let failed = matches!(one, Ran::Failed { .. });
        ran.push(one);
        if failed {
            break;
        }
    }
    ran
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_name_or_its_registered_domain_on_the_blocklist_is_refused(db: PgPool) {
    let stand_ins = StandIns::default();
    stand_ins.list("spam.example", SPAM);
    stand_ins.list("phish.example", [127, 0, 1, 4]);
    stand_ins.list("example.co.uk", [127, 0, 1, 6]);
    let app = app_checked(db.clone(), &stand_ins);

    for (address, listed) in [
        ("joel@spam.example", "spam.example"),
        ("joel@mail.phish.example", "phish.example"),
        ("joel@mail.example.co.uk", "example.co.uk"),
    ] {
        let page = try_sign_up(&app, address).await;
        assert_eq!(page.status, StatusCode::UNPROCESSABLE_ENTITY, "{address}");
        assert!(
            page.text.contains(&format!(
                "We can't accept {listed} because it's on Spamhaus's domain blocklist"
            )),
            "{address}: {}",
            page.text
        );
        assert!(
            page.text
                .contains(&format!("https://check.spamhaus.org/query/domain/{listed}")),
            "{}",
            page.text
        );
        assert!(page.text.contains(&format!("value=\"{address}\"")));
        assert!(!page.text.contains(PASSWORD));
        assert!(page.session().is_none());
    }
    let users: i64 = sqlx::query_scalar("SELECT count(*) FROM users")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(users, 0);
    assert!(jobs_waiting(&db).await.is_empty());
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn an_abused_legitimate_domain_signs_up_and_is_flagged(db: PgPool) {
    let stand_ins = StandIns::default();
    stand_ins.list("abused.example", ABUSED);
    let app = app_checked(db.clone(), &stand_ins);

    sign_up(&app, "joel@mail.abused.example", PASSWORD).await;

    assert_eq!(
        reviews(&db).await,
        [(
            "dbl_abused".to_owned(),
            json!({ "name": "abused.example", "listing": "abused_spam" })
        )]
    );
    assert!(clean(&db, "mail.abused.example").await);
    verify(&db, "mail.abused.example").await.unwrap();
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_clean_domain_signs_up_with_no_review_and_its_age_is_looked_up(db: PgPool) {
    let stand_ins = StandIns::default();
    let app = app_checked(db.clone(), &stand_ins);

    sign_up(&app, "joel@example.com", PASSWORD).await;

    assert!(reviews(&db).await.is_empty());
    assert!(clean(&db, "example.com").await);
    assert_eq!(jobs_waiting(&db).await, ["rdap-age"]);
    run_jobs(&db, &stand_ins).await;
    assert!(reviews(&db).await.is_empty());
    assert!(jobs_waiting(&db).await.is_empty());
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_failed_lookup_signs_up_and_holds_verification_until_a_retry_is_clean(db: PgPool) {
    let stand_ins = StandIns::default();
    stand_ins.fail("example.com");
    let app = app_checked(db.clone(), &stand_ins);

    sign_up(&app, "joel@example.com", PASSWORD).await;

    assert!(!clean(&db, "example.com").await);
    assert_eq!(jobs_waiting(&db).await, ["dbl-lookup", "rdap-age"]);
    assert!(verify(&db, "example.com").await.is_err());

    // Still failing, it is tried again later.
    let kinds = jobs::every_kind(&stand_ins.checks(), &stand_ins.storage());
    let mut failed = false;
    while let Some(ran) = jobs::run_next(&db, &kinds).await.unwrap() {
        failed |= matches!(ran, Ran::Failed { .. });
    }
    assert!(failed);
    assert!(!clean(&db, "example.com").await);

    stand_ins.clear("example.com");
    sqlx::query("UPDATE jobs SET run_at = now() WHERE kind <> 'domain-check'")
        .execute(&db)
        .await
        .unwrap();
    run_jobs(&db, &stand_ins).await;
    assert!(clean(&db, "example.com").await);
    assert!(jobs_waiting(&db).await.is_empty());
    assert!(reviews(&db).await.is_empty());
    verify(&db, "example.com").await.unwrap();
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_lookup_slower_than_two_seconds_counts_as_failed(db: PgPool) {
    let stand_ins = StandIns::default();
    stand_ins.hang("example.com");
    let app = app_checked(db.clone(), &stand_ins);

    let started = Instant::now();
    sign_up(&app, "joel@example.com", PASSWORD).await;

    assert!(started.elapsed().as_secs_f64() < 4.0);
    assert!(!clean(&db, "example.com").await);
    assert_eq!(jobs_waiting(&db).await, ["dbl-lookup", "rdap-age"]);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn an_answer_the_blocklist_gives_for_an_error_is_a_failed_lookup(db: PgPool) {
    let stand_ins = StandIns::default();
    // Spamhaus's answer to a query through a public resolver.
    stand_ins.list("example.com", [127, 255, 255, 254]);
    let app = app_checked(db.clone(), &stand_ins);

    sign_up(&app, "joel@example.com", PASSWORD).await;

    assert!(!clean(&db, "example.com").await);
    assert_eq!(jobs_waiting(&db).await, ["dbl-lookup", "rdap-age"]);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_listing_found_by_the_retry_raises_a_review_and_never_verifies(db: PgPool) {
    let stand_ins = StandIns::default();
    stand_ins.fail("example.com");
    let app = app_checked(db.clone(), &stand_ins);
    sign_up(&app, "joel@example.com", PASSWORD).await;

    stand_ins.list("example.com", [127, 0, 1, 5]);
    run_jobs(&db, &stand_ins).await;

    assert_eq!(
        reviews(&db).await,
        [(
            "dbl_listed".to_owned(),
            json!({ "name": "example.com", "listing": "malware" })
        )]
    );
    assert!(!clean(&db, "example.com").await);
    assert!(jobs_waiting(&db).await.is_empty());
    assert!(verify(&db, "example.com").await.is_err());
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_name_that_is_itself_a_public_suffix_is_refused(db: PgPool) {
    let app = app(db);
    // A suffix from the list's private part, so the whole list is used.
    let page = try_sign_up(&app, "joel@github.io").await;
    assert_eq!(page.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(page.text.contains("be yours alone"), "{}", page.text);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_domain_whose_age_is_young_or_unknown_is_flagged(db: PgPool) {
    let stand_ins = StandIns::default();
    let young = jiff::Timestamp::now() - jiff::SignedDuration::from_hours(5 * 24);
    stand_ins.registry("young.example", Ok(Registration::On(young)));
    stand_ins.registry("no-date.example", Ok(Registration::NoDate));
    stand_ins.registry("no-server.example", Ok(Registration::NoServer));
    stand_ins.registry("unknown.example", Ok(Registration::NotFound));
    let app = app_checked(db.clone(), &stand_ins);
    for name in [
        "young.example",
        "no-date.example",
        "no-server.example",
        "unknown.example",
    ] {
        sign_up(&app, &format!("joel@mail.{name}"), PASSWORD).await;
    }

    run_jobs(&db, &stand_ins).await;

    let mut found: Vec<(String, String)> = reviews(&db)
        .await
        .into_iter()
        .map(|(reason, details)| {
            (
                details["registered_domain"].as_str().unwrap().into(),
                reason,
            )
        })
        .collect();
    found.sort();
    let found: Vec<(&str, &str)> = found
        .iter()
        .map(|(a, b)| (a.as_str(), b.as_str()))
        .collect();
    assert_eq!(
        found,
        [
            ("no-date.example", "age_unknown"),
            ("no-server.example", "age_unknown"),
            ("unknown.example", "age_unknown"),
            ("young.example", "new_domain"),
        ]
    );
    assert!(jobs_waiting(&db).await.is_empty());
    // A flag doesn't hold verification.
    verify(&db, "mail.young.example").await.unwrap();
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_registry_that_keeps_failing_flags_the_age_once_the_job_is_dead(db: PgPool) {
    let stand_ins = StandIns::default();
    stand_ins.registry("example.com", Err(RdapFailed("it timed out".into())));
    let app = app_checked(db.clone(), &stand_ins);
    sign_up(&app, "joel@example.com", PASSWORD).await;

    let ran = run_jobs(&db, &stand_ins).await;
    assert!(matches!(ran[..], [Ran::Failed { dead: false, .. }]));
    assert!(reviews(&db).await.is_empty());

    // Its last try.
    sqlx::query("UPDATE jobs SET attempts = $1 - 1, run_at = now() WHERE kind <> 'domain-check'")
        .bind(jobs::MAX_ATTEMPTS)
        .execute(&db)
        .await
        .unwrap();
    let ran = run_jobs(&db, &stand_ins).await;
    assert!(matches!(ran[..], [Ran::Failed { dead: true, .. }]));
    assert_eq!(
        reviews(&db).await,
        [(
            "age_unknown".to_owned(),
            json!({ "why": "its registry's RDAP server kept failing", "last_error": "it timed out" })
        )]
    );
}

/// As a person does with a dead one on the admin pages. What has been looked at isn't raised again.
#[sqlx::test(migrator = "MIGRATOR")]
async fn looking_the_age_up_again_raises_only_what_is_new(db: PgPool) {
    let stand_ins = StandIns::default();
    let app = app_checked(db.clone(), &stand_ins);
    sign_up(&app, "joel@example.com", PASSWORD).await;
    let young = jiff::Timestamp::now() - jiff::SignedDuration::from_hours(5 * 24);
    let look_again = async |attempts: i32| {
        sqlx::query("DELETE FROM jobs WHERE kind = 'rdap-age'")
            .execute(&db)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO jobs (kind, payload, attempts)
             SELECT 'rdap-age', jsonb_build_object('domain_id', id), $1 FROM domains",
        )
        .bind(attempts)
        .execute(&db)
        .await
        .unwrap();
        run_jobs(&db, &stand_ins).await;
        reviews(&db)
            .await
            .into_iter()
            .map(|(reason, _)| reason)
            .collect::<Vec<_>>()
    };

    // Found by a job that dies, and by one that finishes.
    stand_ins.registry("example.com", Err(RdapFailed("it timed out".into())));
    assert_eq!(look_again(jobs::MAX_ATTEMPTS - 1).await, ["age_unknown"]);
    for state in ["open", "decided_against", "cleared"] {
        sqlx::query(
            "UPDATE domain_reviews SET state = $1,
                 decided_at = CASE WHEN $1 = 'open' THEN NULL ELSE now() END",
        )
        .bind(state)
        .execute(&mut setup(&db).await)
        .await
        .unwrap();
        stand_ins.registry("example.com", Err(RdapFailed("it timed out".into())));
        assert_eq!(
            look_again(jobs::MAX_ATTEMPTS - 1).await,
            ["age_unknown"],
            "{state}"
        );
        stand_ins.registry("example.com", Ok(Registration::NoDate));
        assert_eq!(look_again(0).await, ["age_unknown"], "{state}");
    }

    stand_ins.registry("example.com", Ok(Registration::On(young)));
    assert_eq!(look_again(0).await, ["age_unknown", "new_domain"]);
    assert_eq!(look_again(0).await, ["age_unknown", "new_domain"]);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn checks_for_a_domain_deleted_since_finish_quietly(db: PgPool) {
    let stand_ins = StandIns::default();
    stand_ins.fail("example.com");
    let app = app_checked(db.clone(), &stand_ins);
    sign_up(&app, "joel@example.com", PASSWORD).await;
    stand_ins.clear("example.com");
    // A second sign-up for the address replaces the first, Domain and all.
    sign_up(&app, "joel@example.com", PASSWORD).await;

    let ran = run_jobs(&db, &stand_ins).await;
    assert!(
        ran.iter().all(|ran| matches!(ran, Ran::Finished(_))),
        "{ran:?}"
    );
    assert!(jobs_waiting(&db).await.is_empty());
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_sign_up_with_a_review_can_be_replaced_and_cleaned_up(db: PgPool) {
    let stand_ins = StandIns::default();
    stand_ins.list("example.com", ABUSED);
    let app = app_checked(db.clone(), &stand_ins);
    sign_up(&app, "joel@example.com", PASSWORD).await;

    sign_up(&app, "joel@example.com", PASSWORD).await;
    assert_eq!(reviews(&db).await.len(), 1);

    sqlx::query("UPDATE workspaces SET created_at = now() - interval '15 days'")
        .execute(&mut setup(&db).await)
        .await
        .unwrap();
    posthouse_server::cleanup::run(&db).await.unwrap();
    assert!(reviews(&db).await.is_empty());
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn reviews_are_audited_and_a_clean_lookup_alone_records_nothing(db: PgPool) {
    let stand_ins = StandIns::default();
    stand_ins.list("example.com", ABUSED);
    stand_ins.fail("example.net");
    let app = app_checked(db.clone(), &stand_ins);
    sign_up(&app, "joel@example.com", PASSWORD).await;
    sign_up(&app, "joel@example.net", PASSWORD).await;

    let created: Vec<String> = sqlx::query_scalar(
        "SELECT actor FROM audit_entries WHERE table_name = 'domain_reviews' AND action = 'create'",
    )
    .fetch_all(&db)
    .await
    .unwrap();
    assert_eq!(created.len(), 1);
    assert!(created[0].starts_with("sign-up: "), "{created:?}");

    stand_ins.clear("example.net");
    let before: i64 = sqlx::query_scalar("SELECT count(*) FROM audit_entries")
        .fetch_one(&db)
        .await
        .unwrap();
    run_jobs(&db, &stand_ins).await;
    assert!(clean(&db, "example.net").await);
    let after: i64 = sqlx::query_scalar("SELECT count(*) FROM audit_entries")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(after, before);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_listing_is_refused_even_when_the_other_lookup_never_answers(db: PgPool) {
    let stand_ins = StandIns::default();
    stand_ins.hang("mail.spam.example");
    stand_ins.list("spam.example", SPAM);
    let app = app_checked(db.clone(), &stand_ins);

    let page = try_sign_up(&app, "joel@mail.spam.example").await;

    assert_eq!(
        page.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        page.text
    );
    assert!(page.text.contains("We can't accept spam.example"));
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_name_too_long_to_look_up_is_checked_through_its_registered_domain(db: PgPool) {
    let stand_ins = StandIns::default();
    let label = "a".repeat(63);
    let registered = format!("{}.com", "b".repeat(49));
    let name = format!("{label}.{label}.{label}.{registered}");
    assert_eq!(name.len(), 245);
    // Under any zone it would be longer than DNS allows.
    stand_ins.fail(&name);
    let app = app_checked(db.clone(), &stand_ins);

    sign_up(&app, &format!("joel@{name}"), PASSWORD).await;

    assert!(clean(&db, &name).await);
    assert_eq!(jobs_waiting(&db).await, ["rdap-age"]);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_lookup_that_keeps_failing_raises_a_review_once_its_job_is_dead(db: PgPool) {
    let stand_ins = StandIns::default();
    stand_ins.fail("example.com");
    let app = app_checked(db.clone(), &stand_ins);
    sign_up(&app, "joel@example.com", PASSWORD).await;
    sqlx::query("DELETE FROM jobs WHERE kind = 'rdap-age'")
        .execute(&db)
        .await
        .unwrap();
    sqlx::query("UPDATE jobs SET attempts = $1 - 1 WHERE kind <> 'domain-check'")
        .bind(jobs::MAX_ATTEMPTS)
        .execute(&db)
        .await
        .unwrap();

    let ran = run_jobs(&db, &stand_ins).await;

    assert!(matches!(ran[..], [Ran::Failed { dead: true, .. }]));
    assert_eq!(
        reviews(&db).await,
        [(
            "dbl_unknown".to_owned(),
            json!({ "why": "the blocklist lookup kept failing", "last_error": "the stand-in fails for it" })
        )]
    );
    assert!(verify(&db, "example.com").await.is_err());
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_name_under_a_private_suffix_has_its_age_looked_up_at_the_registry(db: PgPool) {
    let stand_ins = StandIns::default();
    stand_ins.registry("github.io", Ok(Registration::NoDate));
    let app = app_checked(db.clone(), &stand_ins);
    sign_up(&app, "joel@joel.github.io", PASSWORD).await;

    run_jobs(&db, &stand_ins).await;

    let found = reviews(&db).await;
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].1["registered_domain"], "github.io");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_domain_that_is_a_public_suffix_has_its_age_unknown_at_once(db: PgPool) {
    let stand_ins = StandIns::default();
    // Signed up before public suffixes were refused.
    let workspace = common::mail::workspace(&db, "co.uk").await;
    let domain: uuid::Uuid = sqlx::query_scalar(
        "INSERT INTO domains (workspace_id, name) VALUES ($1, 'co.uk') RETURNING id",
    )
    .bind(workspace)
    .fetch_one(&mut setup(&db).await)
    .await
    .unwrap();
    let mut conn = db.acquire().await.unwrap();
    jobs::queue(&mut conn, posthouse_server::checks::rdap::job(domain))
        .await
        .unwrap();
    drop(conn);

    let ran = run_jobs(&db, &stand_ins).await;

    assert!(matches!(ran[..], [Ran::Finished(_)]), "{ran:?}");
    assert_eq!(reviews(&db).await[0].0, "age_unknown");
}

#[test]
fn the_registry_holds_the_domain_under_the_icann_suffix() {
    use posthouse_server::checks::registry_domain;
    // Under a private suffix, the registry holds the suffix itself.
    assert_eq!(registry_domain("joel.github.io"), Some("github.io"));
    // A wildcard rule, *.kawasaki.jp, needs the label under it.
    assert_eq!(
        registry_domain("example.foo.kawasaki.jp"),
        Some("example.foo.kawasaki.jp")
    );
    // An exception to it, !city.kawasaki.jp, is a domain of its own.
    assert_eq!(
        registry_domain("www.city.kawasaki.jp"),
        Some("city.kawasaki.jp")
    );
    assert_eq!(registry_domain("co.uk"), None);
}
