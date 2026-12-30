//! Posthouse's own mail at `posthouse.email`, which an operator's command
//! adds to a User who is here already (infra/dns/README.md).

mod common;

use axum::Router;
use axum::http::StatusCode;
use common::checks::{StandIns, run_check};
use common::web::{get_page, sign_up, submit};
use common::*;
use posthouse_server::audit::Actor;
use posthouse_server::checks::records::Stage;
use posthouse_server::daily_limit::DailyLimits;
use posthouse_server::db::MIGRATOR;
use posthouse_server::own_domain::{self, Added, DnsEntry, Refused};
use posthouse_server::{cleanup, deliver, sending};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

const OWN: &str = "posthouse.email";
const OWN_ADDRESS: &str = "joel@posthouse.email";
const OWN_NAME: &str = "Joel at Posthouse";
/// Where Joel signed up, as any customer does.
const SIGN_IN: &str = "joel@example.com";

/// The app, and Joel's Website session.
struct Joel {
    app: Router,
    session: String,
}

/// Signs Joel up at example.com, which becomes Verified.
async fn joel(db: &PgPool, stand_ins: &StandIns) -> Joel {
    let app = app_checked(db.clone(), stand_ins);
    let session = sign_up(&app, SIGN_IN, PASSWORD).await;
    set_stage(db, "example.com", "verified").await;
    Joel { app, session }
}

async fn set_stage(db: &PgPool, domain: &str, stage: &str) {
    sqlx::query("UPDATE domains SET stage = $2 WHERE name = $1")
        .bind(domain)
        .bind(stage)
        .execute(&mut setup(db).await)
        .await
        .unwrap();
}

async fn add(db: &PgPool, stand_ins: &StandIns) -> Result<Added, Refused> {
    own_domain::add(
        db,
        &stand_ins.checks(),
        OWN_ADDRESS,
        SIGN_IN,
        OWN_NAME,
        "our own mail",
    )
    .await
}

async fn sign_in(app: &Router) -> Response {
    post(
        app,
        "/v1/auth/password",
        json!({ "sign_in_address": SIGN_IN, "password": PASSWORD, "device": device() }),
    )
    .await
}

/// What `/v1/me` says to Joel, on a new Device.
async fn me(app: &Router) -> Value {
    let signed_in = sign_in(app).await;
    assert_eq!(signed_in.status, StatusCode::OK, "{}", signed_in.body);
    let token = signed_in.body["access_token"].as_str().unwrap();
    get_signed_in(app, "/v1/me", token).await.body
}

/// The primary Address of each Mailbox `/v1/me` lists, oldest first.
fn addresses(me: &Value) -> Vec<&str> {
    let mailboxes = me["mailboxes"].as_array().unwrap().iter();
    mailboxes
        .map(|mailbox| mailbox["primary_address"].as_str().unwrap())
        .collect()
}

