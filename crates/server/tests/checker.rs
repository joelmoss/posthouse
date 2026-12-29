//! The Checks of a Domain's records (docs/build-plan.md, step 6), run by
//! the `domain-check` job, with DNS answered by the stand-in.

mod common;

use common::checks::{NAMESERVER, StandIns, verified_by_a_check};
use common::reviews;
use common::web::*;
use common::*;
use posthouse_server::checks::checker;
use posthouse_server::checks::dns::Kind;
use posthouse_server::checks::records::Stage;
use posthouse_server::checks::reviews::Reason;
use posthouse_server::db::MIGRATOR;
use posthouse_server::jobs;
use serde_json::Value;
use sqlx::PgPool;
use std::net::IpAddr;
use uuid::Uuid;

const DOMAIN: &str = "example.com";
const SPAM: [u8; 4] = [127, 0, 1, 2];
const ABUSED: [u8; 4] = [127, 0, 1, 102];

async fn domain_id(db: &PgPool, name: &str) -> Uuid {
    sqlx::query_scalar("SELECT id FROM domains WHERE name = $1 ORDER BY created_at LIMIT 1")
        .bind(name)
        .fetch_one(db)
        .await
        .unwrap()
}

async fn token(db: &PgPool, id: Uuid) -> String {
    sqlx::query_scalar("SELECT ownership_token FROM domains WHERE id = $1")
        .bind(id)
        .fetch_one(db)
        .await
        .unwrap()
}

async fn stage(db: &PgPool, id: Uuid) -> String {
    sqlx::query_scalar("SELECT stage FROM domains WHERE id = $1")
        .bind(id)
        .fetch_one(db)
        .await
        .unwrap()
}

/// Sets columns on the Domain by hand, such as to move a time back.
async fn set(db: &PgPool, id: Uuid, assignments: &str) {
    // Only ever the fixed text of a test.
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "UPDATE domains SET {assignments} WHERE id = $1"
    )))
    .bind(id)
    .execute(&mut setup(db).await)
    .await
    .unwrap();
}

/// A Domain signed up at `name`, whose zone the stand-in serves.
async fn signed_up_at(db: &PgPool, stand_ins: &StandIns, name: &str) -> Uuid {
    let app = app_checked(db.clone(), stand_ins);
    sign_up(&app, &format!("joel@{name}"), PASSWORD).await;
    domain_id(db, name).await
}

/// A Domain signed up at `example.com`, with its nameserver.
async fn signed_up(db: &PgPool, stand_ins: &StandIns) -> Uuid {
    stand_ins.records.zone(DOMAIN);
    signed_up_at(db, stand_ins, DOMAIN).await
}

/// Adds every record a Domain needs to become Receiving.
async fn add_every_record(db: &PgPool, stand_ins: &StandIns, name: &str, id: Uuid) {
    let records = &stand_ins.records;
    let token = token(db, id).await;
    records.txt(
        &format!("_posthouse.{name}"),
        &format!("posthouse-verification={token}"),
    );
    records.txt(name, "v=spf1 include:_spf.posthousemail.net ~all");
    records.txt(&format!("_dmarc.{name}"), "v=DMARC1; p=none");
    records.mx(name, 10, "mx1.posthousemail.net");
    records.mx(name, 20, "mx2.posthousemail.net");
    records.dkim_cnames(name, id);
}

/// Runs the Domain's background Check now, as its job would in time, and
/// gives what it found.
async fn check(db: &PgPool, stand_ins: &StandIns, id: Uuid) -> Value {
    sqlx::query("UPDATE jobs SET run_at = now() WHERE key = 'domain-check:' || $1")
        .bind(id)
        .execute(db)
        .await
        .unwrap();
    let kinds = jobs::every_kind(&stand_ins.checks(), &stand_ins.storage());
    while let Some(ran) = jobs::run_next(db, &kinds).await.unwrap() {
        // Another job due, such as a blocklist retry, may fail as its test
        // means it to: the Check may not.
        if let jobs::Ran::Failed { id: job, .. } = ran {
            let kind: String = sqlx::query_scalar("SELECT kind FROM jobs WHERE id = $1")
                .bind(job)
                .fetch_one(db)
                .await
                .unwrap();
            assert_ne!(kind, checker::JOB, "{ran:?}");
        }
    }
    found(db, id).await
}

/// Runs the Domain's background Check a day after its last, when it looks the blocklist up again.
async fn check_the_next_day(db: &PgPool, stand_ins: &StandIns, id: Uuid) {
    set(db, id, "dbl_checked_at = dbl_checked_at - interval '1 day'").await;
    check(db, stand_ins, id).await;
}

/// Each Review of a listing, oldest first: its reason, the name and how it is listed, and where the
/// Review has got to.
async fn listings(db: &PgPool) -> Vec<(String, String, String, String)> {
    sqlx::query_as(
        "SELECT reason, details ->> 'name', details ->> 'listing', state
         FROM domain_reviews ORDER BY raised_at",
    )
    .fetch_all(db)
    .await
    .unwrap()
}

/// A Review of a listing of the Domain, as [`listings`] has it.
fn listing(reason: &str, listing: &str, state: &str) -> (String, String, String, String) {
    (reason.into(), DOMAIN.into(), listing.into(), state.into())
}

