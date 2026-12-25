//! The rules the database itself enforces, checked on a freshly migrated
//! database for each test.

use posthouse_server::db::MIGRATOR;
use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;
use uuid::Uuid;

/// The test's database, with every connection acting as an operator, as a
/// fix made by hand would. These tests check the database's own rules, and
/// never run the server, which has to name who is acting itself.
async fn acting(db: PgPool) -> PgPool {
    PgPoolOptions::new()
        .after_connect(|conn, _| {
            Box::pin(async move {
                sqlx::query("SET posthouse.actor = 'operator: schema test'")
                    .execute(conn)
                    .await
                    .map(|_| ())
            })
        })
        .connect_with((*db.connect_options()).clone())
        .await
        .unwrap()
}

/// What a statement the database refused was refused for.
#[derive(Debug, PartialEq)]
enum Refused {
    ForeignKey,
    Unique,
    Check,
    Restrict,
}

fn refusal(result: Result<impl std::fmt::Debug, sqlx::Error>) -> Refused {
    let error = result.expect_err("the database accepted it");
    let error = error.as_database_error().expect("a database error");
    if error.is_foreign_key_violation() {
        Refused::ForeignKey
    } else if error.is_unique_violation() {
        Refused::Unique
    } else if error.is_check_violation() {
        Refused::Check
    } else if error.code().as_deref() == Some("23001") {
        Refused::Restrict
    } else {
        panic!("refused for another reason: {error}")
    }
}

async fn workspace(db: &PgPool) -> Uuid {
    sqlx::query_scalar("INSERT INTO workspaces (name) VALUES ('example.com') RETURNING id")
        .fetch_one(db)
        .await
        .unwrap()
}

async fn domain(db: &PgPool, workspace: Uuid, name: &str) -> Uuid {
    try_domain(db, workspace, name, "verified").await.unwrap()
}

async fn try_domain(
    db: &PgPool,
    workspace: Uuid,
    name: &str,
    stage: &str,
) -> Result<Uuid, sqlx::Error> {
    sqlx::query_scalar(
        "INSERT INTO domains (workspace_id, name, stage, dbl_clean_at)
         VALUES ($1, $2, $3, now()) RETURNING id",
    )
    .bind(workspace)
    .bind(name)
    .bind(stage)
    .fetch_one(db)
    .await
}

async fn mailbox(db: &PgPool, workspace: Uuid) -> Uuid {
    sqlx::query_scalar("INSERT INTO mailboxes (workspace_id) VALUES ($1) RETURNING id")
        .bind(workspace)
        .fetch_one(db)
        .await
        .unwrap()
}

