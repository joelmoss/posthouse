//! DKIM keys (docs/build-plan.md, step 6): made when a Domain becomes
//! Verified, kept encrypted under the master key, published through the
//! stand-in publisher, and removed when the Domain is deleted.

mod common;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use common::checks::StandIns;
use common::web::*;
use common::*;
use posthouse_server::db::MIGRATOR;
use posthouse_server::dkim;
use posthouse_server::jobs;
use rsa::pkcs8::{DecodePrivateKey, EncodePublicKey};
use sqlx::{Connection, PgPool};
use uuid::Uuid;

const DOMAIN: &str = "example.com";

async fn domain_id(db: &PgPool, name: &str) -> Uuid {
    sqlx::query_scalar("SELECT id FROM domains WHERE name = $1 ORDER BY created_at LIMIT 1")
        .bind(name)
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

/// A Domain signed up at `example.com`, with its nameserver.
async fn signed_up(db: &PgPool, stand_ins: &StandIns) -> Uuid {
    stand_ins.records.zone(DOMAIN);
    let app = app_checked(db.clone(), stand_ins);
    sign_up(&app, &format!("joel@{DOMAIN}"), PASSWORD).await;
    domain_id(db, DOMAIN).await
}

/// Adds the Domain's Ownership record.
async fn add_ownership_record(db: &PgPool, stand_ins: &StandIns, id: Uuid) {
    let token: String = sqlx::query_scalar("SELECT ownership_token FROM domains WHERE id = $1")
        .bind(id)
        .fetch_one(db)
        .await
        .unwrap();
    stand_ins.records.txt(
        &format!("_posthouse.{DOMAIN}"),
        &format!("posthouse-verification={token}"),
    );
}

/// Adds every record a Domain needs to become Receiving, DKIM's CNAMEs
/// included.
async fn add_every_record(db: &PgPool, stand_ins: &StandIns, id: Uuid) {
    add_ownership_record(db, stand_ins, id).await;
    let records = &stand_ins.records;
    records.txt(DOMAIN, "v=spf1 include:_spf.posthousemail.net ~all");
    records.txt(&format!("_dmarc.{DOMAIN}"), "v=DMARC1; p=none");
    records.mx(DOMAIN, 10, "mx1.posthousemail.net");
    records.mx(DOMAIN, 20, "mx2.posthousemail.net");
    records.dkim_cnames(DOMAIN, id);
}

/// Brings the Domain's background Check forward to now.
async fn check_now(db: &PgPool, id: Uuid) {
    sqlx::query("UPDATE jobs SET run_at = now() WHERE key = 'domain-check:' || $1")
        .bind(id)
        .execute(db)
        .await
        .unwrap();
}

/// Runs every due job, as the workers would, and says how each went.
async fn run_jobs(db: &PgPool, stand_ins: &StandIns) -> Vec<jobs::Ran> {
    let kinds = jobs::every_kind(&stand_ins.checks(), &stand_ins.storage());
    let mut ran = Vec::new();
    while let Some(outcome) = jobs::run_next(db, &kinds).await.unwrap() {
        ran.push(outcome);
    }
    ran
}

/// The Domain's keys: selector, public key, master key version.
async fn keys(db: &PgPool, id: Uuid) -> Vec<(String, String, i32)> {
    sqlx::query_as(
        "SELECT selector, public_key, master_key_version FROM dkim_keys
         WHERE domain_id = $1 ORDER BY selector",
    )
    .bind(id)
    .fetch_all(db)
    .await
    .unwrap()
}

/// Where the server publishes a selector's key.
fn published_at(selector: &str, id: Uuid) -> String {
    format!("{selector}.{id}.dkim.posthousemail.net")
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_domain_becoming_verified_gets_two_published_keys_and_is_checked_straight_away(
    db: PgPool,
) {
    let stand_ins = StandIns::default();
    let id = signed_up(&db, &stand_ins).await;
    add_every_record(&db, &stand_ins, id).await;

    // The Check that verifies it queues the keys, and they are made by
    // their own job, so the Check itself stops at Verified.
    check_now(&db, id).await;
    run_jobs(&db, &stand_ins).await;

    let keys = keys(&db, id).await;
    let selectors: Vec<&str> = keys.iter().map(|(s, _, _)| s.as_str()).collect();
    assert_eq!(selectors, ["ph1", "ph2"]);
    assert!(keys.iter().all(|(_, _, version)| *version == 1));
    assert_ne!(keys[0].1, keys[1].1, "two different keys");

    let master = stand_ins.master_key();
    for (selector, public_key, _) in &keys {
        // The private key decrypts under the master key, and is the other
        // half of the key published.
        let mut conn = db.acquire().await.unwrap();
        let key = dkim::private_key(&mut conn, &master, id, selector)
            .await
            .unwrap()
            .expect("a private key");
        assert_eq!(key.public_key, *public_key);
        let private = rsa::PrivateKey::from_pkcs8_der(&key.pkcs8).unwrap();
        let der = private.to_public_key().to_public_key_der().unwrap();
        assert_eq!(*public_key, STANDARD.encode(der.as_bytes()));
        assert_eq!(
            rsa::traits::PublicKeyParts::size(&private.to_public_key()),
            256
        );
        assert_eq!(
            stand_ins.publisher.value(&published_at(selector, id)),
            Some(format!("v=DKIM1; k=rsa; p={public_key}"))
        );
    }
    // Checked straight away: the job's follow-up Check found the CNAMEs,
    // and with every record right, the Domain is Receiving.
    assert_eq!(stage(&db, id).await, "receiving");
}

/// Brings every waiting job forward to now, as time passing would.
async fn wait_for_retries(db: &PgPool) {
    sqlx::query("UPDATE jobs SET run_at = now() WHERE dead_at IS NULL")
        .execute(db)
        .await
        .unwrap();
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_failed_publish_retries_and_leaves_one_published_pair(db: PgPool) {
    let stand_ins = StandIns::default();
    let id = signed_up(&db, &stand_ins).await;
    add_ownership_record(&db, &stand_ins, id).await;
    // `ph1` publishes, then `ph2` fails.
    stand_ins.publisher.fail_next(&published_at("ph2", id));

    check_now(&db, id).await;
    let ran = run_jobs(&db, &stand_ins).await;

    assert!(
        ran.iter()
            .any(|ran| matches!(ran, jobs::Ran::Failed { dead: false, .. })),
        "{ran:?}"
    );
    assert_eq!(stage(&db, id).await, "verified");
    // The failed try's keys rolled back.
    assert!(keys(&db, id).await.is_empty());

    wait_for_retries(&db).await;
    run_jobs(&db, &stand_ins).await;

    let keys = keys(&db, id).await;
    assert_eq!(keys.len(), 2);
    assert_eq!(
        stand_ins.publisher.names(),
        [published_at("ph1", id), published_at("ph2", id)]
    );
    // What is published is the pair kept, not the first try's `ph1`.
    for (selector, public_key, _) in &keys {
        assert_eq!(
            stand_ins.publisher.value(&published_at(selector, id)),
            Some(format!("v=DKIM1; k=rsa; p={public_key}"))
        );
    }
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_dead_publish_is_tried_again_a_day_later(db: PgPool) {
    let stand_ins = StandIns::default();
    let id = signed_up(&db, &stand_ins).await;
    add_ownership_record(&db, &stand_ins, id).await;
    stand_ins.publisher.fail_next(&published_at("ph1", id));
    check_now(&db, id).await;
    run_jobs(&db, &stand_ins).await;
    // On to its last try.
    sqlx::query(
        "UPDATE jobs SET attempts = $2 - 1, run_at = now() WHERE key = 'dkim-publish:' || $1",
    )
    .bind(id)
    .bind(jobs::MAX_ATTEMPTS)
    .execute(&db)
    .await
    .unwrap();
    stand_ins.publisher.fail_next(&published_at("ph1", id));

    let ran = run_jobs(&db, &stand_ins).await;

    assert!(
        ran.iter()
            .any(|ran| matches!(ran, jobs::Ran::Failed { dead: true, .. })),
        "{ran:?}"
    );
    let hours: Option<i64> = sqlx::query_scalar(
        "SELECT round(extract(epoch FROM run_at - now()) / 3600)::bigint FROM jobs
         WHERE key = 'dkim-publish:' || $1 AND dead_at IS NULL",
    )
    .bind(id)
    .fetch_optional(&db)
    .await
    .unwrap();
    assert_eq!(hours, Some(24));
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn deleting_a_domain_by_hand_queues_the_removal_of_its_keys(db: PgPool) {
    let stand_ins = StandIns::default();
    let id = signed_up(&db, &stand_ins).await;
    add_ownership_record(&db, &stand_ins, id).await;
    check_now(&db, id).await;
    run_jobs(&db, &stand_ins).await;
    assert_eq!(stand_ins.publisher.names().len(), 2);

    delete_by_hand(&db, id).await;

    let queued: Vec<String> = sqlx::query_scalar(
        "SELECT payload ->> 'name' FROM jobs WHERE kind = 'dkim-unpublish' ORDER BY 1",
    )
    .fetch_all(&db)
    .await
    .unwrap();
    assert_eq!(queued, [published_at("ph1", id), published_at("ph2", id)]);

    run_jobs(&db, &stand_ins).await;
    assert!(stand_ins.publisher.names().is_empty());
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_domain_already_receiving_gets_time_to_add_its_dkim_cnames(db: PgPool) {
    let stand_ins = StandIns::default();
    let id = signed_up(&db, &stand_ins).await;
    add_every_record(&db, &stand_ins, id).await;
    for selector in ["ph1", "ph2"] {
        stand_ins.records.remove(
            &format!("{selector}._domainkey.{DOMAIN}"),
            posthouse_server::checks::dns::Kind::Cname,
        );
    }
    // Receiving from before DKIM joined Sending-ready, with no keys: the
    // migration queues them, as here.
    let mut conn = setup(&db).await;
    sqlx::query("UPDATE domains SET stage = 'receiving', dbl_clean_at = now() WHERE id = $1")
        .bind(id)
        .execute(&mut conn)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO jobs (kind, payload, key)
         VALUES ('dkim-publish', jsonb_build_object('domain_id', $1::uuid), 'dkim-publish:' || $1)",
    )
    .bind(id)
    .execute(&mut conn)
    .await
    .unwrap();
    run_jobs(&db, &stand_ins).await;
    assert_eq!(keys(&db, id).await.len(), 2);

    // Its CNAMEs missing aren't a clear failure while the keys are new.
    for _ in 0..3 {
        check_now(&db, id).await;
        run_jobs(&db, &stand_ins).await;
    }
    assert_eq!(stage(&db, id).await, "receiving");

    // Two weeks on, they are.
    sqlx::query(
        "UPDATE dkim_keys SET created_at = now() - interval '15 days' WHERE domain_id = $1",
    )
    .bind(id)
    .execute(&mut conn)
    .await
    .unwrap();
    for _ in 0..3 {
        check_now(&db, id).await;
        run_jobs(&db, &stand_ins).await;
    }
    assert_eq!(stage(&db, id).await, "verified");
}

/// Deletes the Domain by hand, as an operator would in SQL: in one
/// transaction, since its Required addresses can only go with it.
async fn delete_by_hand(db: &PgPool, id: Uuid) {
    let mut conn = setup(db).await;
    let mut tx = conn.begin().await.unwrap();
    for statement in [
        "DELETE FROM addresses WHERE domain_id = $1",
        "DELETE FROM domain_reviews WHERE domain_id = $1",
        "DELETE FROM domains WHERE id = $1",
    ] {
        sqlx::query(statement)
            .bind(id)
            .execute(&mut *tx)
            .await
            .unwrap();
    }
    tx.commit().await.unwrap();
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_domain_deleted_after_a_partial_publish_has_its_records_removed(db: PgPool) {
    let stand_ins = StandIns::default();
    let id = signed_up(&db, &stand_ins).await;
    add_ownership_record(&db, &stand_ins, id).await;
    // `ph1` publishes, `ph2` fails, and the keys roll back.
    stand_ins.publisher.fail_next(&published_at("ph2", id));
    check_now(&db, id).await;
    run_jobs(&db, &stand_ins).await;
    assert_eq!(stand_ins.publisher.names(), [published_at("ph1", id)]);
    assert!(keys(&db, id).await.is_empty());

    delete_by_hand(&db, id).await;
    wait_for_retries(&db).await;
    run_jobs(&db, &stand_ins).await;

    assert!(stand_ins.publisher.names().is_empty());
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_dead_removal_is_tried_again_a_day_later(db: PgPool) {
    let stand_ins = StandIns::default();
    let id = signed_up(&db, &stand_ins).await;
    add_ownership_record(&db, &stand_ins, id).await;
    check_now(&db, id).await;
    run_jobs(&db, &stand_ins).await;
    delete_by_hand(&db, id).await;
    // On to its last try, which fails.
    sqlx::query(
        "UPDATE jobs SET attempts = $1 - 1 WHERE kind = 'dkim-unpublish' AND payload ->> 'name' = $2",
    )
    .bind(jobs::MAX_ATTEMPTS)
    .bind(published_at("ph1", id))
    .execute(&db)
    .await
    .unwrap();
    stand_ins.publisher.fail_next(&published_at("ph1", id));

    let ran = run_jobs(&db, &stand_ins).await;

    assert!(
        ran.iter()
            .any(|ran| matches!(ran, jobs::Ran::Failed { dead: true, .. })),
        "{ran:?}"
    );
    let hours: Option<i64> = sqlx::query_scalar(
        "SELECT round(extract(epoch FROM run_at - now()) / 3600)::bigint FROM jobs
         WHERE key = 'dkim-unpublish:' || $1 AND dead_at IS NULL",
    )
    .bind(published_at("ph1", id))
    .fetch_optional(&db)
    .await
    .unwrap();
    assert_eq!(hours, Some(24));
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn the_clean_up_queues_keys_for_a_verified_domain_left_without_them(db: PgPool) {
    let stand_ins = StandIns::default();
    let id = signed_up(&db, &stand_ins).await;
    // Verified with no `dkim-publish` job, as by a server from before them.
    sqlx::query("UPDATE domains SET stage = 'verified', dbl_clean_at = now() WHERE id = $1")
        .bind(id)
        .execute(&mut setup(&db).await)
        .await
        .unwrap();

    posthouse_server::cleanup::run(&db).await.unwrap();
    run_jobs(&db, &stand_ins).await;

    assert_eq!(keys(&db, id).await.len(), 2);
}