async fn newest(db: &PgPool) -> Uuid {
    sqlx::query_scalar("SELECT id FROM domain_reviews ORDER BY raised_at DESC LIMIT 1")
        .fetch_one(db)
        .await
        .unwrap()
}

/// The latest Check's result.
async fn found(db: &PgPool, id: Uuid) -> Value {
    sqlx::query_scalar::<_, Option<Value>>("SELECT last_check FROM domains WHERE id = $1")
        .bind(id)
        .fetch_one(db)
        .await
        .unwrap()
        .unwrap_or(Value::Null)
}

/// What a Check found of one record: right, missing, wrong or unknown.
fn status(found: &Value, key: &str) -> String {
    found[key]["status"]
        .as_str()
        .unwrap_or_else(|| panic!("no {key} in {found}"))
        .to_owned()
}

/// A record's problem, in words.
fn problem(found: &Value, key: &str) -> String {
    found[key]["problem"]
        .as_str()
        .unwrap_or_default()
        .to_owned()
}

/// The Domain's waiting `domain-check` job: in how many minutes it is due.
async fn next_check_in_minutes(db: &PgPool, id: Uuid) -> Option<i64> {
    sqlx::query_scalar(
        "SELECT round(extract(epoch FROM run_at - now()) / 60)::bigint FROM jobs
         WHERE key = 'domain-check:' || $1 AND dead_at IS NULL",
    )
    .bind(id)
    .fetch_optional(db)
    .await
    .unwrap()
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn each_record_is_found_missing_or_wrong_saying_what_is_wrong(db: PgPool) {
    let stand_ins = StandIns::default();
    let id = signed_up(&db, &stand_ins).await;
    let records = &stand_ins.records;
    records.txt("_posthouse.example.com", "posthouse-verification=0000");
    records.txt("example.com", "v=spf1 include:_spf.google.com ~all");
    records.txt("_spf.google.com", "v=spf1 ip4:192.0.2.0/24 ~all");
    records.mx("example.com", 1, "aspmx.l.google.com");

    let found = check(&db, &stand_ins, id).await;

    assert_eq!(status(&found, "ownership"), "wrong");
    assert_eq!(
        found["ownership"]["found"][0],
        "posthouse-verification=0000"
    );
    assert!(problem(&found, "ownership").contains("That isn't this domain's code"));
    assert_eq!(status(&found, "spf"), "wrong");
    assert!(problem(&found, "spf").contains("doesn't include _spf.posthousemail.net"));
    // Its own record, with ours added, to replace it.
    assert_eq!(
        found["spf"]["suggested"],
        "v=spf1 include:_spf.google.com include:_spf.posthousemail.net ~all"
    );
    assert_eq!(status(&found, "dmarc"), "missing");
    assert_eq!(found["dmarc"]["suggested"], "v=DMARC1; p=none");
    assert_eq!(status(&found, "mx"), "wrong");
    assert_eq!(found["mx"]["found"][0], "1 aspmx.l.google.com");
    assert_eq!(stage(&db, id).await, "unverified");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn spf_over_ten_lookups_is_wrong(db: PgPool) {
    let stand_ins = StandIns::default();
    let id = signed_up(&db, &stand_ins).await;
    let records = &stand_ins.records;
    records.txt(
        "example.com",
        "v=spf1 include:_spf.posthousemail.net include:a.example.net include:b.example.net ~all",
    );
    records.txt("a.example.net", "v=spf1 a mx include:c.example.net ~all");
    records.txt("b.example.net", "v=spf1 a mx exists:x.example.net ~all");
    records.txt("c.example.net", "v=spf1 a mx ptr ~all");

    let found = check(&db, &stand_ins, id).await;
    assert_eq!(status(&found, "spf"), "wrong");
    assert!(
        problem(&found, "spf").contains("more than 10 DNS lookups"),
        "{found}"
    );

    // Ten is within the limit.
    records.remove("c.example.net", Kind::Txt);
    records.txt("c.example.net", "v=spf1 a ~all");
    let found = check(&db, &stand_ins, id).await;
    assert_eq!(status(&found, "spf"), "right", "{found}");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn spf_must_let_our_include_pass_and_mx_must_be_exactly_ours(db: PgPool) {
    let stand_ins = StandIns::default();
    let id = signed_up(&db, &stand_ins).await;
    let records = &stand_ins.records;
    // Ours fails, and after all nothing is read.
    records.txt("example.com", "v=spf1 -include:_spf.posthousemail.net ~all");
    records.mx("example.com", 1, "mx1.posthousemail.net");
    records.mx("example.com", 2, "mx2.posthousemail.net");

    let found = check(&db, &stand_ins, id).await;
    assert_eq!(status(&found, "spf"), "wrong");
    assert_eq!(status(&found, "mx"), "wrong");
    assert!(
        problem(&found, "mx").contains("10 for mx1, and 20 for mx2"),
        "{found}"
    );

    records.remove("example.com", Kind::Txt);
    records.txt("example.com", "v=spf1 -all include:_spf.posthousemail.net");
    let found = check(&db, &stand_ins, id).await;
    assert_eq!(status(&found, "spf"), "wrong");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn spf_without_ours_is_wrong_even_when_its_includes_fail(db: PgPool) {
    let stand_ins = StandIns::default();
    let id = signed_up(&db, &stand_ins).await;
    stand_ins
        .records
        .txt("example.com", "v=spf1 include:other.example.net ~all");
    stand_ins.records.fail_lookups("other.example.net");
    let found = check(&db, &stand_ins, id).await;
    assert_eq!(status(&found, "spf"), "wrong");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn dns_text_with_a_nul_byte_is_kept(db: PgPool) {
    let stand_ins = StandIns::default();
    let id = signed_up(&db, &stand_ins).await;
    stand_ins.records.txt(
        "example.com",
        "v=spf1 include:_spf.posthousemail.net\0 ~all",
    );
    let found = check(&db, &stand_ins, id).await;
    assert_eq!(status(&found, "spf"), "right");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_subdomain_inherits_its_parent_s_dmarc_record(db: PgPool) {
    let stand_ins = StandIns::default();
    stand_ins.records.zone(DOMAIN);
    stand_ins
        .records
        .txt("_dmarc.example.com", "v=DMARC1; p=quarantine");
    let id = signed_up_at(&db, &stand_ins, "mail.example.com").await;

    let found = check(&db, &stand_ins, id).await;

    assert_eq!(status(&found, "dmarc"), "right", "{found}");
    assert_eq!(found["dmarc"]["inherited_from"], "example.com");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn the_ownership_record_verifies_the_domain_once_the_blocklist_is_clean(db: PgPool) {
    let stand_ins = StandIns::default();
    stand_ins.fail(DOMAIN);
    let id = signed_up(&db, &stand_ins).await;
    let token = token(&db, id).await;
    stand_ins.records.txt(
        "_posthouse.example.com",
        &format!("posthouse-verification={token}"),
    );

    let found = check(&db, &stand_ins, id).await;
    assert_eq!(status(&found, "ownership"), "right");
    assert_eq!(stage(&db, id).await, "unverified");

    // The next Check looks the blocklist up again, and finds it clean.
    stand_ins.clear(DOMAIN);
    check(&db, &stand_ins, id).await;
    assert_eq!(stage(&db, id).await, "verified");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn becoming_verified_gives_the_domain_its_required_addresses(db: PgPool) {
    let stand_ins = StandIns::default();

    let id = verified_by_a_check(&db, &stand_ins, DOMAIN).await;

    assert_eq!(
        required_addresses(&db, id).await,
        [
            ("abuse".to_owned(), true, false, true),
            ("postmaster".to_owned(), true, false, true),
        ]
    );
}

/// Say one verified with no Mailbox to hold them, or by an older server.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_verified_domain_without_required_addresses_gets_them_on_its_next_check(db: PgPool) {
    let stand_ins = StandIns::default();
    let id = signed_up(&db, &stand_ins).await;
    set(&db, id, "stage = 'verified'").await;
    assert_eq!(required_addresses(&db, id).await, []);

    check(&db, &stand_ins, id).await;

    assert_eq!(
        required_addresses(&db, id).await,
        [
            ("abuse".to_owned(), true, false, true),
            ("postmaster".to_owned(), true, false, true),
        ]
    );
}

/// The Domain's Required addresses: whether each is in the Mailbox of the
/// Sign-in address, whether it is Primary, and whether a Check's job made
/// it.
async fn required_addresses(db: &PgPool, id: Uuid) -> Vec<(String, bool, bool, bool)> {
    sqlx::query_as(
        "SELECT a.local_part, a.mailbox_id = joel.mailbox_id, a.is_primary,
                e.actor LIKE 'job: ' || $2 || ' %'
         FROM addresses a
         JOIN addresses joel ON joel.domain_id = a.domain_id AND joel.local_part = 'joel'
         JOIN audit_entries e ON e.table_name = 'addresses' AND e.row_id = a.id::text
                              AND e.action = 'create'
         WHERE a.domain_id = $1 AND a.required ORDER BY a.local_part",
    )
    .bind(id)
    .bind(checker::JOB)
    .fetch_all(db)
    .await
    .unwrap()
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_check_moves_a_domain_several_stages_at_once_but_only_in_order(db: PgPool) {
    let stand_ins = StandIns::default();
    let id = signed_up(&db, &stand_ins).await;
    add_every_record(&db, &stand_ins, DOMAIN, id).await;
    // MX is right, but DMARC isn't, so it stays Verified.
    stand_ins.records.remove("_dmarc.example.com", Kind::Txt);

    check(&db, &stand_ins, id).await;
    assert_eq!(stage(&db, id).await, "verified");

    stand_ins
        .records
        .txt("_dmarc.example.com", "v=DMARC1; p=none");
    check(&db, &stand_ins, id).await;
    assert_eq!(stage(&db, id).await, "receiving");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn three_clear_failures_drop_a_domain_never_below_verified(db: PgPool) {
    let stand_ins = StandIns::default();
    let id = signed_up(&db, &stand_ins).await;
    add_every_record(&db, &stand_ins, DOMAIN, id).await;
    check(&db, &stand_ins, id).await;
    assert_eq!(stage(&db, id).await, "receiving");

    // Every record goes, the Ownership record too.
    for (name, kind) in [
        ("_posthouse.example.com", Kind::Txt),
        ("example.com", Kind::Txt),
        ("example.com", Kind::Mx),
    ] {
        stand_ins.records.remove(name, kind);
    }
    check(&db, &stand_ins, id).await;
    check(&db, &stand_ins, id).await;
    assert_eq!(stage(&db, id).await, "receiving");
    check(&db, &stand_ins, id).await;
    assert_eq!(stage(&db, id).await, "verified");
    let dropped_from: Option<String> =
        sqlx::query_scalar("SELECT dropped_from FROM domains WHERE id = $1")
            .bind(id)
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(dropped_from.as_deref(), Some("receiving"));

    // It never goes below Verified.
    for _ in 0..3 {
        check(&db, &stand_ins, id).await;
    }
    assert_eq!(stage(&db, id).await, "verified");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn checks_that_couldn_t_check_drop_a_domain_only_after_seven_days(db: PgPool) {
    let stand_ins = StandIns::default();
    let id = signed_up(&db, &stand_ins).await;
    add_every_record(&db, &stand_ins, DOMAIN, id).await;
    check(&db, &stand_ins, id).await;
    assert_eq!(stage(&db, id).await, "receiving");

    stand_ins.records.silence(true);
    for _ in 0..4 {
        check(&db, &stand_ins, id).await;
    }
    assert_eq!(stage(&db, id).await, "receiving");

    set(
        &db,
        id,
        "unreachable_since = now() - interval '7 days 1 minute'",
    )
    .await;
    check(&db, &stand_ins, id).await;
    assert_eq!(stage(&db, id).await, "verified");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_lookup_beyond_the_nameservers_failing_is_not_an_outage(db: PgPool) {
    let stand_ins = StandIns::default();
    let id = signed_up(&db, &stand_ins).await;
    add_every_record(&db, &stand_ins, DOMAIN, id).await;
    check(&db, &stand_ins, id).await;
    assert_eq!(stage(&db, id).await, "receiving");

    let records = &stand_ins.records;
    records.remove("example.com", Kind::Txt);
    records.txt(
        "example.com",
        "v=spf1 include:_spf.posthousemail.net include:other.example.net ~all",
    );
    records.fail_lookups("other.example.net");
    for _ in 0..4 {
        check(&db, &stand_ins, id).await;
    }
    let (stage, timing): (String, bool) =
        sqlx::query_as("SELECT stage, unreachable_since IS NOT NULL FROM domains WHERE id = $1")
            .bind(id)
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(stage, "receiving");
    assert!(!timing, "a failed SPF include started the 7 days");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_domain_gone_from_dns_is_a_clear_failure(db: PgPool) {
    let stand_ins = StandIns::default();
    let id = signed_up(&db, &stand_ins).await;
    add_every_record(&db, &stand_ins, DOMAIN, id).await;
    check(&db, &stand_ins, id).await;

    stand_ins.records.gone(DOMAIN);
    let mut found = Value::Null;
    for _ in 0..3 {
        found = check(&db, &stand_ins, id).await;
    }
    assert_eq!(found["gone"], true, "{found}");
    assert_eq!(stage(&db, id).await, "verified");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn nameservers_at_non_public_addresses_are_never_asked(db: PgPool) {
    let stand_ins = StandIns::default();
    let non_public: Vec<IpAddr> = [
        "127.0.0.1",
        "10.0.0.53",
        "172.16.1.1",
        "192.168.1.1",
        "169.254.0.1",
        "100.64.0.1",
        "0.0.0.0",
        "::1",
        "fd00::53",
        "fe80::1",
        "::ffff:10.0.0.1",
        // 6to4 and Teredo carry an IPv4 address; NAT64's local-use
        // prefix, discard-only and the old site-local aren't public.
        "2002:7f00:1::1",
        "2001:0:4136:e378:8000:63bf:3fff:fdd2",
        "64:ff9b:1::a00:1",
        "100::1",
        "fec0::53",
        // Outside 2000::/3, IPv6's global unicast.
        "4000::53",
    ]
    .iter()
    .map(|ip| ip.parse().unwrap())
    .collect();
    stand_ins.records.zone_at(DOMAIN, &non_public);
    let id = signed_up_at(&db, &stand_ins, DOMAIN).await;

    let found = check(&db, &stand_ins, id).await;

    assert!(stand_ins.records.asked().is_empty());
    assert_eq!(status(&found, "ownership"), "unknown");
    assert!(
        found["unreachable"]
            .as_str()
            .unwrap_or_default()
            .contains("non-public addresses"),
        "{found}"
    );

    // With one public one among them, only that one is asked.
    let mut mixed = non_public.clone();
    mixed.push(NAMESERVER);
    stand_ins.records.zone_at(DOMAIN, &mixed);
    check(&db, &stand_ins, id).await;
    let asked = stand_ins.records.asked();
    assert!(!asked.is_empty());
    assert!(asked.iter().all(|ip| *ip == NAMESERVER), "{asked:?}");

    // A global IPv6 address is asked.
    let global: IpAddr = "2a00:1450:4009::53".parse().unwrap();
    stand_ins.records.zone_at(DOMAIN, &[global]);
    let before = stand_ins.records.asked().len();
    check(&db, &stand_ins, id).await;
    let asked = stand_ins.records.asked();
    assert!(asked.len() > before);
    assert!(asked[before..].iter().all(|ip| *ip == global), "{asked:?}");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn once_another_workspace_verifies_the_name_checks_stop(db: PgPool) {
    let stand_ins = StandIns::default();
    stand_ins.records.zone(DOMAIN);
    let app = app_checked(db.clone(), &stand_ins);
    sign_up(&app, "joel@example.com", PASSWORD).await;
    sign_up(&app, "ann@example.com", PASSWORD).await;
    let ids: Vec<Uuid> =
        sqlx::query_scalar("SELECT id FROM domains WHERE name = $1 ORDER BY created_at")
            .bind(DOMAIN)
            .fetch_all(&db)
            .await
            .unwrap();
    let (theirs, ours) = (ids[0], ids[1]);
    let token = token(&db, theirs).await;
    stand_ins.records.txt(
        "_posthouse.example.com",
        &format!("posthouse-verification={token}"),
    );
    check(&db, &stand_ins, theirs).await;
    assert_eq!(stage(&db, theirs).await, "verified");

    check(&db, &stand_ins, ours).await;
    let never_checked: bool =
        sqlx::query_scalar("SELECT checked_at IS NULL FROM domains WHERE id = $1")
            .bind(ours)
            .fetch_one(&db)
            .await
            .unwrap();
    assert!(never_checked);
    assert_eq!(next_check_in_minutes(&db, ours).await, None);
    assert!(next_check_in_minutes(&db, theirs).await.is_some());
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn two_workspaces_proving_the_name_at_once_leaves_it_with_one(db: PgPool) {
    let stand_ins = StandIns::default();
    stand_ins.records.zone(DOMAIN);
    let app = app_checked(db.clone(), &stand_ins);
    sign_up(&app, "joel@example.com", PASSWORD).await;
    sign_up(&app, "ann@example.com", PASSWORD).await;
    let ids: Vec<Uuid> =
        sqlx::query_scalar("SELECT id FROM domains WHERE name = $1 ORDER BY created_at")
            .bind(DOMAIN)
            .fetch_all(&db)
            .await
            .unwrap();
    let (first, second) = (ids[0], ids[1]);
    // Both Ownership records are in place, and both Checks look before
    // either applies.
    for id in [first, second] {
        let token = token(&db, id).await;
        stand_ins.records.txt(
            "_posthouse.example.com",
            &format!("posthouse-verification={token}"),
        );
    }
    let checks = stand_ins.checks();
    let mut looked = Vec::new();
    for id in [first, second] {
        let mut conn = db.acquire().await.unwrap();
        let target = checker::target(&mut conn, id)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let began = checker::database_now(&mut conn).await.unwrap();
        looked.push((id, began, checker::look(&checks, &target).await));
    }

    let mut results = Vec::new();
    for (id, began, looked) in &looked {
        let mut tx = db.begin().await.unwrap();
        sqlx::query("SET LOCAL posthouse.actor = 'migration'")
            .execute(&mut *tx)
            .await
            .unwrap();
        results.push(
            checker::apply(&mut tx, *id, *began, checker::By::Background, looked)
                .await
                .unwrap(),
        );
        // The transaction is still usable after losing the name.
        sqlx::query("SELECT 1").execute(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
    }
    assert!(matches!(
        results[0],
        checker::Applied::At {
            stage: Stage::Verified,
            ..
        }
    ));
    assert!(matches!(results[1], checker::Applied::Taken));
    assert_eq!(stage(&db, second).await, "unverified");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn background_checks_run_hourly_for_seven_days_then_daily(db: PgPool) {
    let stand_ins = StandIns::default();
    let id = signed_up(&db, &stand_ins).await;
    assert_eq!(next_check_in_minutes(&db, id).await, Some(60));

    check(&db, &stand_ins, id).await;
    assert_eq!(next_check_in_minutes(&db, id).await, Some(60));

    set(
        &db,
        id,
        "stage_changed_at = now() - interval '7 days 1 minute'",
    )
    .await;
    check(&db, &stand_ins, id).await;
    assert_eq!(next_check_in_minutes(&db, id).await, Some(24 * 60));
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn the_blocklist_is_looked_up_again_once_a_day(db: PgPool) {
    let stand_ins = StandIns::default();
    let id = signed_up(&db, &stand_ins).await;
    let dbl_checked = || async {
        sqlx::query_scalar::<_, bool>(
            "SELECT dbl_checked_at > now() - interval '1 minute' FROM domains WHERE id = $1",
        )
        .bind(id)
        .fetch_one(&db)
        .await
        .unwrap()
    };
    // Sign-up's lookup counts for the day.
    set(&db, id, "dbl_checked_at = now() - interval '23 hours'").await;
    check(&db, &stand_ins, id).await;
    assert!(!dbl_checked().await);
    // Then again the next day.
    set(&db, id, "dbl_checked_at = now() - interval '25 hours'").await;
    check(&db, &stand_ins, id).await;
    assert!(dbl_checked().await);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_listing_found_by_a_daily_check_opens_a_review_once(db: PgPool) {
    let stand_ins = StandIns::default();
    let id = signed_up(&db, &stand_ins).await;
    add_every_record(&db, &stand_ins, DOMAIN, id).await;
    check(&db, &stand_ins, id).await;

    stand_ins.list(DOMAIN, SPAM);
    for _ in 0..2 {
        check_the_next_day(&db, &stand_ins, id).await;
        assert_eq!(listings(&db).await, [listing("dbl_listed", "spam", "open")]);
    }
    // The Checks go on, and the Domain keeps its stage.
    assert_eq!(stage(&db, id).await, "receiving");
    assert_eq!(next_check_in_minutes(&db, id).await, Some(60));

    // Nor is there another while it is decided against. Another listing is another matter.
    reviews::decide_against(&db, newest(&db).await).await;
    check_the_next_day(&db, &stand_ins, id).await;
    assert_eq!(listings(&db).await.len(), 1);
    stand_ins.list(DOMAIN, ABUSED);
    check_the_next_day(&db, &stand_ins, id).await;
    assert_eq!(
        listings(&db).await,
        [
            listing("dbl_listed", "spam", "decided_against"),
            listing("dbl_abused", "abused_spam", "open"),
        ]
    );
    // One that goes away clears nothing.
    stand_ins.clear(DOMAIN);
    check_the_next_day(&db, &stand_ins, id).await;
    assert_eq!(listings(&db).await[1].3, "open");
}

/// A person has looked at it, so it isn't theirs to clear each day.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_cleared_listing_opens_another_review_only_after_a_clean_lookup(db: PgPool) {
    let stand_ins = StandIns::default();
    let name = "mail.example.com";
    stand_ins.records.zone(DOMAIN);
    let id = signed_up_at(&db, &stand_ins, name).await;
    for answer in [SPAM, ABUSED] {
        let before = listings(&db).await.len();
        stand_ins.list(name, answer);
        check_the_next_day(&db, &stand_ins, id).await;
        reviews::clear(&db, newest(&db).await).await;

        check_the_next_day(&db, &stand_ins, id).await;
        // A lookup that fails says nothing.
        stand_ins.fail(name);
        check_the_next_day(&db, &stand_ins, id).await;
        stand_ins.list(name, answer);
        check_the_next_day(&db, &stand_ins, id).await;
        assert_eq!(listings(&db).await.len(), before + 1);

        stand_ins.clear(name);
        check_the_next_day(&db, &stand_ins, id).await;
        stand_ins.list(name, answer);
        check_the_next_day(&db, &stand_ins, id).await;
        assert_eq!(listings(&db).await.len(), before + 2);
        reviews::clear(&db, newest(&db).await).await;
    }

    // The same listing, of its registered domain.
    stand_ins.clear(name);
    stand_ins.list(DOMAIN, ABUSED);
    check_the_next_day(&db, &stand_ins, id).await;
    let all = listings(&db).await;
    assert_eq!(all.len(), 5);
    assert_eq!(all[4], listing("dbl_abused", "abused_spam", "open"));
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_domain_past_unverified_with_a_listing_still_shows_its_records(db: PgPool) {
    let stand_ins = StandIns::default();
    stand_ins.records.zone(DOMAIN);
    let app = app_checked(db.clone(), &stand_ins);
    let session = sign_up(&app, "joel@example.com", PASSWORD).await;
    let id = domain_id(&db, DOMAIN).await;
    add_every_record(&db, &stand_ins, DOMAIN, id).await;
    check(&db, &stand_ins, id).await;
    stand_ins.list(DOMAIN, SPAM);
    check_the_next_day(&db, &stand_ins, id).await;
    reviews::decide_against(&db, newest(&db).await).await;

    let page = get_page(&app, &format!("/domains/{id}"), Some(&session)).await;

    assert!(!page.text.contains("be verified"), "{}", page.text);
    assert!(page.text.contains("data-records"), "{}", page.text);
}

/// Clearing it stands in for the clean lookup it has never had, and starts its Checks again.
#[sqlx::test(migrator = "MIGRATOR")]
async fn clearing_an_unverified_domains_listing_lets_it_become_verified(db: PgPool) {
    let stand_ins = StandIns::default();
    stand_ins.fail(DOMAIN);
    let id = signed_up(&db, &stand_ins).await;
    add_every_record(&db, &stand_ins, DOMAIN, id).await;
    // Not the retry of sign-up's own lookup, which would find it first.
    sqlx::query("DELETE FROM jobs WHERE kind = 'dbl-lookup'")
        .execute(&db)
        .await
        .unwrap();
    stand_ins.list(DOMAIN, SPAM);
    // The Check opens the Review, and the next does nothing, and is the last.
    check(&db, &stand_ins, id).await;
    check(&db, &stand_ins, id).await;
    assert_eq!(next_check_in_minutes(&db, id).await, None);
    let review = newest(&db).await;
    // Still not, once it is decided against.
    reviews::decide_against(&db, review).await;
    assert_eq!(next_check_in_minutes(&db, id).await, None);

    reviews::clear(&db, review).await;
    assert_eq!(next_check_in_minutes(&db, id).await, Some(0));
    check(&db, &stand_ins, id).await;

    assert_eq!(stage(&db, id).await, "receiving");
    // The listing, which is still there, is the one that was cleared.
    check_the_next_day(&db, &stand_ins, id).await;
    assert_eq!(
        listings(&db).await,
        [listing("dbl_listed", "spam", "cleared")]
    );
}

/// Sign-up's lookup was clean, and the Check that finds everything right finds the listing too.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_domain_isnt_verified_by_the_check_that_finds_it_listed(db: PgPool) {
    let stand_ins = StandIns::default();
    let id = signed_up(&db, &stand_ins).await;
    add_every_record(&db, &stand_ins, DOMAIN, id).await;
    stand_ins.list(DOMAIN, SPAM);

    check_the_next_day(&db, &stand_ins, id).await;

    assert_eq!(stage(&db, id).await, "unverified");
    assert_eq!(listings(&db).await, [listing("dbl_listed", "spam", "open")]);
    // Nor is one that is abused, though legitimate, kept from it.
    reviews::clear(&db, newest(&db).await).await;
    stand_ins.list(DOMAIN, ABUSED);
    check_the_next_day(&db, &stand_ins, id).await;
    assert_eq!(stage(&db, id).await, "receiving");
}

// One listing, however its two lookups answer.

const PHISHING: [u8; 4] = [127, 0, 1, 4];
const NAME: &str = "mail.example.com";

/// A Domain at a name under its registered domain, so two names are looked up.
async fn signed_up_under(db: &PgPool, stand_ins: &StandIns) -> Uuid {
    stand_ins.records.zone(DOMAIN);
    signed_up_at(db, stand_ins, NAME).await
}

/// Checks the Domain the next day, and says how many Reviews there have been. Each that is open is
/// then cleared, since a second is what a person would be asked to clear again.
async fn reviews_after_a_day(db: &PgPool, stand_ins: &StandIns, id: Uuid) -> usize {
    check_the_next_day(db, stand_ins, id).await;
    let all = listings(db).await;
    if all.iter().any(|review| review.3 == "open") {
        reviews::clear(db, newest(db).await).await;
    }
    all.len()
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_listing_is_the_same_whichever_name_answers_first(db: PgPool) {
    let stand_ins = StandIns::default();
    let id = signed_up_under(&db, &stand_ins).await;
    stand_ins.list(DOMAIN, SPAM);
    stand_ins.list_late(NAME, SPAM);
    assert_eq!(reviews_after_a_day(&db, &stand_ins, id).await, 1);

    stand_ins.list_late(DOMAIN, SPAM);
    stand_ins.list(NAME, SPAM);
    assert_eq!(reviews_after_a_day(&db, &stand_ins, id).await, 1);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_listing_is_the_same_whichever_code_comes_first(db: PgPool) {
    let stand_ins = StandIns::default();
    let id = signed_up(&db, &stand_ins).await;
    stand_ins.list_all(DOMAIN, &[PHISHING, SPAM]);
    assert_eq!(reviews_after_a_day(&db, &stand_ins, id).await, 1);

    stand_ins.list_all(DOMAIN, &[SPAM, PHISHING]);
    assert_eq!(reviews_after_a_day(&db, &stand_ins, id).await, 1);
    // Nor when one of the two goes.
    stand_ins.list(DOMAIN, SPAM);
    assert_eq!(reviews_after_a_day(&db, &stand_ins, id).await, 1);
}

/// Each name is listed, for the same thing or another, and on some days one lookup fails.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_listing_is_the_same_when_one_lookup_fails_that_day(db: PgPool) {
    let stand_ins = StandIns::default();
    let id = signed_up_under(&db, &stand_ins).await;
    let mut before = 0;
    for registered in [SPAM, PHISHING] {
        for fails_first in [None, Some(NAME), Some(DOMAIN)] {
            // Another listing than the last, after a clean lookup.
            stand_ins.clear(NAME);
            stand_ins.clear(DOMAIN);
            check_the_next_day(&db, &stand_ins, id).await;
            let days = [fails_first, None, Some(NAME), None, Some(DOMAIN), None];
            let mut opened = Vec::new();
            for fails in days {
                stand_ins.list(NAME, SPAM);
                stand_ins.list(DOMAIN, registered);
                if let Some(name) = fails {
                    stand_ins.fail(name);
                }
                let now = reviews_after_a_day(&db, &stand_ins, id).await;
                opened.push(now - before);
                before = now;
            }
            // Where the two differ and one is found a day late, that one is news.
            let late = usize::from(registered == PHISHING && fails_first.is_some());
            assert_eq!(
                opened,
                [1, late, 0, 0, 0, 0],
                "{registered:?} {fails_first:?}"
            );
        }
    }
}

/// Its lookup failed when the other's listing was found, and was clean later.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_name_listed_once_it_was_clean_is_another_listing(db: PgPool) {
    let stand_ins = StandIns::default();
    let id = signed_up_under(&db, &stand_ins).await;
    stand_ins.list(NAME, SPAM);
    stand_ins.fail(DOMAIN);
    assert_eq!(reviews_after_a_day(&db, &stand_ins, id).await, 1);
    stand_ins.clear(DOMAIN);
    assert_eq!(reviews_after_a_day(&db, &stand_ins, id).await, 1);

    stand_ins.list(DOMAIN, SPAM);
    assert_eq!(reviews_after_a_day(&db, &stand_ins, id).await, 2);
    assert_eq!(listings(&db).await[1].1, DOMAIN);
}

/// Such a listing stops its Checks, though an earlier lookup was clean.
#[sqlx::test(migrator = "MIGRATOR")]
async fn clearing_a_listing_found_later_on_an_unverified_domain_starts_its_checks(db: PgPool) {
    let stand_ins = StandIns::default();
    let id = signed_up(&db, &stand_ins).await;
    stand_ins.list(DOMAIN, SPAM);
    check_the_next_day(&db, &stand_ins, id).await;
    add_every_record(&db, &stand_ins, DOMAIN, id).await;
    check(&db, &stand_ins, id).await;
    assert_eq!(stage(&db, id).await, "unverified");
    assert_eq!(next_check_in_minutes(&db, id).await, None);

    reviews::clear(&db, newest(&db).await).await;
    check(&db, &stand_ins, id).await;

    assert_eq!(stage(&db, id).await, "receiving");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn clearing_a_lookup_that_kept_failing_lets_the_domain_become_verified(db: PgPool) {
    let stand_ins = StandIns::default();
    stand_ins.fail(DOMAIN);
    let id = signed_up(&db, &stand_ins).await;
    add_every_record(&db, &stand_ins, DOMAIN, id).await;
    sqlx::query("UPDATE jobs SET attempts = $1 - 1 WHERE kind = 'dbl-lookup'")
        .bind(jobs::MAX_ATTEMPTS)
        .execute(&db)
        .await
        .unwrap();
    check(&db, &stand_ins, id).await;
    assert_eq!(stage(&db, id).await, "unverified");

    reviews::clear(&db, newest(&db).await).await;
    check(&db, &stand_ins, id).await;

    assert_eq!(stage(&db, id).await, "receiving");
}

/// Its own next Check is still an hour off, and nothing about the blocklist changes.
#[sqlx::test(migrator = "MIGRATOR")]
async fn clearing_another_review_is_no_clean_lookup(db: PgPool) {
    let stand_ins = StandIns::default();
    stand_ins.fail(DOMAIN);
    let id = signed_up(&db, &stand_ins).await;
    let review = reviews::open(&db, Reason::NewDomain).await;

    reviews::clear(&db, review).await;

    let clean: bool = sqlx::query_scalar("SELECT dbl_clean_at IS NOT NULL FROM domains")
        .fetch_one(&db)
        .await
        .unwrap();
    assert!(!clean);
    assert_eq!(next_check_in_minutes(&db, id).await, Some(60));
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_blocklist_retry_after_a_check_s_clean_answer_changes_nothing(db: PgPool) {
    let stand_ins = StandIns::default();
    stand_ins.fail(DOMAIN);
    let id = signed_up(&db, &stand_ins).await;
    add_every_record(&db, &stand_ins, DOMAIN, id).await;
    // The Check's own lookup is clean, and verifies it.
    stand_ins.clear(DOMAIN);
    check(&db, &stand_ins, id).await;
    assert_eq!(stage(&db, id).await, "receiving");

    // The retry queued at sign-up then finds a listing.
    stand_ins.list(DOMAIN, [127, 0, 1, 2]);
    sqlx::query("UPDATE jobs SET run_at = now() WHERE kind = 'dbl-lookup'")
        .execute(&db)
        .await
        .unwrap();
    let kinds = jobs::every_kind(&stand_ins.checks(), &stand_ins.storage());
    while jobs::run_next(&db, &kinds).await.unwrap().is_some() {}
    let reviews: i64 = sqlx::query_scalar("SELECT count(*) FROM domain_reviews")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(reviews, 0);
    assert_eq!(stage(&db, id).await, "receiving");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn checks_write_no_audit_entries_but_stage_changes_do(db: PgPool) {
    let stand_ins = StandIns::default();
    let id = signed_up(&db, &stand_ins).await;
    let changes = || async {
        sqlx::query_scalar::<_, Value>(
            "SELECT jsonb_build_object('actor', actor, 'after', after) FROM audit_entries
             WHERE table_name = 'domains' AND action = 'update' ORDER BY at, id",
        )
        .fetch_all(&db)
        .await
        .unwrap()
    };
    check(&db, &stand_ins, id).await;
    assert_eq!(changes().await, Vec::<Value>::new());

    add_every_record(&db, &stand_ins, DOMAIN, id).await;
    check(&db, &stand_ins, id).await;
    // Verified, then Receiving on the Check its DKIM keys bring: no other
    // entries.
    let changes = changes().await;
    let stages: Vec<&Value> = changes
        .iter()
        .map(|change| &change["after"]["stage"])
        .collect();
    assert_eq!(stages, ["verified", "receiving"], "{changes:?}");
    assert!(
        changes.iter().all(|change| change["actor"]
            .as_str()
            .unwrap()
            .starts_with("job: domain-check ")),
        "{changes:?}"
    );
}
