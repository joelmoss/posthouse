//! A Mailbox's changes since a version (docs/specs/sync-protocol.md,
//! section 4).

mod common;

use axum::Router;
use axum::http::StatusCode;
use common::mail::*;
use common::*;
use posthouse_server::db::MIGRATOR;
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

async fn changes(app: &Router, token: &str, mailbox: Uuid, query: &str) -> Response {
    get_signed_in(
        app,
        &format!("/v1/mailboxes/{mailbox}/changes?{query}"),
        token,
    )
    .await
}

fn ids(page: &Value, list: &str) -> Vec<String> {
    page[list]
        .as_array()
        .unwrap()
        .iter()
        .map(|object| object["id"].as_str().unwrap().to_owned())
        .collect()
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn nothing_changed_is_one_empty_last_page(db: PgPool) {
    let (app, joel, token) = signed_in_user(&db).await;
    let mailbox = own_mailbox(&db, joel).await;
    label(&db, mailbox, "Inbox", Some("inbox")).await;

    let response = changes(&app, &token, mailbox, "since=1").await;

    assert_eq!(response.status, StatusCode::OK, "{}", response.body);
    assert_eq!(
        response.body,
        json!({ "labels": [], "messages": [], "deleted": [], "next_cursor": null, "version": 1 })
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn changes_hold_the_latest_state_of_each_object_once_and_deletion_markers(db: PgPool) {
    let (app, joel, token) = signed_in_user(&db).await;
    let mailbox = own_mailbox(&db, joel).await;
    let inbox = label(&db, mailbox, "Inbox", Some("inbox")).await;
    let read_later = message(&db, mailbox, "Read later", "2026-12-01T08:00:00Z", &[inbox]).await;
    let deleted = message(&db, mailbox, "Deleted", "2026-12-01T09:00:00Z", &[inbox]).await;
    mark_read(&db, mailbox, read_later).await;
    delete_message(&db, mailbox, deleted).await;

    // The Device had seen the Inbox, at version 1.
    let response = changes(&app, &token, mailbox, "since=1").await;

    assert_eq!(response.status, StatusCode::OK, "{}", response.body);
    let page = &response.body;
    assert_eq!(page["labels"], json!([]));
    assert_eq!(ids(page, "messages"), [read_later.to_string()]);
    assert_eq!(page["messages"][0]["version"], 4);
    assert_eq!(page["messages"][0]["flags"], json!(["read"]));
    assert_eq!(
        page["deleted"],
        json!([{ "kind": "message", "id": deleted, "version": 5 }])
    );
    assert_eq!(page["version"], 5);
    assert_eq!(page["next_cursor"], json!(null));
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn changed_labels_come_before_any_message(db: PgPool) {
    let (app, joel, token) = signed_in_user(&db).await;
    let mailbox = own_mailbox(&db, joel).await;
    let clients = label(&db, mailbox, "Clients", None).await;
    many_messages(&db, mailbox, 500).await;
    let first = sqlx::query_scalar::<_, Uuid>("SELECT min(id::text)::uuid FROM messages")
        .fetch_one(&db)
        .await
        .unwrap();
    add_label(&db, mailbox, first, clients).await;
    // Renamed after the Message got it, so its version is the higher.
    rename_label(&db, mailbox, clients, "Work/Clients").await;

    let page = changes(&app, &token, mailbox, "since=0").await.body;

    assert_eq!(ids(&page, "labels"), [clients.to_string()]);
    assert_eq!(page["labels"][0]["name"], "Work/Clients");
    assert_eq!(page["messages"].as_array().unwrap().len(), 499);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn pages_stop_at_the_version_of_the_first_page(db: PgPool) {
    let (app, joel, token) = signed_in_user(&db).await;
    let mailbox = own_mailbox(&db, joel).await;
    many_messages(&db, mailbox, 501).await;

    let first = changes(&app, &token, mailbox, "since=0").await.body;
    // Changes while the Device pages through.
    let inbox = label(&db, mailbox, "Inbox", Some("inbox")).await;
    let late = message(&db, mailbox, "Late", "2026-12-03T10:00:00Z", &[inbox]).await;
    let cursor = first["next_cursor"].as_str().expect("a next page");
    let last = changes(&app, &token, mailbox, &format!("since=0&cursor={cursor}"))
        .await
        .body;
    let next = changes(&app, &token, mailbox, "since=1").await.body;

    assert_eq!(first["messages"].as_array().unwrap().len(), 500);
    assert_eq!(first["version"], json!(null));
    assert_eq!(last["messages"].as_array().unwrap().len(), 1);
    assert_eq!(last["labels"], json!([]));
    assert_eq!(last["next_cursor"], json!(null));
    assert_eq!(last["version"], 1, "the version of the first page");
    assert_eq!(ids(&next, "labels"), [inbox.to_string()]);
    assert_eq!(ids(&next, "messages"), [late.to_string()]);
    assert_eq!(next["version"], 3);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_device_too_far_behind_or_ahead_must_resync(db: PgPool) {
    let (app, joel, token) = signed_in_user(&db).await;
    let mailbox = own_mailbox(&db, joel).await;
    for subject in ["One", "Two", "Three"] {
        message(&db, mailbox, subject, "2026-12-01T08:00:00Z", &[]).await;
    }
    // Deletion markers up to version 2 have been cleaned out.
    sqlx::query("UPDATE mailboxes SET pruned_through = 2")
        .execute(&mut setup(&db).await)
        .await
        .unwrap();

    let behind = changes(&app, &token, mailbox, "since=1").await;
    let ahead = changes(&app, &token, mailbox, "since=4").await;
    let in_step = changes(&app, &token, mailbox, "since=2").await;

    for response in [behind, ahead] {
        assert_eq!(response.status, StatusCode::GONE);
        assert_eq!(response.problem(), "changes-expired");
        assert_eq!(response.body["title"], "Too far behind to sync changes");
    }
    assert_eq!(
        changes(&app, &token, mailbox, "since=1").await.body["detail"],
        "This Mailbox keeps changes back to version 2; resync it."
    );
    assert_eq!(in_step.status, StatusCode::OK, "{}", in_step.body);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_bad_since_or_cursor_is_a_bad_request(db: PgPool) {
    let (app, joel, token) = signed_in_user(&db).await;
    let mailbox = own_mailbox(&db, joel).await;
    many_messages(&db, mailbox, 501).await;
    let first = changes(&app, &token, mailbox, "since=0").await.body;
    let cursor = first["next_cursor"].as_str().unwrap();

    for query in [
        "".to_owned(),
        "since=1&since=2".to_owned(),
        "since=-1".to_owned(),
        "since=%2B1".to_owned(),
        "since=one".to_owned(),
        "since=0&cursor=not-ours".to_owned(),
        "since=0&history=not-one".to_owned(),
        // A cursor issued for another `since`.
        format!("since=1&cursor={cursor}"),
    ] {
        let response = changes(&app, &token, mailbox, &query).await;

        assert_eq!(response.status, StatusCode::BAD_REQUEST, "{query}");
        assert_eq!(response.problem(), "bad-request", "{query}");
    }
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_mailbox_the_user_cannot_open_is_not_found_whatever_the_since(db: PgPool) {
    let (app, joel, token) = signed_in_user(&db).await;
    own_mailbox(&db, joel).await;
    let elsewhere = workspace(&db, "Elsewhere").await;
    let foreign = mailbox(&db, elsewhere).await;

    for path in [
        format!("/v1/mailboxes/{foreign}/changes"),
        format!("/v1/mailboxes/{foreign}/changes?since=one"),
        "/v1/mailboxes/not-a-uuid/changes".to_owned(),
    ] {
        let response = get_signed_in(&app, &path, &token).await;

        assert_eq!(response.problem(), "not-found", "{path}");
    }
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_cursor_from_another_mailbox_is_a_bad_request(db: PgPool) {
    let (app, joel, token) = signed_in_user(&db).await;
    let first = own_mailbox(&db, joel).await;
    let second = own_mailbox(&db, joel).await;
    many_messages(&db, first, 501).await;
    many_messages(&db, second, 501).await;
    let page = changes(&app, &token, first, "since=0").await.body;
    let cursor = page["next_cursor"].as_str().unwrap();

    let response = changes(&app, &token, second, &format!("since=0&cursor={cursor}")).await;

    assert_eq!(response.problem(), "bad-request");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_device_paging_through_a_restored_mailbox_must_resync(db: PgPool) {
    let (app, joel, token) = signed_in_user(&db).await;
    let mailbox = own_mailbox(&db, joel).await;
    many_messages(&db, mailbox, 501).await;
    many_messages(&db, mailbox, 1).await;
    let page = changes(&app, &token, mailbox, "since=0").await.body;
    let cursor = page["next_cursor"].as_str().unwrap();
    // Restored from a backup taken before the last write.
    sqlx::query("UPDATE mailboxes SET version = 1 WHERE id = $1")
        .bind(mailbox)
        .execute(&mut setup(&db).await)
        .await
        .unwrap();

    let response = changes(&app, &token, mailbox, &format!("since=0&cursor={cursor}")).await;

    assert_eq!(response.status, StatusCode::GONE);
    assert_eq!(response.problem(), "changes-expired");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_version_from_before_a_restore_must_resync_however_far_the_mailbox_has_moved_on(
    db: PgPool,
) {
    let (app, joel, token) = signed_in_user(&db).await;
    let mailbox = own_mailbox(&db, joel).await;
    many_messages(&db, mailbox, 501).await;
    let before = history(&db).await;
    let since_0 = format!("since=0&history={before}");
    let page = changes(&app, &token, mailbox, &since_0).await.body;
    let cursor = page["next_cursor"].as_str().unwrap();

    restore(&db).await;
    message(&db, mailbox, "New", "2026-12-04T10:00:00Z", &[]).await;

    // The versions are all in range: only the history gives them away.
    for query in [
        format!("since=1&history={before}"),
        format!("since=2&history={before}"),
        format!("{since_0}&cursor={cursor}"),
    ] {
        let response = changes(&app, &token, mailbox, &query).await;

        assert_eq!(response.status, StatusCode::GONE, "{query}");
        assert_eq!(response.problem(), "changes-expired", "{query}");
    }

    let after = get_signed_in(&app, "/v1/me", &token).await.body["history"].clone();
    let labels = get_signed_in(&app, &format!("/v1/mailboxes/{mailbox}/labels"), &token).await;
    assert_ne!(after, json!(before));
    assert_eq!(labels.body["history"], after);
    let query = format!("since=1&history={}", after.as_str().unwrap());
    let response = changes(&app, &token, mailbox, &query).await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.body);
    assert_eq!(response.body["messages"][0]["subject"], "New");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_label_renamed_while_the_device_pages_through_labels_is_still_sent(db: PgPool) {
    let (app, joel, token) = signed_in_user(&db).await;
    let mailbox = own_mailbox(&db, joel).await;
    let labels = many_labels(&db, mailbox, 501).await;
    let mut ordered = labels.clone();
    ordered.sort();
    // The Label that falls on the second page.
    let last = *ordered.last().unwrap();
    let filed = message(&db, mailbox, "Filed", "2026-12-01T08:00:00Z", &[last]).await;
    let first = changes(&app, &token, mailbox, "since=0").await.body;
    let cursor = first["next_cursor"].as_str().unwrap();
    rename_label(&db, mailbox, last, "Renamed").await;

    let second = changes(&app, &token, mailbox, &format!("since=0&cursor={cursor}"))
        .await
        .body;

    assert_eq!(ids(&second, "labels"), [last.to_string()]);
    assert_eq!(second["labels"][0]["name"], "Renamed");
    assert_eq!(ids(&second, "messages"), [filed.to_string()]);
    assert_eq!(second["version"], 2);
}
