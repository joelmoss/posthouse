//! The audit trail (docs/build-plan.md, step 5): what the triggers record,
//! who may touch the entries, the month partitions, and each place the
//! server names who is acting or records an event itself.

mod common;

use axum::http::StatusCode;
use common::passkey::answer_registration;
use common::web::{post_script, sign_up, submit};
use common::*;
use posthouse_server::audit::{self, Actor};
use posthouse_server::cleanup;
use posthouse_server::db::MIGRATOR;
use posthouse_server::web::session::{self, WebSession};
use serde_json::{Value, json};
use sqlx::{AssertSqlSafe, PgPool};
use std::collections::BTreeSet;
use uuid::Uuid;
use webauthn_authenticator_rs::softpasskey::SoftPasskey;

/// The tables with no audit trigger, and why. Any other table without one
/// fails `every_table_is_audited_or_exempt`.
const EXEMPT: &[(&str, &str)] = &[
    ("_sqlx_migrations", "sqlx's record of the migrations run"),
    ("audit_entries", "the trail itself"),
    (
        "heartbeats",
        "the server's own bookkeeping, rewritten every minute",
    ),
    (
        "histories",
        "the server's own bookkeeping, one row for each restore",
    ),
    ("auth_challenges", "short-lived: half of a passkey ceremony"),
    (
        "access_tokens",
        "short-lived: sign-in and sign-out are recorded instead",
    ),
    (
        "refresh_tokens",
        "short-lived: sign-in and sign-out are recorded instead",
    ),
    (
        "web_sessions",
        "short-lived: sign-in and sign-out are recorded instead",
    ),
    ("threads", "mail: the change log covers it"),
    ("labels", "mail: the change log covers it"),
    ("messages", "mail: the change log covers it"),
    ("message_labels", "mail: the change log covers it"),
    (
        "message_references",
        "mail: the Message-IDs a Message names",
    ),
    ("deletion_markers", "mail: they are the record of deletions"),
    (
        "uploads",
        "mail: which raw messages were lately stored, or stopped being named, for a day or so",
    ),
    (
        "raw_removals",
        "mail: which raw messages are being removed, until they are",
    ),
    (
        "action_results",
        "mail: what became of each Action, for 90 days",
    ),
    (
        "deliveries",
        "routine work changes it constantly; an operator's own action records itself \
         (docs/adr/0028)",
    ),
    (
        "daily_recipients",
        "routine work changes it with every message sent",
    ),
    ("delivery_reports", "mail: which reports a Delivery has had"),
    ("failed_recipients", "mail: which recipients a report names"),
    (
        "jobs",
        "routine work changes it constantly; an operator's own action records itself \
         (docs/adr/0028), and what a job changes is audited as it",
    ),
];

#[sqlx::test(migrator = "MIGRATOR")]
async fn every_table_is_audited_or_exempt(db: PgPool) {
    let tables: Vec<(String, bool)> = sqlx::query_as(
        "SELECT c.relname::text, EXISTS (
             SELECT 1 FROM pg_trigger t WHERE t.tgrelid = c.oid AND t.tgname = 'audit'
             AND t.tgfoid = 'audit_row'::regproc
         )
         FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
         WHERE n.nspname = 'public' AND c.relkind IN ('r', 'p') AND NOT c.relispartition",
    )
    .fetch_all(&db)
    .await
    .unwrap();
    let exempt: BTreeSet<&str> = EXEMPT.iter().map(|(table, _)| *table).collect();
    for (table, audited) in &tables {
        assert!(
            audited ^ exempt.contains(table.as_str()),
            "{table} needs an audit trigger, or a reason on the exempt list (and not both)"
        );
    }
    let all: BTreeSet<&str> = tables.iter().map(|(table, _)| table.as_str()).collect();
    for table in exempt {
        assert!(all.contains(table), "{table} is exempt but doesn't exist");
    }
}

/// The changes to rows of the table.
async fn entries(db: &PgPool, table: &str) -> Vec<Value> {
    sqlx::query_scalar(
        "SELECT to_jsonb(e) - 'id' - 'at' FROM audit_entries e
         WHERE table_name = $1 AND action IN ('create', 'update', 'delete')
         ORDER BY at, id",
    )
    .bind(table)
    .fetch_all(db)
    .await
    .unwrap()
}