/// How many rows there are of all the command can make, with every audit
/// entry and job.
async fn rows(db: &PgPool) -> Vec<i64> {
    sqlx::query_scalar(
        "SELECT ARRAY[(SELECT count(*) FROM workspaces), (SELECT count(*) FROM domains),
                      (SELECT count(*) FROM mailboxes), (SELECT count(*) FROM addresses),
                      (SELECT count(*) FROM users), (SELECT count(*) FROM workspace_members),
                      (SELECT count(*) FROM mailbox_access), (SELECT count(*) FROM labels),
                      (SELECT count(*) FROM jobs), (SELECT count(*) FROM audit_entries)]",
    )
    .fetch_one(db)
    .await
    .unwrap()
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_user_opens_our_own_mailbox_and_their_first_with_one_sign_in(db: PgPool) {
    let stand_ins = StandIns::default();
    let Joel { app, .. } = joel(&db, &stand_ins).await;

    // Typed as people type.
    own_domain::add(
        &db,
        &stand_ins.checks(),
        "Joel@Posthouse.Email",
        " Joel@Example.com",
        " Joel  at Posthouse",
        "our own mail",
    )
    .await
    .unwrap();

    let me = me(&app).await;
    assert_eq!(addresses(&me), [SIGN_IN, OWN_ADDRESS]);
    assert_eq!(me["mailboxes"][0]["name"], web::NAME);
    assert_eq!(me["mailboxes"][1]["name"], OWN_NAME);
    assert_eq!(me["workspaces"][0]["name"], "example.com");
    assert_eq!(me["workspaces"][1]["name"], OWN);
    assert_eq!(
        me["mailboxes"][1]["workspace_id"],
        me["workspaces"][1]["id"]
    );
    // The User is the same one, and still signs in as they did.
    let users: Vec<String> = sqlx::query_scalar("SELECT sign_in_address FROM users")
        .fetch_all(&db)
        .await
        .unwrap();
    assert_eq!(users, [SIGN_IN]);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn every_change_is_the_operators_with_their_reason(db: PgPool) {
    let stand_ins = StandIns::default();
    joel(&db, &stand_ins).await;

    add(&db, &stand_ins).await.unwrap();

    let changed: Vec<String> = sqlx::query_scalar(
        "SELECT table_name FROM audit_entries
         WHERE actor = 'operator: our own mail' AND action = 'create' ORDER BY table_name",
    )
    .fetch_all(&db)
    .await
    .unwrap();
    assert_eq!(
        changed,
        [
            "addresses",
            "domains",
            "mailbox_access",
            "mailboxes",
            "workspace_members",
            "workspaces"
        ]
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn what_it_says_has_the_dns_entry_and_the_14_day_limit(db: PgPool) {
    let stand_ins = StandIns::default();
    joel(&db, &stand_ins).await;

    let added = add(&db, &stand_ins).await.unwrap();

    let (id, token): (Uuid, String) =
        sqlx::query_as("SELECT id, ownership_token FROM domains WHERE name = $1")
            .bind(OWN)
            .fetch_one(&db)
            .await
            .unwrap();
    // As it goes into the addresses file, beside what is there.
    let file: Value =
        serde_json::from_str(&format!("{{ \"ipv4\": \"192.0.2.1\",\n{} }}", added.dns)).unwrap();
    assert_eq!(
        file[OWN],
        json!({ "domain_id": id, "ownership_token": token })
    );
    let said = added.to_string();
    assert!(said.contains(&added.dns.to_string()), "{said}");
    assert!(said.contains("within 14 days"), "{said}");
    // So that a name with a space, and no quotes round it, is noticed.
    assert!(said.contains("\"Joel at Posthouse\""), "{said}");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn running_it_again_changes_nothing_and_says_the_domains_stage(db: PgPool) {
    let stand_ins = StandIns::default();
    joel(&db, &stand_ins).await;
    let first = add(&db, &stand_ins).await.unwrap();

    for (stored, stage) in [
        ("unverified", Stage::Unverified),
        ("verified", Stage::Verified),
        ("receiving", Stage::Receiving),
    ] {
        set_stage(&db, OWN, stored).await;
        let before = rows(&db).await;

        let refused = add(&db, &stand_ins).await.unwrap_err();

        let said = refused.to_string();
        assert!(said.contains(&format!("is {}", stage.name())), "{said}");
        // For when what the first run said is lost.
        assert!(said.contains(&first.dns.to_string()), "{said}");
        assert_eq!(rows(&db).await, before);
    }
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn two_at_once_add_it_once(db: PgPool) {
    let stand_ins = StandIns::default();
    joel(&db, &stand_ins).await;

    let (one, other) = tokio::join!(add(&db, &stand_ins), add(&db, &stand_ins));

    assert_ne!(one.is_ok(), other.is_ok(), "{one:?} {other:?}");
    let domains: i64 = sqlx::query_scalar("SELECT count(*) FROM domains WHERE name = $1")
        .bind(OWN)
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(domains, 1);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_bad_address_or_user_is_refused_and_changes_nothing(db: PgPool) {
    let stand_ins = StandIns::default();
    let Joel { app, .. } = joel(&db, &stand_ins).await;
    // Someone whose Domain was never proven, so who may not be who they say.
    sign_up(&app, "stranger@example.org", PASSWORD).await;
    let before = rows(&db).await;

    for (name, message) in [
        ("", "Enter a name"),
        ("joel@posthouse.email", "Leave the @"),
    ] {
        let checks = stand_ins.checks();
        let refused = own_domain::add(&db, &checks, OWN_ADDRESS, SIGN_IN, name, "why").await;
        let said = refused.unwrap_err().to_string();
        assert!(said.contains(message), "{name}: {said}");
        assert_eq!(rows(&db).await, before, "{name}");
    }
    for (address, sign_in_address, message) in [
        ("joel", SIGN_IN, "Enter the whole address"),
        ("joel+news@posthouse.email", SIGN_IN, "without the +"),
        (".joel@posthouse.email", SIGN_IN, "start or end with a dot"),
        // It sends and receives no mail of its own.
        ("joel@posthousemail.net", SIGN_IN, "Only an address at"),
        ("joel@mail.posthouse.email", SIGN_IN, "Only an address at"),
        ("joel@example.net", SIGN_IN, "Only an address at"),
        (OWN_ADDRESS, "nobody@example.com", "no User has that"),
        (OWN_ADDRESS, "stranger@example.org", "past Unverified"),
    ] {
        let checks = stand_ins.checks();
        let refused =
            own_domain::add(&db, &checks, address, sign_in_address, OWN_NAME, "why").await;

        let said = refused.unwrap_err().to_string();
        assert!(
            said.contains(message),
            "{address} {sign_in_address}: {said}"
        );
        assert_eq!(rows(&db).await, before, "{address} {sign_in_address}");
    }
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_blocklisted_domain_is_refused_and_a_failed_lookup_is_tried_again(db: PgPool) {
    let stand_ins = StandIns::default();
    joel(&db, &stand_ins).await;
    let before = rows(&db).await;
    stand_ins.list(OWN, [127, 0, 1, 2]);

    let refused = add(&db, &stand_ins).await.unwrap_err();

    assert!(refused.to_string().contains("blocklist"), "{refused}");
    assert_eq!(rows(&db).await, before);

    stand_ins.fail(OWN);
    add(&db, &stand_ins).await.unwrap();
    let retries: i64 = sqlx::query_scalar("SELECT count(*) FROM jobs WHERE kind = 'dbl-lookup'")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(retries, 1);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn unverified_after_14_days_only_its_own_workspace_is_deleted(db: PgPool) {
    let stand_ins = StandIns::default();
    let Joel { app, session } = joel(&db, &stand_ins).await;
    let first = add(&db, &stand_ins).await.unwrap();
    sqlx::query("UPDATE workspaces SET created_at = now() - interval '15 days'")
        .execute(&mut setup(&db).await)
        .await
        .unwrap();

    cleanup::run(&db).await.unwrap();

    assert_eq!(addresses(&me(&app).await), [SIGN_IN]);
    // They stay signed in.
    let home = get_page(&app, "/", Some(&session)).await;
    assert_eq!(home.status, StatusCode::OK);
    assert!(!home.text.contains(OWN_ADDRESS), "{}", home.text);
    // It can be added again, with another code for DNS.
    let again = add(&db, &stand_ins).await.unwrap();
    assert_ne!(again.dns, first.dns);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_sign_up_with_the_users_address_doesnt_replace_them(db: PgPool) {
    let stand_ins = StandIns::default();
    let Joel { app, .. } = joel(&db, &stand_ins).await;
    add(&db, &stand_ins).await.unwrap();

    let page = submit(
        &app,
        "/sign-up",
        &[
            ("name", web::NAME),
            ("address", SIGN_IN),
            ("password", "another long passphrase"),
        ],
        None,
    )
    .await;

    assert_eq!(page.status, StatusCode::CONFLICT, "{}", page.text);
    assert_eq!(addresses(&me(&app).await), [SIGN_IN, OWN_ADDRESS]);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn the_website_shows_a_user_the_domains_of_both_workspaces(db: PgPool) {
    let stand_ins = StandIns::default();
    let Joel { app, session } = joel(&db, &stand_ins).await;
    let stranger = sign_up(&app, "stranger@example.org", PASSWORD).await;
    let own = add(&db, &stand_ins).await.unwrap().dns;
    let first: Uuid = sqlx::query_scalar("SELECT id FROM domains WHERE name = 'example.com'")
        .fetch_one(&db)
        .await
        .unwrap();

    let home = get_page(&app, "/", Some(&session)).await;

    assert!(home.text.contains("Your Workspaces"), "{}", home.text);
    for (id, name) in [(first, "example.com"), (own.domain_id, OWN)] {
        let path = format!("/domains/{id}");
        assert!(
            home.text.contains(&format!("{path}\">{name}</a>")),
            "{}",
            home.text
        );
        let records = get_page(&app, &path, Some(&session)).await;
        assert_eq!(records.status, StatusCode::OK, "{name}");
        assert!(records.text.contains(&format!("_dmarc.{name}")), "{name}");
        let theirs = get_page(&app, &path, Some(&stranger)).await;
        assert_eq!(theirs.status, StatusCode::NOT_FOUND, "{name}");
    }
    // The page to publish from by hand, with the code the command gave.
    let records = get_page(&app, &format!("/domains/{}", own.domain_id), Some(&session)).await;
    assert!(records.text.contains(&own.ownership_token));
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_running_app_is_told_of_the_new_mailbox(db: PgPool) {
    let stand_ins = StandIns::default();
    joel(&db, &stand_ins).await;
    let server = live::server(&db).await;
    let token = live::sign_in(&server, SIGN_IN).await;
    let mut socket = live::connect(&server, &token).await;

    add(&db, &stand_ins).await.unwrap();

    assert_eq!(live::next_nudge(&mut socket).await, json!({ "type": "me" }));
    let me = get_signed_in(&server.app, "/v1/me", &token).await.body;
    assert_eq!(addresses(&me), [SIGN_IN, OWN_ADDRESS]);
}

/// Publishes every record at once, as `infra/dns/dnsconfig.js` does.
fn publish(stand_ins: &StandIns, dns: &DnsEntry) {
    let records = &stand_ins.records;
    records.zone(OWN);
    records.txt(
        "_posthouse.posthouse.email",
        &format!("posthouse-verification={}", dns.ownership_token),
    );
    records.txt(OWN, "v=spf1 include:_spf.posthousemail.net -all");
    records.dkim_cnames(OWN, dns.domain_id);
    records.txt(
        "_dmarc.posthouse.email",
        "v=DMARC1; p=none; rua=mailto:postmaster@posthouse.email",
    );
    records.mx(OWN, 10, "mx1.posthousemail.net");
    records.mx(OWN, 20, "mx2.posthousemail.net");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn with_every_record_published_at_once_it_climbs_to_receiving(db: PgPool) {
    let stand_ins = StandIns::default();
    let Joel { app, .. } = joel(&db, &stand_ins).await;
    let dns = add(&db, &stand_ins).await.unwrap().dns;
    publish(&stand_ins, &dns);

    // The first Check finds the Ownership record, and once the DKIM keys that
    // brings are published, another finds the rest.
    run_check(&db, &stand_ins, dns.domain_id).await;

    let stages: Vec<String> = sqlx::query_scalar(
        "SELECT after ->> 'stage' FROM audit_entries
         WHERE table_name = 'domains' AND row_id = $1::text AND after ? 'stage' ORDER BY at, id",
    )
    .bind(dns.domain_id)
    .fetch_all(&db)
    .await
    .unwrap();
    assert_eq!(stages, ["unverified", "verified", "receiving"]);

    // Its Required addresses reach the new Mailbox, not the User's first.
    let mailbox = me(&app).await["mailboxes"][1]["id"].clone();
    let delivering: Vec<(String, Uuid)> = sqlx::query_as(
        "SELECT a.local_part, a.mailbox_id FROM addresses a
         WHERE a.domain_id = $1 ORDER BY a.local_part",
    )
    .bind(dns.domain_id)
    .fetch_all(&db)
    .await
    .unwrap();
    let names: Vec<&str> = delivering.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(names, ["abuse", "joel", "postmaster"]);
    assert!(delivering.iter().all(|(_, id)| json!(id) == mailbox));
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn it_cant_send_until_its_own_workspace_is_allowed(db: PgPool) {
    let stand_ins = StandIns::default();
    joel(&db, &stand_ins).await;
    add(&db, &stand_ins).await.unwrap();
    set_stage(&db, OWN, "sending_ready").await;
    let allow = async |domain: &str| {
        let workspace = sending::find_workspace(&mut db.acquire().await.unwrap(), domain)
            .await
            .unwrap()
            .unwrap();
        sending::allow(&db, workspace, "tests").await.unwrap();
    };
    let send = async || {
        deliver::send(
            &db,
            &stand_ins.storage(),
            DailyLimits::LOCAL,
            &Actor::Operator("tests".into()),
            OWN_ADDRESS,
            b"From: joel@posthouse.email\r\nTo: ann@example.org\r\n\r\nHello\r\n".to_vec(),
        )
        .await
    };
    // Allowing the User's other Workspace says nothing of this one.
    allow("example.com").await;

    assert!(matches!(send().await, Err(deliver::Refused::NotAllowed)));

    allow(OWN).await;
    send().await.unwrap();
}