async fn try_address(
    db: &PgPool,
    workspace: Uuid,
    domain: Uuid,
    mailbox: Uuid,
    local_part: &str,
    is_primary: bool,
) -> Result<Uuid, sqlx::Error> {
    sqlx::query_scalar(
        "INSERT INTO addresses (workspace_id, domain_id, mailbox_id, local_part, is_primary)
         VALUES ($1, $2, $3, $4, $5) RETURNING id",
    )
    .bind(workspace)
    .bind(domain)
    .bind(mailbox)
    .bind(local_part)
    .bind(is_primary)
    .fetch_one(db)
    .await
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn an_address_cannot_deliver_into_a_mailbox_in_another_workspace(db: PgPool) {
    let db = acting(db).await;
    let home = workspace(&db).await;
    let away = workspace(&db).await;
    let domain = domain(&db, home, "example.com").await;
    let other_mailbox = mailbox(&db, away).await;

    let result = try_address(&db, home, domain, other_mailbox, "joel", true).await;

    assert_eq!(refusal(result), Refused::ForeignKey);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn several_workspaces_can_hold_a_domain_while_it_is_unverified(db: PgPool) {
    let db = acting(db).await;
    let first = workspace(&db).await;
    let second = workspace(&db).await;

    try_domain(&db, first, "example.com", "unverified")
        .await
        .unwrap();
    try_domain(&db, second, "example.com", "unverified")
        .await
        .unwrap();
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn only_one_workspace_can_hold_a_domain_past_unverified(db: PgPool) {
    let db = acting(db).await;
    let first = workspace(&db).await;
    let second = workspace(&db).await;
    try_domain(&db, first, "example.com", "verified")
        .await
        .unwrap();

    let result = try_domain(&db, second, "example.com", "receiving").await;

    assert_eq!(refusal(result), Refused::Unique);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_domain_stage_must_be_one_of_the_four(db: PgPool) {
    let db = acting(db).await;
    let workspace = workspace(&db).await;

    let result = try_domain(&db, workspace, "example.com", "live").await;

    assert_eq!(refusal(result), Refused::Check);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_domain_name_is_stored_lowercased(db: PgPool) {
    let db = acting(db).await;
    let workspace = workspace(&db).await;

    let result = try_domain(&db, workspace, "Example.com", "unverified").await;

    assert_eq!(refusal(result), Refused::Check);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_workspace_holds_each_domain_once(db: PgPool) {
    let db = acting(db).await;
    let workspace = workspace(&db).await;
    try_domain(&db, workspace, "example.com", "unverified")
        .await
        .unwrap();

    let result = try_domain(&db, workspace, "example.com", "unverified").await;

    assert_eq!(refusal(result), Refused::Unique);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_mailbox_has_at_most_one_primary_address(db: PgPool) {
    let db = acting(db).await;
    let workspace = workspace(&db).await;
    let domain = domain(&db, workspace, "example.com").await;
    let mailbox = mailbox(&db, workspace).await;
    try_address(&db, workspace, domain, mailbox, "joel", true)
        .await
        .unwrap();
    try_address(&db, workspace, domain, mailbox, "hello", false)
        .await
        .unwrap();

    let result = try_address(&db, workspace, domain, mailbox, "post", true).await;

    assert_eq!(refusal(result), Refused::Unique);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn an_address_exists_once_at_its_domain(db: PgPool) {
    let db = acting(db).await;
    let workspace = workspace(&db).await;
    let domain = domain(&db, workspace, "example.com").await;
    let first = mailbox(&db, workspace).await;
    let second = mailbox(&db, workspace).await;
    try_address(&db, workspace, domain, first, "joel", true)
        .await
        .unwrap();

    let result = try_address(&db, workspace, domain, second, "joel", true).await;

    assert_eq!(refusal(result), Refused::Unique);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn an_address_is_stored_lowercased(db: PgPool) {
    let db = acting(db).await;
    let workspace = workspace(&db).await;
    let domain = domain(&db, workspace, "example.com").await;
    let mailbox = mailbox(&db, workspace).await;

    let result = try_address(&db, workspace, domain, mailbox, "Joel", true).await;

    assert_eq!(refusal(result), Refused::Check);
}

/// Mail to joel+anything@ reaches joel@ (docs/adr/0019).
#[sqlx::test(migrator = "MIGRATOR")]
async fn an_address_never_contains_a_plus(db: PgPool) {
    let db = acting(db).await;
    let workspace = workspace(&db).await;
    let domain = domain(&db, workspace, "example.com").await;
    let mailbox = mailbox(&db, workspace).await;

    let result = try_address(&db, workspace, domain, mailbox, "joel+news", true).await;

    assert_eq!(refusal(result), Refused::Check);
}

async fn user(db: &PgPool, sign_in_address: &str) -> Uuid {
    try_user(db, sign_in_address).await.unwrap()
}

async fn try_user(db: &PgPool, sign_in_address: &str) -> Result<Uuid, sqlx::Error> {
    sqlx::query_scalar("INSERT INTO users (sign_in_address) VALUES ($1) RETURNING id")
        .bind(sign_in_address)
        .fetch_one(db)
        .await
}

async fn join(db: &PgPool, workspace: Uuid, user: Uuid) {
    sqlx::query("INSERT INTO workspace_members (workspace_id, user_id) VALUES ($1, $2)")
        .bind(workspace)
        .bind(user)
        .execute(db)
        .await
        .unwrap();
}

async fn try_give_access(
    db: &PgPool,
    workspace: Uuid,
    mailbox: Uuid,
    user: Uuid,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO mailbox_access (workspace_id, mailbox_id, user_id) VALUES ($1, $2, $3)",
    )
    .bind(workspace)
    .bind(mailbox)
    .bind(user)
    .execute(db)
    .await
    .map(|_| ())
}

async fn count(db: &PgPool, sql: &'static str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(db).await.unwrap()
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_sign_in_address_belongs_to_one_user(db: PgPool) {
    let db = acting(db).await;
    user(&db, "joel@example.net").await;

    let result = try_user(&db, "joel@example.net").await;

    assert_eq!(refusal(result), Refused::Unique);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_sign_in_address_is_stored_lowercased(db: PgPool) {
    let db = acting(db).await;
    let result = try_user(&db, "Joel@example.net").await;

    assert_eq!(refusal(result), Refused::Check);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_user_opens_mailboxes_only_in_workspaces_they_joined(db: PgPool) {
    let db = acting(db).await;
    let workspace = workspace(&db).await;
    let mailbox = mailbox(&db, workspace).await;
    let user = user(&db, "joel@example.net").await;

    let result = try_give_access(&db, workspace, mailbox, user).await;

    assert_eq!(refusal(result), Refused::ForeignKey);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn leaving_a_workspace_removes_access_to_its_mailboxes(db: PgPool) {
    let db = acting(db).await;
    let workspace = workspace(&db).await;
    let mailbox = mailbox(&db, workspace).await;
    let user = user(&db, "joel@example.net").await;
    join(&db, workspace, user).await;
    try_give_access(&db, workspace, mailbox, user)
        .await
        .unwrap();

    sqlx::query("DELETE FROM workspace_members WHERE user_id = $1")
        .bind(user)
        .execute(&db)
        .await
        .unwrap();

    assert_eq!(count(&db, "SELECT count(*) FROM mailbox_access").await, 0);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_user_still_in_a_workspace_cannot_be_deleted(db: PgPool) {
    let db = acting(db).await;
    let workspace = workspace(&db).await;
    let user = user(&db, "joel@example.net").await;
    join(&db, workspace, user).await;

    let result = sqlx::query("DELETE FROM users WHERE id = $1")
        .bind(user)
        .execute(&db)
        .await;

    assert_eq!(refusal(result), Refused::ForeignKey);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn deleting_a_user_signs_out_their_devices_and_website_sessions(db: PgPool) {
    let db = acting(db).await;
    let user = user(&db, "joel@example.net").await;
    let device: Uuid = sqlx::query_scalar(
        "INSERT INTO devices (user_id, name, platform) VALUES ($1, 'MacBook', 'mac') RETURNING id",
    )
    .bind(user)
    .fetch_one(&db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO refresh_tokens (hash, device_id, expires_at)
         VALUES (sha256('phr_x'), $1, now() + interval '90 days')",
    )
    .bind(device)
    .execute(&db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO web_sessions (token_hash, user_id, expires_at)
         VALUES (sha256('session'), $1, now() + interval '30 days')",
    )
    .bind(user)
    .execute(&db)
    .await
    .unwrap();

    sqlx::query("DELETE FROM users WHERE id = $1")
        .bind(user)
        .execute(&db)
        .await
        .unwrap();

    assert_eq!(count(&db, "SELECT count(*) FROM devices").await, 0);
    assert_eq!(count(&db, "SELECT count(*) FROM refresh_tokens").await, 0);
    assert_eq!(count(&db, "SELECT count(*) FROM web_sessions").await, 0);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn revoking_a_device_ends_its_tokens(db: PgPool) {
    let db = acting(db).await;
    let user = user(&db, "joel@example.net").await;
    let device: Uuid = sqlx::query_scalar(
        "INSERT INTO devices (user_id, name, platform) VALUES ($1, 'iPhone', 'ios') RETURNING id",
    )
    .bind(user)
    .fetch_one(&db)
    .await
    .unwrap();
    sqlx::query(
        "WITH refresh AS (
             INSERT INTO refresh_tokens (hash, device_id, expires_at)
             VALUES (sha256('phr_x'), $1, now() + interval '90 days') RETURNING hash
         )
         INSERT INTO access_tokens (hash, device_id, refresh_token_hash, expires_at)
         SELECT sha256('pha_x'), $1, hash, now() + interval '1 hour' FROM refresh",
    )
    .bind(device)
    .execute(&db)
    .await
    .unwrap();

    sqlx::query("DELETE FROM devices WHERE id = $1")
        .bind(device)
        .execute(&db)
        .await
        .unwrap();

    assert_eq!(count(&db, "SELECT count(*) FROM access_tokens").await, 0);
}

async fn try_label(
    db: &PgPool,
    mailbox: Uuid,
    id: Uuid,
    name: &str,
    role: Option<&str>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO labels (mailbox_id, id, version, name, role) VALUES ($1, $2, 1, $3, $4)",
    )
    .bind(mailbox)
    .bind(id)
    .bind(name)
    .bind(role)
    .execute(db)
    .await
    .map(|_| ())
}

async fn thread(db: &PgPool, mailbox: Uuid) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO threads (mailbox_id, subject_key) VALUES ($1, 'lunch') RETURNING id",
    )
    .bind(mailbox)
    .fetch_one(db)
    .await
    .unwrap()
}

/// A Message with the given Message-ID header and raw content, whose hash is
/// worked out by the database.
async fn try_message(
    db: &PgPool,
    mailbox: Uuid,
    thread: Uuid,
    message_id_header: Option<&str>,
    raw: &str,
) -> Result<Uuid, sqlx::Error> {
    sqlx::query_scalar(
        "INSERT INTO messages (mailbox_id, thread_id, version, raw_hash, size, received_at,
                               message_id_header)
         VALUES ($1, $2, 1, sha256(convert_to($4, 'UTF8')), length($4), now(), $3)
         RETURNING id",
    )
    .bind(mailbox)
    .bind(thread)
    .bind(message_id_header)
    .bind(raw)
    .fetch_one(db)
    .await
}

async fn try_put_label(
    db: &PgPool,
    mailbox: Uuid,
    message: Uuid,
    label: Uuid,
) -> Result<(), sqlx::Error> {
    sqlx::query("INSERT INTO message_labels (mailbox_id, message_id, label_id) VALUES ($1, $2, $3)")
        .bind(mailbox)
        .bind(message)
        .bind(label)
        .execute(db)
        .await
        .map(|_| ())
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn two_mailboxes_can_use_the_same_id(db: PgPool) {
    let db = acting(db).await;
    let workspace = workspace(&db).await;
    let first = mailbox(&db, workspace).await;
    let second = mailbox(&db, workspace).await;
    let id = Uuid::now_v7();

    try_label(&db, first, id, "Receipts", None).await.unwrap();
    try_label(&db, second, id, "Receipts", None).await.unwrap();
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn label_names_are_unique_in_a_mailbox_ignoring_case(db: PgPool) {
    let db = acting(db).await;
    let workspace = workspace(&db).await;
    let mailbox = mailbox(&db, workspace).await;
    try_label(&db, mailbox, Uuid::now_v7(), "Receipts", None)
        .await
        .unwrap();

    let result = try_label(&db, mailbox, Uuid::now_v7(), "RECEIPTS", None).await;

    assert_eq!(refusal(result), Refused::Unique);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_mailbox_has_one_label_for_each_system_role(db: PgPool) {
    let db = acting(db).await;
    let workspace = workspace(&db).await;
    let mailbox = mailbox(&db, workspace).await;
    try_label(&db, mailbox, Uuid::now_v7(), "Inbox", Some("inbox"))
        .await
        .unwrap();

    let result = try_label(&db, mailbox, Uuid::now_v7(), "Inbox 2", Some("inbox")).await;

    assert_eq!(refusal(result), Refused::Unique);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_label_role_is_one_of_the_system_labels(db: PgPool) {
    let db = acting(db).await;
    let workspace = workspace(&db).await;
    let mailbox = mailbox(&db, workspace).await;

    let result = try_label(&db, mailbox, Uuid::now_v7(), "Snoozed", Some("snoozed")).await;

    assert_eq!(refusal(result), Refused::Check);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_system_label_cant_be_renamed_or_deleted_but_goes_with_its_mailbox(db: PgPool) {
    let db = acting(db).await;
    let workspace = workspace(&db).await;
    let mailbox = mailbox(&db, workspace).await;
    for role in ["inbox", "archive", "sent", "drafts", "junk", "trash"] {
        let id = Uuid::now_v7();
        try_label(&db, mailbox, id, role, Some(role)).await.unwrap();

        for change in [
            "UPDATE labels SET name = 'Old mail' WHERE id = $1",
            "UPDATE labels SET role = NULL WHERE id = $1",
            "DELETE FROM labels WHERE id = $1",
        ] {
            let result = sqlx::query(change).bind(id).execute(&db).await;
            assert_eq!(refusal(result), Refused::Restrict, "{role}: {change}");
        }
        // As when the server gives it a new version.
        sqlx::query("UPDATE labels SET version = 2 WHERE id = $1")
            .bind(id)
            .execute(&db)
            .await
            .unwrap();
    }
    let own = Uuid::now_v7();
    try_label(&db, mailbox, own, "Receipts", None)
        .await
        .unwrap();
    for change in [
        "UPDATE labels SET name = 'Bills' WHERE id = $1",
        "DELETE FROM labels WHERE id = $1",
    ] {
        sqlx::query(change).bind(own).execute(&db).await.unwrap();
    }

    sqlx::query("DELETE FROM mailboxes WHERE id = $1")
        .bind(mailbox)
        .execute(&db)
        .await
        .unwrap();

    assert_eq!(count(&db, "SELECT count(*) FROM labels").await, 0);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_message_cannot_carry_a_label_from_another_mailbox(db: PgPool) {
    let db = acting(db).await;
    let workspace = workspace(&db).await;
    let home = mailbox(&db, workspace).await;
    let away = mailbox(&db, workspace).await;
    let thread = thread(&db, home).await;
    let message = try_message(&db, home, thread, None, "hello").await.unwrap();
    let label = Uuid::now_v7();
    try_label(&db, away, label, "Receipts", None).await.unwrap();

    let result = try_put_label(&db, home, message, label).await;

    assert_eq!(refusal(result), Refused::ForeignKey);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_message_cannot_join_a_thread_in_another_mailbox(db: PgPool) {
    let db = acting(db).await;
    let workspace = workspace(&db).await;
    let home = mailbox(&db, workspace).await;
    let away = mailbox(&db, workspace).await;
    let other_thread = thread(&db, away).await;

    let result = try_message(&db, home, other_thread, None, "hello").await;

    assert_eq!(refusal(result), Refused::ForeignKey);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn an_exact_copy_of_a_message_is_stored_once(db: PgPool) {
    let db = acting(db).await;
    let workspace = workspace(&db).await;
    let mailbox = mailbox(&db, workspace).await;
    let thread = thread(&db, mailbox).await;
    try_message(&db, mailbox, thread, Some("<a@example.org>"), "hello")
        .await
        .unwrap();

    let result = try_message(&db, mailbox, thread, Some("<a@example.org>"), "hello").await;

    assert_eq!(refusal(result), Refused::Unique);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_copy_that_differs_is_kept_even_with_the_same_message_id(db: PgPool) {
    let db = acting(db).await;
    let workspace = workspace(&db).await;
    let mailbox = mailbox(&db, workspace).await;
    let thread = thread(&db, mailbox).await;
    try_message(&db, mailbox, thread, Some("<a@example.org>"), "hello")
        .await
        .unwrap();

    try_message(
        &db,
        mailbox,
        thread,
        Some("<a@example.org>"),
        "hello\r\n-- list footer",
    )
    .await
    .unwrap();
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn an_exact_copy_without_a_message_id_is_stored_once(db: PgPool) {
    let db = acting(db).await;
    let workspace = workspace(&db).await;
    let mailbox = mailbox(&db, workspace).await;
    let thread = thread(&db, mailbox).await;
    try_message(&db, mailbox, thread, None, "hello")
        .await
        .unwrap();

    let result = try_message(&db, mailbox, thread, None, "hello").await;

    assert_eq!(refusal(result), Refused::Unique);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn deleting_a_mailbox_deletes_everything_in_it(db: PgPool) {
    let db = acting(db).await;
    let workspace = workspace(&db).await;
    let mailbox = mailbox(&db, workspace).await;
    let thread = thread(&db, mailbox).await;
    let message = try_message(&db, mailbox, thread, None, "hello")
        .await
        .unwrap();
    let label = Uuid::now_v7();
    try_label(&db, mailbox, label, "Receipts", None)
        .await
        .unwrap();
    try_put_label(&db, mailbox, message, label).await.unwrap();
    sqlx::query(
        "INSERT INTO deletion_markers (mailbox_id, kind, id, version) VALUES ($1, 'message', $2, 2)",
    )
    .bind(mailbox)
    .bind(Uuid::now_v7())
    .execute(&db)
    .await
    .unwrap();

    sqlx::query("DELETE FROM mailboxes WHERE id = $1")
        .bind(mailbox)
        .execute(&db)
        .await
        .unwrap();

    for table in [
        "SELECT count(*) FROM threads",
        "SELECT count(*) FROM messages",
        "SELECT count(*) FROM labels",
        "SELECT count(*) FROM message_labels",
        "SELECT count(*) FROM deletion_markers",
    ] {
        assert_eq!(count(&db, table).await, 0, "{table}");
    }
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_workspace_with_mailboxes_cannot_be_deleted(db: PgPool) {
    let db = acting(db).await;
    let workspace = workspace(&db).await;
    mailbox(&db, workspace).await;

    let result = sqlx::query("DELETE FROM workspaces WHERE id = $1")
        .bind(workspace)
        .execute(&db)
        .await;

    assert_eq!(refusal(result), Refused::ForeignKey);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_mailbox_that_addresses_deliver_into_cannot_be_deleted(db: PgPool) {
    let db = acting(db).await;
    let workspace = workspace(&db).await;
    let domain = domain(&db, workspace, "example.com").await;
    let mailbox = mailbox(&db, workspace).await;
    try_address(&db, workspace, domain, mailbox, "joel", true)
        .await
        .unwrap();

    let result = sqlx::query("DELETE FROM mailboxes WHERE id = $1")
        .bind(mailbox)
        .execute(&db)
        .await;

    assert_eq!(refusal(result), Refused::ForeignKey);
}

/// Gives a Domain its Required addresses, as becoming Verified does.
async fn create_required_addresses(db: &PgPool, domain: Uuid) {
    sqlx::query("SELECT create_required_addresses($1)")
        .bind(domain)
        .execute(db)
        .await
        .unwrap();
}

/// The Domain's Addresses, by name: their Mailbox, whether each is Primary,
/// and whether each is Required.
async fn addresses_at(db: &PgPool, domain: Uuid) -> Vec<(String, Uuid, bool, bool)> {
    sqlx::query_as(
        "SELECT local_part, mailbox_id, is_primary, required FROM addresses
         WHERE domain_id = $1 ORDER BY local_part",
    )
    .bind(domain)
    .fetch_all(db)
    .await
    .unwrap()
}

async fn address_id(db: &PgPool, domain: Uuid, local_part: &str) -> Uuid {
    sqlx::query_scalar("SELECT id FROM addresses WHERE domain_id = $1 AND local_part = $2")
        .bind(domain)
        .bind(local_part)
        .fetch_one(db)
        .await
        .unwrap()
}

/// Asserts the database refused it to keep a Required address.
fn refused_to_keep_required(result: Result<impl std::fmt::Debug, sqlx::Error>) {
    let error = result.expect_err("the database accepted it");
    let code = error.as_database_error().expect("a database error").code();
    assert_eq!(code.as_deref(), Some("23001"), "{error}");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn required_addresses_go_to_the_mailbox_of_the_domain_s_oldest_address(db: PgPool) {
    let db = acting(db).await;
    let workspace = workspace(&db).await;
    let domain = domain(&db, workspace, "example.com").await;
    // The Workspace's oldest Mailbox holds no Address at this Domain.
    mailbox(&db, workspace).await;
    let joel = mailbox(&db, workspace).await;
    let ann = mailbox(&db, workspace).await;
    try_address(&db, workspace, domain, joel, "joel", true)
        .await
        .unwrap();
    try_address(&db, workspace, domain, ann, "ann", true)
        .await
        .unwrap();

    create_required_addresses(&db, domain).await;

    assert_eq!(
        addresses_at(&db, domain).await,
        [
            ("abuse".to_owned(), joel, false, true),
            ("ann".to_owned(), ann, true, false),
            ("joel".to_owned(), joel, true, false),
            ("postmaster".to_owned(), joel, false, true),
        ]
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn with_no_address_at_the_domain_they_go_to_the_oldest_mailbox_not_as_primary(db: PgPool) {
    let db = acting(db).await;
    let workspace = workspace(&db).await;
    let domain = domain(&db, workspace, "example.com").await;
    let oldest = mailbox(&db, workspace).await;
    mailbox(&db, workspace).await;

    create_required_addresses(&db, domain).await;

    assert_eq!(
        addresses_at(&db, domain).await,
        [
            ("abuse".to_owned(), oldest, false, true),
            ("postmaster".to_owned(), oldest, false, true),
        ]
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn an_existing_postmaster_address_becomes_required_where_it_is(db: PgPool) {
    let db = acting(db).await;
    let workspace = workspace(&db).await;
    let domain = domain(&db, workspace, "example.com").await;
    let joel = mailbox(&db, workspace).await;
    let staff = mailbox(&db, workspace).await;
    try_address(&db, workspace, domain, joel, "joel", true)
        .await
        .unwrap();
    try_address(&db, workspace, domain, staff, "postmaster", true)
        .await
        .unwrap();

    create_required_addresses(&db, domain).await;
    // Again, as the migration may for a Domain that has them.
    create_required_addresses(&db, domain).await;

    assert_eq!(
        addresses_at(&db, domain).await,
        [
            ("abuse".to_owned(), joel, false, true),
            ("joel".to_owned(), joel, true, false),
            ("postmaster".to_owned(), staff, true, true),
        ]
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_required_address_is_deleted_only_with_its_domain(db: PgPool) {
    let db = acting(db).await;
    let workspace = workspace(&db).await;
    let domain = domain(&db, workspace, "example.com").await;
    mailbox(&db, workspace).await;
    create_required_addresses(&db, domain).await;

    let result = sqlx::query("DELETE FROM addresses WHERE local_part = 'abuse'")
        .execute(&db)
        .await;
    refused_to_keep_required(result);

    let mut tx = db.begin().await.unwrap();
    for statement in [
        "DELETE FROM addresses WHERE domain_id = $1",
        "DELETE FROM domains WHERE id = $1",
    ] {
        sqlx::query(statement)
            .bind(domain)
            .execute(&mut *tx)
            .await
            .unwrap();
    }
    tx.commit().await.unwrap();
    assert_eq!(count(&db, "SELECT count(*) FROM addresses").await, 0);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_required_address_moves_between_mailboxes_but_keeps_its_name(db: PgPool) {
    let db = acting(db).await;
    let home = workspace(&db).await;
    let away = workspace(&db).await;
    let domain = domain(&db, home, "example.com").await;
    mailbox(&db, home).await;
    let other = mailbox(&db, home).await;
    let elsewhere = mailbox(&db, away).await;
    create_required_addresses(&db, domain).await;
    let abuse = address_id(&db, domain, "abuse").await;
    let move_to = |mailbox: Uuid| {
        sqlx::query("UPDATE addresses SET mailbox_id = $2 WHERE id = $1")
            .bind(abuse)
            .bind(mailbox)
            .execute(&db)
    };

    move_to(other).await.unwrap();
    assert_eq!(refusal(move_to(elsewhere).await), Refused::ForeignKey);

    for change in [
        "UPDATE addresses SET required = false WHERE id = $1",
        "UPDATE addresses SET local_part = 'abuse-reports' WHERE id = $1",
    ] {
        let result = sqlx::query(change).bind(abuse).execute(&db).await;
        refused_to_keep_required(result);
    }
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn only_postmaster_and_abuse_can_be_required(db: PgPool) {
    let db = acting(db).await;
    let workspace = workspace(&db).await;
    let domain = domain(&db, workspace, "example.com").await;
    let mailbox = mailbox(&db, workspace).await;
    let joel = try_address(&db, workspace, domain, mailbox, "joel", true)
        .await
        .unwrap();

    let result = sqlx::query("UPDATE addresses SET required = true WHERE id = $1")
        .bind(joel)
        .execute(&db)
        .await;

    assert_eq!(refusal(result), Refused::Check);
}

/// A Message-ID header far longer than anything Postgres can index directly,
/// and random enough that it doesn't compress small.
fn huge_message_id() -> String {
    let id: String = (0..300)
        .map(|_| Uuid::now_v7().simple().to_string())
        .collect();
    format!("<{id}@example.org>")
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_message_with_a_huge_message_id_is_stored(db: PgPool) {
    let db = acting(db).await;
    let workspace = workspace(&db).await;
    let mailbox = mailbox(&db, workspace).await;
    let thread = thread(&db, mailbox).await;

    try_message(&db, mailbox, thread, Some(&huge_message_id()), "hello")
        .await
        .unwrap();
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn an_exact_copy_with_a_huge_message_id_is_stored_once(db: PgPool) {
    let db = acting(db).await;
    let workspace = workspace(&db).await;
    let mailbox = mailbox(&db, workspace).await;
    let thread = thread(&db, mailbox).await;
    let message_id = huge_message_id();
    try_message(&db, mailbox, thread, Some(&message_id), "hello")
        .await
        .unwrap();

    let result = try_message(&db, mailbox, thread, Some(&message_id), "hello").await;

    assert_eq!(refusal(result), Refused::Unique);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_label_name_is_at_most_255_characters(db: PgPool) {
    let db = acting(db).await;
    let workspace = workspace(&db).await;
    let mailbox = mailbox(&db, workspace).await;
    try_label(&db, mailbox, Uuid::now_v7(), &"é".repeat(255), None)
        .await
        .unwrap();

    let result = try_label(&db, mailbox, Uuid::now_v7(), &"a".repeat(256), None).await;

    assert_eq!(refusal(result), Refused::Check);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_domain_name_is_at_most_253_characters(db: PgPool) {
    let db = acting(db).await;
    let workspace = workspace(&db).await;
    let name = format!("{}.com", "a".repeat(250));

    let result = try_domain(&db, workspace, &name, "unverified").await;

    assert_eq!(refusal(result), Refused::Check);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn the_part_of_an_address_before_the_at_is_at_most_64_characters(db: PgPool) {
    let db = acting(db).await;
    let workspace = workspace(&db).await;
    let domain = domain(&db, workspace, "example.com").await;
    let mailbox = mailbox(&db, workspace).await;

    let result = try_address(&db, workspace, domain, mailbox, &"a".repeat(65), true).await;

    assert_eq!(refusal(result), Refused::Check);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_sign_in_address_is_at_most_254_characters(db: PgPool) {
    let db = acting(db).await;
    let address = format!("joel@{}.com", "a".repeat(246));

    let result = try_user(&db, &address).await;

    assert_eq!(refusal(result), Refused::Check);
}

/// Unique text indexes depend on how text sorts and lowercases. Postgres's own
/// `builtin` locale fixes those rules; the operating system's locale can change
/// them in an upgrade and quietly corrupt the indexes.
#[sqlx::test(migrator = "MIGRATOR")]
async fn text_rules_come_from_postgres_not_the_operating_system(db: PgPool) {
    let db = acting(db).await;
    let (provider, locale): (String, Option<String>) = sqlx::query_as(
        "SELECT datlocprovider::text, datlocale FROM pg_database WHERE datname = current_database()",
    )
    .fetch_one(&db)
    .await
    .unwrap();

    assert_eq!(
        (provider.as_str(), locale.as_deref()),
        ("b", Some("C.UTF-8"))
    );
}
