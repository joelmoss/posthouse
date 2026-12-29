//! Nudges over the live connection (docs/specs/sync-protocol.md, section 8).

mod common;

use common::live::{self, *};
use common::mail::*;
use common::*;
use posthouse_server::db::MIGRATOR;
use serde_json::json;
use sqlx::PgPool;

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_device_hears_of_new_mail_in_a_mailbox_its_user_can_open(db: PgPool) {
    let (_, joel, token) = signed_in_user(&db).await;
    let joels = own_mailbox(&db, joel).await;
    let server = server(&db).await;
    let mut socket = connect(&server, &token).await;

    label(&db, joels, "Inbox", Some("inbox")).await;

    assert_eq!(
        next_nudge(&mut socket).await,
        json!({ "type": "mailbox", "mailbox_id": joels, "version": 1 })
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_device_hears_nothing_of_mailboxes_its_user_cant_open(db: PgPool) {
    let (_, joel, token) = signed_in_user(&db).await;
    let household = workspace(&db, "Moss household").await;
    member(&db, household, joel).await;
    let not_his = mailbox(&db, household).await;
    let server = server(&db).await;
    let mut socket = connect(&server, &token).await;

    label(&db, not_his, "Inbox", Some("inbox")).await;

    assert_quiet(&mut socket).await;
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn joining_a_workspace_nudges_me(db: PgPool) {
    let (_, joel, token) = signed_in_user(&db).await;
    let household = workspace(&db, "Moss household").await;
    let server = server(&db).await;
    let mut socket = connect(&server, &token).await;

    member(&db, household, joel).await;

    assert_eq!(next_nudge(&mut socket).await, json!({ "type": "me" }));
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn being_given_a_mailbox_nudges_me(db: PgPool) {
    let (_, joel, token) = signed_in_user(&db).await;
    let household = workspace(&db, "Moss household").await;
    member(&db, household, joel).await;
    let joels = mailbox(&db, household).await;
    let server = server(&db).await;
    let mut socket = connect(&server, &token).await;

    give_access(&db, household, joels, joel).await;

    assert_eq!(next_nudge(&mut socket).await, json!({ "type": "me" }));
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn losing_a_mailbox_nudges_me_and_ends_its_nudges(db: PgPool) {
    let (_, joel, token) = signed_in_user(&db).await;
    let joels = own_mailbox(&db, joel).await;
    let server = server(&db).await;
    let mut socket = connect(&server, &token).await;

    sqlx::query("DELETE FROM mailbox_access WHERE mailbox_id = $1 AND user_id = $2")
        .bind(joels)
        .bind(joel)
        .execute(&mut setup(&db).await)
        .await
        .unwrap();
    assert_eq!(next_nudge(&mut socket).await, json!({ "type": "me" }));
    label(&db, joels, "Inbox", Some("inbox")).await;

    assert_quiet(&mut socket).await;
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn leaving_a_workspace_nudges_me(db: PgPool) {
    let (_, joel, token) = signed_in_user(&db).await;
    let household = workspace(&db, "Moss household").await;
    member(&db, household, joel).await;
    let server = server(&db).await;
    let mut socket = connect(&server, &token).await;

    sqlx::query("DELETE FROM workspace_members WHERE workspace_id = $1 AND user_id = $2")
        .bind(household)
        .bind(joel)
        .execute(&mut setup(&db).await)
        .await
        .unwrap();

    assert_eq!(next_nudge(&mut socket).await, json!({ "type": "me" }));
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_new_primary_address_nudges_me_for_everyone_who_can_open_the_mailbox(db: PgPool) {
    let (_, joel, token) = signed_in_user(&db).await;
    let household = workspace(&db, "Moss household").await;
    member(&db, household, joel).await;
    let shared = mailbox(&db, household).await;
    give_access(&db, household, shared, joel).await;
    let server = server(&db).await;
    let (alice, alices_token) = live::other_user(&db, &server, "alice@example.net").await;
    member(&db, household, alice).await;
    give_access(&db, household, shared, alice).await;
    let mut joels_socket = connect(&server, &token).await;
    let mut alices_socket = connect(&server, &alices_token).await;

    primary_address(&db, household, shared, "family@example.com").await;

    assert_eq!(next_nudge(&mut joels_socket).await, json!({ "type": "me" }));
    assert_eq!(
        next_nudge(&mut alices_socket).await,
        json!({ "type": "me" })
    );
}

/// `/v1/me` lists every Address, not only the primary one.
#[sqlx::test(migrator = "MIGRATOR")]
async fn any_address_nudges_me_as_it_comes_moves_or_goes(db: PgPool) {
    let (_, joel, token) = signed_in_user(&db).await;
    let household = workspace(&db, "Moss household").await;
    member(&db, household, joel).await;
    let from = mailbox(&db, household).await;
    give_access(&db, household, from, joel).await;
    primary_address(&db, household, from, "family@example.com").await;
    let to = mailbox(&db, household).await;
    let server = server(&db).await;
    let (alice, alices_token) = live::other_user(&db, &server, "alice@example.net").await;
    member(&db, household, alice).await;
    give_access(&db, household, to, alice).await;
    let mut joels_socket = connect(&server, &token).await;
    let mut alices_socket = connect(&server, &alices_token).await;
    let me = json!({ "type": "me" });

    let added = "INSERT INTO addresses (workspace_id, domain_id, mailbox_id, local_part)
         SELECT workspace_id, domain_id, mailbox_id, 'shop' FROM addresses WHERE mailbox_id = $1";
    let add = sqlx::query(added).bind(from);
    add.execute(&mut setup(&db).await).await.unwrap();
    assert_eq!(next_nudge(&mut joels_socket).await, me);

    let moved = "UPDATE addresses SET mailbox_id = $1 WHERE local_part = 'shop'";
    let change = sqlx::query(moved).bind(to);
    change.execute(&mut setup(&db).await).await.unwrap();
    assert_eq!(next_nudge(&mut joels_socket).await, me);
    // The first she hears of it, so the one before wasn't for her.
    assert_eq!(next_nudge(&mut alices_socket).await, me);

    let removed = "DELETE FROM addresses WHERE local_part = 'shop'";
    let remove = sqlx::query(removed);
    remove.execute(&mut setup(&db).await).await.unwrap();
    assert_eq!(next_nudge(&mut alices_socket).await, me);
    assert_quiet(&mut joels_socket).await;
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_change_to_one_user_nudges_no_one_else(db: PgPool) {
    let (_, _, token) = signed_in_user(&db).await;
    let household = workspace(&db, "Moss household").await;
    let server = server(&db).await;
    let (alice, _) = live::other_user(&db, &server, "alice@example.net").await;
    let mut socket = connect(&server, &token).await;

    member(&db, household, alice).await;

    assert_quiet(&mut socket).await;
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn signing_out_closes_the_devices_socket(db: PgPool) {
    let (_, _, token) = signed_in_user(&db).await;
    let server = server(&db).await;
    let other_device = live::sign_in(&server, ADDRESS).await;
    let mut socket = connect(&server, &token).await;
    let mut other_socket = connect(&server, &other_device).await;

    let response = post_signed_in(&server.app, "/v1/auth/sign-out", &token).await;
    assert!(response.status.is_success(), "{}", response.body);

    assert_eq!(close_code(&mut socket).await, 4001);
    assert_quiet(&mut other_socket).await;
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn the_socket_closes_when_its_access_token_expires(db: PgPool) {
    let (_, _, token) = signed_in_user(&db).await;
    sqlx::query("UPDATE access_tokens SET expires_at = now() + interval '2 seconds'")
        .execute(&mut setup(&db).await)
        .await
        .unwrap();
    let server = server(&db).await;
    let mut socket = connect(&server, &token).await;

    assert_eq!(close_code(&mut socket).await, 4001);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_bad_access_token_is_refused_before_the_socket_opens(db: PgPool) {
    let server = server(&db).await;

    let refused = try_connect(&server, "pha_not-a-real-token").await;

    match refused {
        Err(tokio_tungstenite::tungstenite::Error::Http(response)) => {
            assert_eq!(response.status(), axum::http::StatusCode::UNAUTHORIZED);
        }
        Err(error) => panic!("refused, but not as unauthorized: {error}"),
        Ok(_) => panic!("the socket opened"),
    }
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_second_socket_from_a_device_closes_its_first(db: PgPool) {
    let (_, joel, token) = signed_in_user(&db).await;
    let joels = own_mailbox(&db, joel).await;
    let server = server(&db).await;
    let mut first = connect(&server, &token).await;

    let mut second = connect(&server, &token).await;

    assert_eq!(close_code(&mut first).await, 1000);
    label(&db, joels, "Inbox", Some("inbox")).await;
    assert_eq!(next_nudge(&mut second).await["version"], 1);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_socket_the_app_closed_doesnt_take_its_devices_next_one(db: PgPool) {
    let (_, joel, token) = signed_in_user(&db).await;
    let joels = own_mailbox(&db, joel).await;
    let server = server(&db).await;
    let mut first = connect(&server, &token).await;
    let mut second = connect(&server, &token).await;
    assert_eq!(close_code(&mut first).await, 1000);

    drop(first);
    tokio::time::sleep(PING).await;
    label(&db, joels, "Inbox", Some("inbox")).await;

    assert_eq!(next_nudge(&mut second).await["version"], 1);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn losing_the_nudge_listener_closes_every_socket(db: PgPool) {
    let (_, _, token) = signed_in_user(&db).await;
    let server = server(&db).await;
    let other_device = live::sign_in(&server, ADDRESS).await;
    let mut socket = connect(&server, &token).await;
    let mut other_socket = connect(&server, &other_device).await;

    let ended: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM pg_stat_activity, pg_terminate_backend(pid)
         WHERE datname = current_database() AND query LIKE 'LISTEN%'",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(ended, 1, "the listener's session");

    assert_eq!(close_code(&mut socket).await, 1012);
    assert_eq!(close_code(&mut other_socket).await, 1012);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn the_server_pings_every_socket_while_it_is_open(db: PgPool) {
    let (_, _, token) = signed_in_user(&db).await;
    let server = server(&db).await;
    let mut socket = connect(&server, &token).await;

    let pings = pings_within(&mut socket, PING * 5 + PING / 2).await;

    assert!(pings >= 3, "{pings} pings");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn the_server_ignores_what_an_app_says(db: PgPool) {
    let (_, joel, token) = signed_in_user(&db).await;
    let joels = own_mailbox(&db, joel).await;
    let server = server(&db).await;
    let mut socket = connect(&server, &token).await;

    say(&mut socket, "hello").await;
    label(&db, joels, "Inbox", Some("inbox")).await;

    assert_eq!(next_nudge(&mut socket).await["version"], 1);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_socket_that_stops_answering_pings_is_closed(db: PgPool) {
    let (_, _, token) = signed_in_user(&db).await;
    let server = server(&db).await;
    let mut socket = connect(&server, &token).await;

    // Reading nothing, it answers no pings.
    tokio::time::sleep(PING * 5).await;

    assert_ends(&mut socket).await;
}
