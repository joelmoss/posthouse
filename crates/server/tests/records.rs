//! The records page (docs/build-plan.md, step 6): what it shows of the
//! latest Check, and the Checks it starts, with DNS answered by the
//! stand-in. tests/checker.rs tests the Checks themselves.

mod common;

use axum::Router;
use axum::http::StatusCode;
use common::checks::StandIns;
use common::reviews;
use common::web::*;
use common::*;
use posthouse_server::checks::dns::Kind;
use posthouse_server::checks::reviews::Reason;
use posthouse_server::db::MIGRATOR;
use posthouse_server::jobs;
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

const DOMAIN: &str = "example.com";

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

/// Lets the website check again straight away.
async fn allow_another_check(db: &PgPool, id: Uuid) {
    set(
        db,
        id,
        "check_claimed_at = now() - interval '11 seconds', checked_at = now() - interval '2 minutes'",
    )
    .await;
}

/// The page's text as a reader sees it, with the escapes undone.
fn shown(page: &Page) -> String {
    page.text
        .replace("&#39;", "'")
        .replace("&quot;", "\"")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

/// What a record's card shows: right, missing, wrong, unknown or waiting.
fn card(page: &Page, key: &str) -> String {
    let marker = format!("aria-labelledby=\"{key}-title\"");
    let at = page
        .text
        .find(&marker)
        .unwrap_or_else(|| panic!("no {key} card: {}", page.text));
    let before = &page.text[..at];
    let class = &before[before.rfind("class=\"record ").expect("a card's class") + 14..];
    class.split('"').next().unwrap().to_owned()
}

/// A signed-up Domain at `example.com` with its nameserver, and the
/// session that signed it up.
async fn signed_up(db: &PgPool, stand_ins: &StandIns) -> (Router, String, Uuid) {
    stand_ins.records.zone(DOMAIN);
    let app = app_checked(db.clone(), stand_ins);
    let session = sign_up(&app, "joel@example.com", PASSWORD).await;
    let id = domain_id(db, DOMAIN).await;
    (app, session, id)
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

async fn records_page(app: &Router, id: Uuid, session: &str) -> Page {
    let page = get_page(app, &format!("/domains/{id}"), Some(session)).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.text);
    page
}

async fn check_now(app: &Router, id: Uuid, session: &str) -> Page {
    let page = submit(app, &format!("/domains/{id}/check"), &[], Some(session)).await;
    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.text);
    assert_eq!(page.location(), format!("/domains/{id}"));
    page
}

/// Runs the Domain's background Check now, as its job would in time.
async fn run_check_job(db: &PgPool, stand_ins: &StandIns) {
    sqlx::query("UPDATE jobs SET run_at = now() WHERE kind = 'domain-check'")
        .execute(db)
        .await
        .unwrap();
    let kinds = jobs::every_kind(&stand_ins.checks(), &stand_ins.storage());
    while let Some(ran) = jobs::run_next(db, &kinds).await.unwrap() {
        assert!(matches!(ran, jobs::Ran::Finished(_)), "{ran:?}");
    }
}