async fn events(db: &PgPool, action: &str) -> Vec<Value> {
    sqlx::query_scalar(
        "SELECT to_jsonb(e) - 'id' - 'at' FROM audit_entries e
         WHERE action = $1 ORDER BY at, id",
    )
    .bind(action)
    .fetch_all(db)
    .await
    .unwrap()
}

/// The entries for the action, once there are some: for those written after
/// the request has been answered.
async fn eventually(db: &PgPool, action: &str) -> Vec<Value> {
    for _ in 0..100 {
        let found = events(db, action).await;
        if !found.is_empty() {
            return found;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("no {action} entry was written");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_write_with_no_actor_is_refused(db: PgPool) {
    let error = sqlx::query("INSERT INTO workspaces (name) VALUES ('example.com')")
        .execute(&db)
        .await
        .expect_err("written without an actor");
    assert!(error.to_string().contains("no actor"), "{error}");

    // Nor is an actor kept past its transaction.
    let mut tx = audit::begin(&db, &Actor::Operator("a fix".into()).into())
        .await
        .unwrap();
    sqlx::query("SELECT 1").execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    let mut conn = db.acquire().await.unwrap();
    sqlx::query("INSERT INTO workspaces (name) VALUES ('example.com')")
        .execute(&mut *conn)
        .await
        .expect_err("written with an earlier transaction's actor");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn an_actor_in_no_known_form_is_refused(db: PgPool) {
    let mut tx = db.begin().await.unwrap();
    sqlx::query("SET LOCAL posthouse.actor = 'somebody'")
        .execute(&mut *tx)
        .await
        .unwrap();
    let error = sqlx::query("INSERT INTO workspaces (name) VALUES ('example.com')")
        .execute(&mut *tx)
        .await
        .expect_err("written by an unknown kind of actor");
    assert!(
        error.as_database_error().unwrap().is_check_violation(),
        "{error}"
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_change_records_who_made_it_and_the_changed_columns(db: PgPool) {
    let caller = audit::Caller {
        ip: "203.0.113.7".parse().unwrap(),
        user_agent: Some("Safari".into()),
    };
    let actor = Actor::Operator("testing".into());
    let mut tx = audit::begin(&db, &actor.by(&caller)).await.unwrap();
    let user: Uuid = sqlx::query_scalar(
        "INSERT INTO users (sign_in_address, password_hash) VALUES ('a@example.com', 'hash')
         RETURNING id",
    )
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    sqlx::query("UPDATE users SET name = 'Joel', password_hash = 'new hash' WHERE id = $1")
        .bind(user)
        .execute(&mut *tx)
        .await
        .unwrap();
    // Changes nothing, so records nothing.
    sqlx::query("UPDATE users SET name = 'Joel' WHERE id = $1")
        .bind(user)
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("DELETE FROM users WHERE id = $1")
        .bind(user)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();

    let entries = entries(&db, "users").await;
    assert_eq!(entries.len(), 3, "{entries:#?}");
    let (created, updated, deleted) = (&entries[0], &entries[1], &entries[2]);
    assert_eq!(created["actor"], "operator: testing");
    assert_eq!(created["action"], "create");
    assert_eq!(created["user_id"], json!(user));
    assert_eq!(created["row_id"], json!(user.to_string()));
    assert_eq!(created["ip"], "203.0.113.7");
    assert_eq!(created["user_agent"], "Safari");
    assert_eq!(created["before"], Value::Null);
    assert_eq!(created["after"]["sign_in_address"], "a@example.com");
    assert_eq!(created["after"]["password_hash"], "[secret]");
    assert_eq!(updated["action"], "update");
    assert_eq!(
        updated["before"],
        json!({ "name": null, "password_hash": "[secret]" })
    );
    assert_eq!(
        updated["after"],
        json!({ "name": "Joel", "password_hash": "[secret]" })
    );
    assert_eq!(deleted["action"], "delete");
    assert_eq!(deleted["before"]["name"], "Joel");
    assert_eq!(deleted["after"], Value::Null);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_change_to_bookkeeping_columns_alone_records_nothing(db: PgPool) {
    let (app, _, token) = signed_in_user(&db).await;
    let before = entries(&db, "devices").await.len();
    let actor = Actor::Operator("testing".into());
    let mut tx = audit::begin(&db, &actor.into()).await.unwrap();
    sqlx::query("UPDATE devices SET last_seen_at = now() - interval '1 day'")
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    // The request marks the Device as seen again.
    let me = get_signed_in(&app, "/v1/me", &token).await;
    assert_eq!(me.status, StatusCode::OK, "{}", me.body);
    assert_eq!(entries(&db, "devices").await.len(), before);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_two_column_key_is_recorded_in_order(db: PgPool) {
    let user = user(&db, ADDRESS, None).await;
    let workspace = mail::workspace(&db, "Moss household").await;
    mail::member(&db, workspace, user).await;
    let entry = &entries(&db, "workspace_members").await[0];
    assert_eq!(entry["row_id"], format!("{workspace},{user}"));
    assert_eq!(entry["workspace_id"], json!(workspace));
    assert_eq!(entry["user_id"], json!(user));
}

/// Runs `sql` as `role`, in a transaction that is then undone.
async fn as_role(db: &PgPool, role: &str, sql: &str) -> Result<(), sqlx::Error> {
    let mut tx = db.begin().await.unwrap();
    sqlx::query(AssertSqlSafe(format!("SET LOCAL ROLE {role}")))
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query(AssertSqlSafe(sql.to_owned()))
        .execute(&mut *tx)
        .await
        .map(|_| ())
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn the_server_s_role_can_only_add_and_read_entries(db: PgPool) {
    let add = "INSERT INTO audit_entries (actor, action) VALUES ('clean-up', 'sign_out')";
    as_role(&db, "posthouse_server", add).await.unwrap();
    as_role(&db, "posthouse_server", "SELECT * FROM audit_entries")
        .await
        .unwrap();
    let partition: String = sqlx::query_scalar(
        "SELECT 'audit.' || c.relname FROM pg_inherits i JOIN pg_class c ON c.oid = i.inhrelid
         WHERE i.inhparent = 'audit_entries'::regclass LIMIT 1",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    for sql in [
        "UPDATE audit_entries SET actor = 'clean-up'".to_owned(),
        "DELETE FROM audit_entries".to_owned(),
        "TRUNCATE audit_entries".to_owned(),
        format!("DELETE FROM {partition}"),
        format!("DROP TABLE {partition}"),
        "SELECT audit_drop_months(current_date + 1000)".to_owned(),
    ] {
        as_role(&db, "posthouse_server", &sql)
            .await
            .expect_err(&format!("the server's role could {sql}"));
    }
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn the_server_s_role_can_read_and_change_every_other_table_but_one(db: PgPool) {
    let closed: Vec<String> = sqlx::query_scalar(
        "SELECT c.relname::text FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
         WHERE n.nspname = 'public' AND c.relkind IN ('r', 'p')
           AND c.relname NOT IN ('audit_entries', '_sqlx_migrations')
           AND NOT (has_table_privilege('posthouse_server', c.oid, 'SELECT')
                AND has_table_privilege('posthouse_server', c.oid, 'INSERT')
                AND has_table_privilege('posthouse_server', c.oid, 'UPDATE')
                AND has_table_privilege('posthouse_server', c.oid, 'DELETE'))
         ORDER BY 1",
    )
    .fetch_all(&db)
    .await
    .unwrap();
    // It adds, reads and clears those, and nothing changes one.
    assert_eq!(closed, ["suppressed_addresses"]);
    let suppressed = "suppressed_addresses";
    for (sql, may) in [
        (format!("SELECT * FROM {suppressed}"), true),
        (format!("DELETE FROM {suppressed}"), true),
        (format!("UPDATE {suppressed} SET address = 'a'"), false),
        (format!("TRUNCATE {suppressed}"), false),
    ] {
        let done = as_role(&db, "posthouse_server", &sql).await;
        assert_eq!(done.is_ok(), may, "{sql}: {done:?}");
    }
    let workspace = mail::workspace(&db, "Moss household").await;
    let mut conn = setup(&db).await;
    sqlx::query("SET ROLE posthouse_server")
        .execute(&mut conn)
        .await
        .unwrap();
    sqlx::query("INSERT INTO suppressed_addresses (workspace_id, address) VALUES ($1, 'a@b.c')")
        .bind(workspace)
        .execute(&mut conn)
        .await
        .unwrap();
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_table_added_later_is_open_to_the_server_s_role(db: PgPool) {
    // With a serial column, whose sequence must be open to the role too.
    // (Postgres doesn't check the sequence behind an identity column.)
    sqlx::query("CREATE TABLE added_later (id serial, n int)")
        .execute(&db)
        .await
        .unwrap();
    for sql in [
        "INSERT INTO added_later (n) VALUES (1)",
        "SELECT * FROM added_later",
        "UPDATE added_later SET n = 2",
        "DELETE FROM added_later",
    ] {
        as_role(&db, "posthouse_server", sql)
            .await
            .unwrap_or_else(|error| panic!("the server's role couldn't {sql}: {error}"));
    }
}

// The server's Linux user can sign in as posthouse_audit_prune, so that role
// mustn't be able to put anything in public for a later migration to run.
// As in production: the database role grants it CREATE on public before the
// first migration, which 0004 needs to hand the audit trail over.
#[sqlx::test(migrations = false)]
async fn the_prune_role_can_t_add_to_public(db: PgPool) {
    sqlx::query(
        "DO $$ BEGIN CREATE ROLE posthouse_audit_prune NOLOGIN;
         EXCEPTION WHEN duplicate_object OR unique_violation THEN NULL; END $$",
    )
    .execute(&db)
    .await
    .unwrap();
    sqlx::query("GRANT CREATE ON SCHEMA public TO posthouse_audit_prune")
        .execute(&db)
        .await
        .unwrap();
    MIGRATOR.run(&db).await.unwrap();
    as_role(
        &db,
        "posthouse_audit_prune",
        "CREATE TABLE public.planted (id int)",
    )
    .await
    .expect_err("posthouse_audit_prune could add to public");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn the_server_s_role_can_t_change_the_migrations_record(db: PgPool) {
    as_role(&db, "posthouse_server", "DELETE FROM _sqlx_migrations")
        .await
        .expect_err("the server's role could change the migrations record");
}

async fn months(db: &PgPool) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT c.relname::text FROM pg_inherits i JOIN pg_class c ON c.oid = i.inhrelid
         WHERE i.inhparent = 'audit_entries'::regclass ORDER BY 1",
    )
    .fetch_all(db)
    .await
    .unwrap()
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn months_are_added_ahead_and_dropped_after_12_months(db: PgPool) {
    let prune = |sql: &'static str| as_role_kept(&db, "posthouse_audit_prune", sql);
    prune("SELECT audit_add_months('2025-01-15')").await;
    let added = months(&db).await;
    for month in ["2025_01", "2025_02", "2025_03", "2025_04"] {
        assert!(added.contains(&format!("entries_{month}")), "{added:?}");
    }

    // On 1 February 2026, January 2025's entries are all over 12 months old;
    // February's aren't yet.
    prune("SELECT audit_drop_months('2026-02-01')").await;
    let kept = months(&db).await;
    assert!(!kept.contains(&"entries_2025_01".to_owned()), "{kept:?}");
    assert!(kept.contains(&"entries_2025_02".to_owned()), "{kept:?}");
}

/// Runs `sql` as `role`, and keeps what it did.
async fn as_role_kept(db: &PgPool, role: &str, sql: &str) {
    let mut tx = db.begin().await.unwrap();
    sqlx::query(AssertSqlSafe(format!("SET LOCAL ROLE {role}")))
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query(AssertSqlSafe(sql.to_owned()))
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn keeping_months_adds_this_month_and_the_three_after(db: PgPool) {
    sqlx::query(
        "DO $$ DECLARE t text; BEGIN
             FOR t IN SELECT c.relname FROM pg_inherits i JOIN pg_class c ON c.oid = i.inhrelid
                      WHERE i.inhparent = 'audit_entries'::regclass LOOP
                 EXECUTE format('DROP TABLE audit.%I', t);
             END LOOP;
         END $$",
    )
    .execute(&db)
    .await
    .unwrap();

    audit::keep_months(&db).await.unwrap();

    let expected: Vec<String> = sqlx::query_scalar(
        "SELECT 'entries_' || to_char(date_trunc('month', (now() AT TIME ZONE 'UTC')::date) + make_interval(months => m), 'YYYY_MM')
         FROM generate_series(0, 3) m ORDER BY 1",
    )
    .fetch_all(&db)
    .await
    .unwrap();
    assert_eq!(months(&db).await, expected);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn entries_outlive_what_they_are_about(db: PgPool) {
    let user = user(&db, ADDRESS, None).await;
    let mut tx = audit::begin(&db, &Actor::Operator("testing".into()).into())
        .await
        .unwrap();
    sqlx::query("DELETE FROM users WHERE id = $1")
        .bind(user)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let kept: i64 = sqlx::query_scalar("SELECT count(*) FROM audit_entries WHERE user_id = $1")
        .bind(user)
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(kept, 2);
}

// Each place the server acts or records an event.

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_sign_up_is_recorded_as_one_with_its_ip(db: PgPool) {
    let app = app(db.clone());
    sign_up(&app, "joel@example.com", PASSWORD).await;
    let workspace = &entries(&db, "workspaces").await[0];
    assert_eq!(workspace["actor"], "sign-up: 203.0.113.7");
    assert_eq!(workspace["ip"], "203.0.113.7");
    let sign_in = &events(&db, "sign_in").await[0];
    assert_eq!(sign_in["actor"], "sign-up: 203.0.113.7");
    assert_eq!(sign_in["table_name"], "web_sessions");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn signing_in_and_out_in_the_app_is_recorded(db: PgPool) {
    let (app, user, token) = signed_in_user(&db).await;
    let device = &entries(&db, "devices").await[0];
    let device_id = device["row_id"].as_str().unwrap().to_owned();
    let actor = format!("user:{user} device:{device_id}");
    assert_eq!(device["actor"], actor);
    let sign_in = &events(&db, "sign_in").await[0];
    assert_eq!(sign_in["actor"], actor);
    assert_eq!(sign_in["row_id"], device_id);

    let out = post_signed_in(&app, "/v1/auth/sign-out", &token).await;
    assert_eq!(out.status, StatusCode::NO_CONTENT);
    let sign_out = &events(&db, "sign_out").await[0];
    assert_eq!(sign_out["actor"], actor);
    let revoked = entries(&db, "devices").await;
    assert_eq!(revoked.last().unwrap()["action"], "delete");
    assert_eq!(revoked.last().unwrap()["actor"], actor);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_failed_sign_in_is_recorded_only_for_a_real_user(db: PgPool) {
    let user = user(&db, ADDRESS, Some(PASSWORD)).await;
    let app = app(db.clone());
    // The stranger first: their failure writes nothing, so once the real
    // User's entry is in, the stranger's would be too.
    for address in ["stranger@example.org", ADDRESS] {
        let response = post(
            &app,
            "/v1/auth/password",
            json!({ "sign_in_address": address, "password": "wrong password!", "device": device() }),
        )
        .await;
        assert_eq!(response.status, StatusCode::UNAUTHORIZED);
    }
    // Written after the answer goes.
    let failed = eventually(&db, "sign_in_failed").await;
    assert_eq!(failed.len(), 1, "{failed:#?}");
    assert_eq!(failed[0]["user_id"], json!(user));
    assert_eq!(failed[0]["actor"], "sign-in: 203.0.113.7");
    let strangers: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_entries WHERE to_jsonb(audit_entries)::text LIKE '%stranger%'",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(strangers, 0);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn signing_in_and_out_on_the_website_is_recorded(db: PgPool) {
    let user = user(&db, ADDRESS, Some(PASSWORD)).await;
    let app = app(db.clone());
    let page = submit(
        &app,
        "/sign-in",
        &[("address", ADDRESS), ("password", PASSWORD)],
        None,
    )
    .await;
    let session = page.session().expect("a session");
    let sign_in = &events(&db, "sign_in").await[0];
    let session_id = sign_in["row_id"].as_str().unwrap().to_owned();
    assert_eq!(
        sign_in["actor"],
        format!("user:{user} web-session:{session_id}")
    );
    assert_eq!(sign_in["table_name"], "web_sessions");

    let page = submit(&app, "/sign-out", &[], Some(&session)).await;
    assert_eq!(page.status, StatusCode::SEE_OTHER);
    let sign_out = &events(&db, "sign_out").await[0];
    assert_eq!(sign_out["row_id"], session_id);
    assert_eq!(sign_out["user_id"], json!(user));
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_passkey_added_on_the_website_is_added_by_the_user_through_their_session(db: PgPool) {
    let app = app(db.clone());
    let session = sign_up(&app, "joel@example.com", PASSWORD).await;
    let begun = post_script(&app, "/passkeys/begin", json!({}), Some(&session)).await;
    let begun = begun.json();
    let credential = answer_registration(&mut SoftPasskey::new(true), &begun["public_key"]);
    let added = post_script(
        &app,
        "/passkeys/finish",
        json!({ "challenge_id": begun["challenge_id"], "credential": credential }),
        Some(&session),
    )
    .await;
    assert_eq!(added.status, StatusCode::NO_CONTENT, "{}", added.text);

    let session_id = events(&db, "sign_in").await[0]["row_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let passkey = &entries(&db, "passkeys").await[0];
    let user = passkey["user_id"].as_str().unwrap();
    assert_eq!(
        passkey["actor"],
        format!("user:{user} web-session:{session_id}")
    );
    assert_eq!(passkey["after"]["credential"], "[secret]");
}

/// Refreshes a token pair, as the app does.
async fn refresh(app: &axum::Router, refresh_token: &Value) -> Value {
    post(
        app,
        "/v1/auth/refresh",
        json!({ "refresh_token": refresh_token }),
    )
    .await
    .body
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_device_revoked_for_a_reused_refresh_token_is_signed_out(db: PgPool) {
    let user = user(&db, ADDRESS, Some(PASSWORD)).await;
    let app = app(db.clone());
    let first = sign_in_with_password(&app).await.body;
    let second = refresh(&app, &first["refresh_token"]).await;
    refresh(&app, &second["refresh_token"]).await;
    // A copy of the first refresh token, long after it was used.
    refresh(&app, &first["refresh_token"]).await;

    let device = first["device_id"].as_str().unwrap();
    let actor = format!("user:{user} device:{device}");
    let sign_out = &events(&db, "sign_out").await[0];
    assert_eq!(sign_out["actor"], actor);
    assert_eq!(sign_out["row_id"], device);
    let revoked = entries(&db, "devices").await;
    assert_eq!(revoked.last().unwrap()["action"], "delete");
    assert_eq!(revoked.last().unwrap()["actor"], actor);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn the_clean_up_signs_out_devices_and_sessions_it_removes(db: PgPool) {
    let user = user(&db, ADDRESS, Some(PASSWORD)).await;
    let app = app(db.clone());
    let device = sign_in_with_password(&app).await.body["device_id"].clone();
    submit(
        &app,
        "/sign-in",
        &[("address", ADDRESS), ("password", PASSWORD)],
        None,
    )
    .await;
    let mut tx = audit::begin(&db, &Actor::Operator("testing".into()).into())
        .await
        .unwrap();
    sqlx::query("UPDATE refresh_tokens SET expires_at = now() - interval '1 second'")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("UPDATE web_sessions SET expires_at = now() - interval '1 second'")
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();

    cleanup::run(&db).await.unwrap();

    let signed_out = events(&db, "sign_out").await;
    assert_eq!(signed_out.len(), 2, "{signed_out:#?}");
    for entry in &signed_out {
        assert_eq!(entry["actor"], "clean-up");
        assert_eq!(entry["user_id"], json!(user));
    }
    let tables: BTreeSet<&str> = signed_out
        .iter()
        .map(|entry| entry["table_name"].as_str().unwrap())
        .collect();
    assert_eq!(tables, BTreeSet::from(["devices", "web_sessions"]));
    assert!(signed_out.iter().any(|entry| entry["row_id"] == device));
    let removed = entries(&db, "devices").await;
    assert_eq!(removed.last().unwrap()["action"], "delete");
    assert_eq!(removed.last().unwrap()["actor"], "clean-up");
}

/// Signs a User in with their password on the website and in the app.
async fn signed_in_twice(app: &axum::Router, address: &str) {
    let page = submit(
        app,
        "/sign-in",
        &[("address", address), ("password", PASSWORD)],
        None,
    )
    .await;
    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.text);
    let response = post(
        app,
        "/v1/auth/password",
        json!({ "sign_in_address": address, "password": PASSWORD, "device": device() }),
    )
    .await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.body);
}

/// The tables of the sign-outs recorded for the User, and by whom.
async fn signed_out(db: &PgPool, address: &str) -> Vec<(String, String)> {
    sqlx::query_as(
        "SELECT e.table_name, e.actor FROM audit_entries e
         JOIN audit_entries u ON u.table_name = 'users' AND u.action = 'create'
                             AND u.row_id = e.user_id::text
         WHERE e.action = 'sign_out' AND u.after ->> 'sign_in_address' = $1
         ORDER BY e.table_name",
    )
    .bind(address)
    .fetch_all(db)
    .await
    .unwrap()
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_user_a_sign_up_replaces_is_signed_out_everywhere(db: PgPool) {
    let app = app(db.clone());
    sign_up(&app, "joel@example.com", PASSWORD).await;
    signed_in_twice(&app, "joel@example.com").await;

    sign_up(&app, "joel@example.com", PASSWORD).await;

    let by = "sign-up: 203.0.113.7".to_owned();
    // The first sign-up's own session, the website one and the Device.
    assert_eq!(
        signed_out(&db, "joel@example.com").await,
        [
            ("devices".to_owned(), by.clone()),
            ("web_sessions".to_owned(), by.clone()),
            ("web_sessions".to_owned(), by),
        ]
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_user_the_clean_up_removes_is_signed_out_everywhere(db: PgPool) {
    let app = app(db.clone());
    sign_up(&app, "joel@example.com", PASSWORD).await;
    signed_in_twice(&app, "joel@example.com").await;
    sqlx::query("UPDATE workspaces SET created_at = now() - interval '15 days'")
        .execute(&mut setup(&db).await)
        .await
        .unwrap();

    cleanup::run(&db).await.unwrap();

    let ended = signed_out(&db, "joel@example.com").await;
    assert_eq!(ended.len(), 3, "{ended:?}");
    assert!(
        ended.iter().all(|(_, actor)| actor == "clean-up"),
        "{ended:?}"
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_session_ended_twice_is_recorded_once(db: PgPool) {
    let user = user(&db, ADDRESS, Some(PASSWORD)).await;
    let app = app(db.clone());
    submit(
        &app,
        "/sign-in",
        &[("address", ADDRESS), ("password", PASSWORD)],
        None,
    )
    .await;
    let session_id: Uuid = sqlx::query_scalar("SELECT id FROM web_sessions")
        .fetch_one(&db)
        .await
        .unwrap();
    let caller = audit::Caller {
        ip: "203.0.113.7".parse().unwrap(),
        user_agent: None,
    };
    // As two sign-outs at once would: each found the session before either
    // ended it.
    for _ in 0..2 {
        let session = WebSession {
            id: session_id,
            user_id: user,
        };
        let mut tx = db.begin().await.unwrap();
        session::end(&mut tx, &session.actor().by(&caller), &session)
            .await
            .unwrap();
        tx.commit().await.unwrap();
    }
    assert_eq!(events(&db, "sign_out").await.len(), 1);
}

/// Every secret column of an audited table, which its trigger lists as
/// secret, so an entry only ever says it changed.
const SECRET: &[(&str, &str)] = &[
    ("users", "password_hash"),
    ("passkeys", "credential"),
    ("dkim_keys", "private_key"),
    ("workspace_keys", "key"),
    ("suppressed_addresses", "address"),
];

/// Columns of audited tables whose names sound secret but aren't, and why.
const NOT_SECRET: &[(&str, &str, &str)] = &[
    (
        "domains",
        "ownership_token",
        "published in the Domain's own DNS",
    ),
    (
        "passkeys",
        "credential_id",
        "a passkey's ID, which the browser gives any site that asks",
    ),
    ("dkim_keys", "public_key", "published in DNS"),
    (
        "dkim_keys",
        "master_key_version",
        "names a master key without being one",
    ),
    (
        "workspace_keys",
        "master_key_version",
        "names a master key without being one",
    ),
];

#[sqlx::test(migrator = "MIGRATOR")]
async fn every_column_that_sounds_secret_is_listed_as_secret_or_not(db: PgPool) {
    let columns: Vec<(String, String)> = sqlx::query_as(
        "SELECT c.relname::text, a.attname::text
         FROM pg_class c
         JOIN pg_trigger t ON t.tgrelid = c.oid AND t.tgname = 'audit'
         JOIN pg_attribute a ON a.attrelid = c.oid AND a.attnum > 0 AND NOT a.attisdropped",
    )
    .fetch_all(&db)
    .await
    .unwrap();
    let sounds = "hash secret private credential token key password";
    let sound_secret = columns
        .iter()
        .filter(|(_, column)| sounds.split(' ').any(|sound| column.contains(sound)));
    for (table, column) in sound_secret {
        let listed = SECRET.contains(&(table.as_str(), column.as_str()))
            || NOT_SECRET
                .iter()
                .any(|(t, c, _)| (*t, *c) == (table.as_str(), column.as_str()));
        assert!(
            listed,
            "{table}.{column} sounds secret: list it in SECRET, and in its audit trigger, or in NOT_SECRET with why"
        );
    }
    for (table, column) in SECRET {
        assert!(
            columns.contains(&(table.to_string(), column.to_string())),
            "{table}.{column} is listed as secret but isn't a column of an audited table"
        );
    }
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn known_secret_columns_reach_entries_only_as_secret(db: PgPool) {
    use common::checks::StandIns;
    use posthouse_server::jobs;

    // A User with a password, a passkey and a Verified Domain with keys.
    let stand_ins = StandIns::default();
    stand_ins.records.zone("example.com");
    let app = app_checked(db.clone(), &stand_ins);
    let session = sign_up(&app, "joel@example.com", PASSWORD).await;
    let begun = post_script(&app, "/passkeys/begin", json!({}), Some(&session)).await;
    let begun = begun.json();
    let credential = answer_registration(&mut SoftPasskey::new(true), &begun["public_key"]);
    let added = post_script(
        &app,
        "/passkeys/finish",
        json!({ "challenge_id": begun["challenge_id"], "credential": credential }),
        Some(&session),
    )
    .await;
    assert_eq!(added.status, StatusCode::NO_CONTENT, "{}", added.text);
    let token: String = sqlx::query_scalar("SELECT ownership_token FROM domains")
        .fetch_one(&db)
        .await
        .unwrap();
    stand_ins.records.txt(
        "_posthouse.example.com",
        &format!("posthouse-verification={token}"),
    );
    sqlx::query("UPDATE jobs SET run_at = now() WHERE kind = 'domain-check'")
        .execute(&db)
        .await
        .unwrap();
    let kinds = jobs::every_kind(&stand_ins.checks(), &stand_ins.storage());
    while jobs::run_next(&db, &kinds).await.unwrap().is_some() {}
    // The Workspace receives mail, so it has a key.
    let workspace: uuid::Uuid = sqlx::query_scalar("SELECT id FROM workspaces")
        .fetch_one(&db)
        .await
        .unwrap();
    stand_ins
        .storage()
        .key_for_delivery(&db, &Actor::Operator("test delivery".into()), workspace)
        .await
        .unwrap();

    // Somebody a message was to.
    sqlx::query("INSERT INTO suppressed_addresses (workspace_id, address) VALUES ($1, 'a@b.c')")
        .bind(workspace)
        .execute(&mut setup(&db).await)
        .await
        .unwrap();

    // Each changed by hand too, so an update shows it before and after,
    // except where the column is also bookkeeping, as a passkey's is.
    let mut conn = setup(&db).await;
    for (table, column) in SECRET {
        // Only ever the fixed names above.
        sqlx::query(AssertSqlSafe(format!(
            "UPDATE {table} SET {column} = {column} || {column}"
        )))
        .execute(&mut conn)
        .await
        .unwrap();
    }

    for (table, column) in SECRET {
        let values: Vec<Value> = sqlx::query_scalar(
            "SELECT side -> $2 FROM audit_entries e,
                    LATERAL (VALUES (e.before), (e.after)) AS sides(side)
             WHERE e.table_name = $1 AND side ? $2",
        )
        .bind(table)
        .bind(column)
        .fetch_all(&db)
        .await
        .unwrap();
        assert!(
            !values.is_empty(),
            "{table}.{column} reached no entry, so this test can't vouch for it"
        );
        for value in values {
            assert_eq!(value, json!("[secret]"), "{table}.{column}");
        }
    }
}