/// Runs the jobs due now, such as the `dkim-publish` job a Domain becoming
/// Verified queues, and the Check that follows it.
async fn run_due_jobs(db: &PgPool, stand_ins: &StandIns) {
    let kinds = jobs::every_kind(&stand_ins.checks(), &stand_ins.storage());
    while let Some(ran) = jobs::run_next(db, &kinds).await.unwrap() {
        assert!(matches!(ran, jobs::Ran::Finished(_)), "{ran:?}");
    }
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
async fn sign_up_and_the_passkey_page_lead_to_the_records_page_for_members_only(db: PgPool) {
    let stand_ins = StandIns::default();
    let (app, session, id) = signed_up(&db, &stand_ins).await;

    let passkey = get_page(&app, "/sign-up/passkey", Some(&session)).await;
    let link = format!("/domains/{id}");
    assert!(
        shown(&passkey).contains(&format!("data-next=\"{link}\"")),
        "{}",
        passkey.text
    );
    assert!(shown(&passkey).contains(&format!("href=\"{link}\"")));
    let home = get_page(&app, "/", Some(&session)).await;
    assert!(
        shown(&home).contains(&format!("href=\"{link}\"")),
        "{}",
        home.text
    );
    let page = records_page(&app, id, &session).await;
    assert!(shown(&page).contains("Add this first"));
    assert!(shown(&page).contains("_posthouse.example.com"));
    assert!(shown(&page).contains(&format!("posthouse-verification={}", token(&db, id).await)));

    let someone_else = sign_up(&app, "ann@example.org", PASSWORD).await;
    let refused = get_page(&app, &link, Some(&someone_else)).await;
    assert_eq!(refused.status, StatusCode::NOT_FOUND);
    let refused = submit(&app, &format!("{link}/check"), &[], Some(&someone_else)).await;
    assert_eq!(refused.status, StatusCode::NOT_FOUND);
    let refused = submit(
        &app,
        &format!("{link}/check?section=records"),
        &[],
        Some(&someone_else),
    )
    .await;
    assert_eq!(refused.status, StatusCode::NOT_FOUND);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn each_record_shows_found_missing_or_what_is_wrong(db: PgPool) {
    let stand_ins = StandIns::default();
    let (app, session, id) = signed_up(&db, &stand_ins).await;
    let records = &stand_ins.records;
    records.txt("_posthouse.example.com", "posthouse-verification=0000");
    records.txt("example.com", "v=spf1 include:_spf.google.com ~all");
    records.txt("_spf.google.com", "v=spf1 ip4:192.0.2.0/24 ~all");
    records.mx("example.com", 1, "aspmx.l.google.com");

    let page = records_page(&app, id, &session).await;

    assert_eq!(card(&page, "ownership"), "wrong");
    assert!(
        shown(&page).contains("posthouse-verification=0000"),
        "{}",
        page.text
    );
    assert!(shown(&page).contains("That isn't this domain's code"));
    assert_eq!(card(&page, "spf"), "wrong");
    assert!(shown(&page).contains("doesn't include _spf.posthousemail.net"));
    // Its own record, with ours added, to replace it.
    assert!(
        shown(&page).contains("v=spf1 include:_spf.google.com include:_spf.posthousemail.net ~all")
    );
    assert_eq!(card(&page, "dmarc"), "missing");
    assert!(shown(&page).contains("v=DMARC1; p=none"));
    assert_eq!(card(&page, "mx"), "wrong");
    assert!(shown(&page).contains("1 aspmx.l.google.com"));
    assert_eq!(card(&page, "dkim"), "waiting");
    assert!(shown(&page).contains("Available once the domain is verified"));
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_subdomain_s_dmarc_shows_as_inherited(db: PgPool) {
    let stand_ins = StandIns::default();
    stand_ins.records.zone(DOMAIN);
    stand_ins
        .records
        .txt("_dmarc.example.com", "v=DMARC1; p=quarantine");
    let app = app_checked(db.clone(), &stand_ins);
    let session = sign_up(&app, "joel@mail.example.com", PASSWORD).await;
    let id = domain_id(&db, "mail.example.com").await;

    let page = records_page(&app, id, &session).await;

    assert_eq!(card(&page, "dmarc"), "right", "{}", page.text);
    assert!(shown(&page).contains("Inherited from example.com"));
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn the_ownership_card_waits_for_the_blocklist_then_says_proven(db: PgPool) {
    let stand_ins = StandIns::default();
    stand_ins.fail(DOMAIN);
    let (app, session, id) = signed_up(&db, &stand_ins).await;
    let token = token(&db, id).await;
    stand_ins.records.txt(
        "_posthouse.example.com",
        &format!("posthouse-verification={token}"),
    );

    check_now(&app, id, &session).await;
    let page = records_page(&app, id, &session).await;
    assert_eq!(stage(&db, id).await, "unverified");
    assert_eq!(card(&page, "ownership"), "right");
    assert!(shown(&page).contains("waiting for Spamhaus's blocklist"));
    // It is still re-checked, though every record but those to come later
    // is found.
    assert!(page.text.contains("data-recheck"));

    // The next Check looks the blocklist up again, and finds it clean.
    stand_ins.clear(DOMAIN);
    allow_another_check(&db, id).await;
    check_now(&app, id, &session).await;
    assert_eq!(stage(&db, id).await, "verified");
    let page = records_page(&app, id, &session).await;
    assert!(shown(&page).contains("Proven."));
    assert!(!shown(&page).contains("Add this first"));
}

/// It says how its mail stands, at any stage, and not what was found.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_review_shows_on_the_records_page_without_what_was_found(db: PgPool) {
    const IN_REVIEW: &str = "We're looking at example.com. It can't send mail until that's done, \
                             and mail that's waiting to go is held until then.";
    const REFUSED: &str = "example.com can't send mail with Posthouse.";
    let stand_ins = StandIns::default();
    let (app, session, id) = signed_up(&db, &stand_ins).await;
    let page = records_page(&app, id, &session).await;
    assert!(!shown(&page).contains("postmaster@"), "{}", page.text);
    let review = reviews::open(&db, Reason::NewDomain).await;

    // An open Review, one decided against, and a cleared one.
    for (state, says) in [
        ("open", Some(IN_REVIEW)),
        ("against", Some(REFUSED)),
        ("cleared", None),
    ] {
        match state {
            "against" => reviews::decide_against(&db, review).await,
            "cleared" => reviews::clear(&db, review).await,
            _ => {}
        }
        for stage in ["unverified", "verified", "sending_ready", "receiving"] {
            set(&db, id, &format!("stage = '{stage}'")).await;
            let page = records_page(&app, id, &session).await;
            let text = shown(&page);
            for words in [IN_REVIEW, REFUSED] {
                assert_eq!(
                    text.contains(words),
                    says == Some(words),
                    "{state} {stage}: {text}"
                );
            }
            assert_eq!(
                text.contains("mailto:postmaster@posthouse.email"),
                says.is_some()
            );
            assert!(!text.contains("registered"), "{text}");
            if says.is_some() {
                assert!(
                    !text.contains("Posthouse can send mail as"),
                    "{stage}: {text}"
                );
                assert!(!text.contains("Everything is in place"), "{stage}: {text}");
            }
        }
    }
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_drop_shows_on_the_records_page_and_the_home_page(db: PgPool) {
    let stand_ins = StandIns::default();
    let (app, session, id) = signed_up(&db, &stand_ins).await;
    add_every_record(&db, &stand_ins, DOMAIN, id).await;
    records_page(&app, id, &session).await;
    assert_eq!(stage(&db, id).await, "verified");
    run_due_jobs(&db, &stand_ins).await;
    assert_eq!(stage(&db, id).await, "receiving");

    // Every record goes, the Ownership record too.
    for (name, kind) in [
        ("_posthouse.example.com", Kind::Txt),
        ("example.com", Kind::Txt),
        ("example.com", Kind::Mx),
    ] {
        stand_ins.records.remove(name, kind);
    }
    run_check_job(&db, &stand_ins).await;
    run_check_job(&db, &stand_ins).await;
    assert_eq!(stage(&db, id).await, "receiving");
    run_check_job(&db, &stand_ins).await;
    assert_eq!(stage(&db, id).await, "verified");

    let page = records_page(&app, id, &session).await;
    assert!(
        shown(&page).contains("dropped back from Receiving to Verified"),
        "{}",
        page.text
    );
    let home = get_page(&app, "/", Some(&session)).await;
    assert!(shown(&home).contains("Dropped back from Receiving"));
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn the_page_says_when_the_domain_is_gone(db: PgPool) {
    let stand_ins = StandIns::default();
    let (app, session, id) = signed_up(&db, &stand_ins).await;
    add_every_record(&db, &stand_ins, DOMAIN, id).await;
    records_page(&app, id, &session).await;

    stand_ins.records.gone(DOMAIN);
    for _ in 0..3 {
        run_check_job(&db, &stand_ins).await;
    }
    assert_eq!(stage(&db, id).await, "verified");
    let page = records_page(&app, id, &session).await;
    assert!(
        shown(&page).contains("doesn't seem to exist in DNS"),
        "{}",
        page.text
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn once_another_workspace_verifies_the_name_the_page_says_so(db: PgPool) {
    let stand_ins = StandIns::default();
    stand_ins.records.zone(DOMAIN);
    let app = app_checked(db.clone(), &stand_ins);
    let first = sign_up(&app, "joel@example.com", PASSWORD).await;
    let second = sign_up(&app, "ann@example.com", PASSWORD).await;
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
    records_page(&app, theirs, &first).await;
    assert_eq!(stage(&db, theirs).await, "verified");

    let page = records_page(&app, ours, &second).await;
    assert!(shown(&page).contains("This domain has been verified by another Workspace"));
    assert!(!shown(&page).contains("data-records"));
    let home = get_page(&app, "/", Some(&second)).await;
    assert!(shown(&home).contains("verified by another Workspace"));
    // A page left open reloads to show it.
    let section = submit(
        &app,
        &format!("/domains/{ours}/check?section=records"),
        &[],
        Some(&second),
    )
    .await;
    assert!(section.text.contains("data-reload"), "{}", section.text);
    let never_checked: bool =
        sqlx::query_scalar("SELECT checked_at IS NULL FROM domains WHERE id = $1")
            .bind(ours)
            .fetch_one(&db)
            .await
            .unwrap();
    assert!(never_checked);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_result_under_a_minute_old_is_reused_and_check_now_waits_ten_seconds(db: PgPool) {
    let stand_ins = StandIns::default();
    let (app, session, id) = signed_up(&db, &stand_ins).await;
    let page = records_page(&app, id, &session).await;
    assert_eq!(card(&page, "dmarc"), "missing");

    stand_ins
        .records
        .txt("_dmarc.example.com", "v=DMARC1; p=none");
    let page = records_page(&app, id, &session).await;
    assert_eq!(card(&page, "dmarc"), "missing");

    // Check now ignores the minute, but not the 10 seconds since the last
    // Check began, and says so.
    let pressed = submit(&app, &format!("/domains/{id}/check"), &[], Some(&session)).await;
    assert_eq!(pressed.status, StatusCode::SEE_OTHER);
    let back = pressed.location().to_owned();
    assert_eq!(back, format!("/domains/{id}?checked=recently#check-now"));
    let page = get_page(&app, back.trim_end_matches("#check-now"), Some(&session)).await;
    assert_eq!(card(&page, "dmarc"), "missing");
    assert!(
        shown(&page).contains("That was too soon to check again"),
        "{}",
        page.text
    );
    let page = records_page(&app, id, &session).await;
    assert!(!shown(&page).contains("That was too soon to check again"));

    set(&db, id, "check_claimed_at = now() - interval '11 seconds'").await;
    let section = submit(
        &app,
        &format!("/domains/{id}/check?section=records"),
        &[],
        Some(&session),
    )
    .await;
    assert_eq!(section.status, StatusCode::OK);
    assert!(
        section.text.starts_with("<section class=\"records\""),
        "{}",
        section.text
    );
    assert_eq!(card(&section, "dmarc"), "right");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_stage_change_from_the_website_is_audited_as_its_session(db: PgPool) {
    let stand_ins = StandIns::default();
    let (app, session, id) = signed_up(&db, &stand_ins).await;
    let changes = || async {
        sqlx::query_scalar::<_, Value>(
            "SELECT jsonb_build_object('actor', actor, 'after', after) FROM audit_entries
             WHERE table_name = 'domains' AND action = 'update' ORDER BY at, id",
        )
        .fetch_all(&db)
        .await
        .unwrap()
    };
    records_page(&app, id, &session).await;
    assert_eq!(changes().await, Vec::<Value>::new());

    add_every_record(&db, &stand_ins, DOMAIN, id).await;
    allow_another_check(&db, id).await;
    check_now(&app, id, &session).await;
    let changes = changes().await;
    assert_eq!(changes.len(), 1, "{changes:?}");
    // Verified: Sending-ready waits for the DKIM keys this queues.
    assert_eq!(
        changes[0]["after"],
        serde_json::json!({ "stage": "verified" })
    );
    assert!(
        changes[0]["actor"]
            .as_str()
            .unwrap()
            .contains("web-session:"),
        "{changes:?}"
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn only_background_checks_drop_a_domain(db: PgPool) {
    let stand_ins = StandIns::default();
    let (app, session, id) = signed_up(&db, &stand_ins).await;
    add_every_record(&db, &stand_ins, DOMAIN, id).await;
    records_page(&app, id, &session).await;
    assert_eq!(stage(&db, id).await, "verified");
    run_due_jobs(&db, &stand_ins).await;
    assert_eq!(stage(&db, id).await, "receiving");

    // A page left open re-checks often: its Checks see the record gone,
    // but don't count toward a drop.
    stand_ins.records.remove("example.com", Kind::Mx);
    for _ in 0..4 {
        allow_another_check(&db, id).await;
        let page = check_now(&app, id, &session).await;
        assert_eq!(page.status, StatusCode::SEE_OTHER);
    }
    let page = records_page(&app, id, &session).await;
    assert_eq!(card(&page, "mx"), "missing");
    assert_eq!(stage(&db, id).await, "receiving");

    // The nameservers going silent doesn't start the 7 days either.
    stand_ins.records.silence(true);
    allow_another_check(&db, id).await;
    check_now(&app, id, &session).await;
    let started: bool =
        sqlx::query_scalar("SELECT unreachable_since IS NOT NULL FROM domains WHERE id = $1")
            .bind(id)
            .fetch_one(&db)
            .await
            .unwrap();
    assert!(!started);
    stand_ins.records.silence(false);

    for _ in 0..3 {
        run_check_job(&db, &stand_ins).await;
    }
    assert_eq!(stage(&db, id).await, "sending_ready");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn dkim_waits_without_saying_to_verify_a_verified_domain(db: PgPool) {
    let stand_ins = StandIns::default();
    let (app, session, id) = signed_up(&db, &stand_ins).await;
    add_every_record(&db, &stand_ins, DOMAIN, id).await;
    let page = shown(&records_page(&app, id, &session).await);
    assert!(
        !page.contains("Available once the domain is verified"),
        "{page}"
    );
    assert!(page.contains("Being prepared"), "{page}");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn copy_buttons_name_their_record_for_screen_readers(db: PgPool) {
    let stand_ins = StandIns::default();
    let (app, session, id) = signed_up(&db, &stand_ins).await;
    let page = shown(&records_page(&app, id, &session).await);
    assert!(
        page.contains("Copy<span class=\"visually-hidden\"> the Ownership record's value"),
        "{page}"
    );
    assert!(
        page.contains("Copy<span class=\"visually-hidden\"> the SPF record's value"),
        "{page}"
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_stage_change_from_the_website_brings_the_next_background_check_forward(db: PgPool) {
    let stand_ins = StandIns::default();
    let (app, session, id) = signed_up(&db, &stand_ins).await;
    // Long unchanged, so its background Checks are daily.
    set(&db, id, "stage_changed_at = now() - interval '8 days'").await;
    run_check_job(&db, &stand_ins).await;
    assert_eq!(next_check_in_minutes(&db, id).await, Some(24 * 60));

    add_every_record(&db, &stand_ins, DOMAIN, id).await;
    allow_another_check(&db, id).await;
    check_now(&app, id, &session).await;
    assert_eq!(stage(&db, id).await, "verified");
    assert_eq!(next_check_in_minutes(&db, id).await, Some(60));
}

/// The states a card shows for each of its records, such as DKIM's two
/// CNAMEs: right, missing, wrong, unknown or waiting.
fn entry_states(page: &Page, key: &str) -> Vec<String> {
    let marker = format!("aria-labelledby=\"{key}-title\"");
    let at = page.text.find(&marker).expect("the card");
    let card = &page.text[at..];
    let card = &card[..card.find("</article>").expect("the card's end")];
    card.split("data-entry-state=\"")
        .skip(1)
        .map(|rest| rest.split('"').next().unwrap().to_owned())
        .collect()
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn each_dkim_cname_shows_found_missing_or_what_is_wrong(db: PgPool) {
    let stand_ins = StandIns::default();
    let (app, session, id) = signed_up(&db, &stand_ins).await;
    add_every_record(&db, &stand_ins, DOMAIN, id).await;
    // Until the keys exist, the values wait.
    let page = records_page(&app, id, &session).await;
    assert_eq!(card(&page, "dkim"), "waiting");
    assert!(!shown(&page).contains(".dkim.posthousemail.net"));

    // `ph1` right, `ph2` pointing elsewhere.
    run_due_jobs(&db, &stand_ins).await;
    stand_ins
        .records
        .remove("ph2._domainkey.example.com", Kind::Cname);
    stand_ins
        .records
        .cname("ph2._domainkey.example.com", "selector2.example.net");
    allow_another_check(&db, id).await;
    let page = records_page(&app, id, &session).await;
    let text = shown(&page);
    assert_eq!(entry_states(&page, "dkim"), ["right", "wrong"]);
    assert_eq!(card(&page, "dkim"), "wrong");
    for selector in ["ph1", "ph2"] {
        assert!(
            text.contains(&format!("{selector}._domainkey.example.com")),
            "{text}"
        );
        assert!(
            text.contains(&format!("{selector}.{id}.dkim.posthousemail.net")),
            "{text}"
        );
    }
    assert!(
        text.contains("<li><code>selector2.example.net</code></li>"),
        "{text}"
    );
    assert!(
        text.contains(
            "The ph2 record points somewhere else. Change it to point at its value below"
        ),
        "{text}"
    );

    // `ph2` gone.
    stand_ins
        .records
        .remove("ph2._domainkey.example.com", Kind::Cname);
    allow_another_check(&db, id).await;
    let page = records_page(&app, id, &session).await;
    assert_eq!(entry_states(&page, "dkim"), ["right", "missing"]);
    assert_eq!(card(&page, "dkim"), "missing");

    // Both right.
    stand_ins.records.dkim_cnames(DOMAIN, id);
    allow_another_check(&db, id).await;
    let page = records_page(&app, id, &session).await;
    assert_eq!(entry_states(&page, "dkim"), ["right", "right"]);
    assert_eq!(card(&page, "dkim"), "right");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn dkim_cnames_say_checking_until_their_first_check(db: PgPool) {
    let stand_ins = StandIns::default();
    let (app, session, id) = signed_up(&db, &stand_ins).await;
    add_every_record(&db, &stand_ins, DOMAIN, id).await;
    records_page(&app, id, &session).await;
    run_due_jobs(&db, &stand_ins).await;
    // The latest result from before the keys were published, as when the
    // page loads between the keys' job and the Check it brings forward.
    set(&db, id, "last_check = last_check - 'dkim_checked'").await;

    let page = records_page(&app, id, &session).await;

    assert_eq!(entry_states(&page, "dkim"), ["waiting", "waiting"]);
    assert_eq!(card(&page, "dkim"), "waiting");
    let text = shown(&page);
    let dkim = &text[text.find("dkim-title").unwrap()..];
    assert!(dkim.contains("Checking"), "{dkim}");
    assert!(!dkim[..dkim.find("</article>").unwrap()].contains("Couldn't check"));
}
