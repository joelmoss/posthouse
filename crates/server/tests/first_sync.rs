//! A Device's first sync of a Mailbox: its Labels, then its Messages newest
//! first (docs/specs/sync-protocol.md, section 5).

mod common;

use axum::http::StatusCode;
use common::mail::*;
use common::*;
use posthouse_server::db::MIGRATOR;
use serde_json::{Value, json};
use sqlx::PgPool;
use std::collections::HashSet;

#[sqlx::test(migrator = "MIGRATOR")]
async fn labels_come_with_the_version_to_start_from(db: PgPool) {
    let (app, joel, token) = signed_in_user(&db).await;
    let mailbox = own_mailbox(&db, joel).await;
    let inbox = label(&db, mailbox, "Inbox", Some("inbox")).await;
    let clients = label(&db, mailbox, "Work/Clients", None).await;
    message(&db, mailbox, "Hello", "2026-12-02T09:14:07Z", &[inbox]).await;

    let response = get_signed_in(&app, &format!("/v1/mailboxes/{mailbox}/labels"), &token).await;

    assert_eq!(response.status, StatusCode::OK, "{}", response.body);
    assert_eq!(
        response.body,
        json!({
            "labels": [
                { "id": inbox, "version": 1, "name": "Inbox", "role": "inbox" },
                { "id": clients, "version": 2, "name": "Work/Clients", "role": null },
            ],
            "version": 3,
            "history": history(&db).await,
        })
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_message_comes_with_every_field(db: PgPool) {
    let (app, joel, token) = signed_in_user(&db).await;
    let mailbox = own_mailbox(&db, joel).await;
    let inbox = label(&db, mailbox, "Inbox", Some("inbox")).await;
    let id = message(
        &db,
        mailbox,
        "Plans for Thursday",
        "2026-12-02T09:14:07Z",
        &[inbox],
    )
    .await;
    sqlx::query(
        "UPDATE messages SET date = '2026-12-02T09:14:02Z', message_id_header = '<CAF3x9@mail.example.org>',
                starred = true,
                attachments = '[{\"part\": \"2\", \"filename\": \"agenda.pdf\", \"type\": \"application/pdf\", \"size\": 120394}]'",
    )
    .execute(&db)
    .await
    .unwrap();
    mark_read(&db, mailbox, id).await;
    let (thread, raw): (uuid::Uuid, Vec<u8>) =
        sqlx::query_as("SELECT thread_id, raw_hash FROM messages")
            .fetch_one(&db)
            .await
            .unwrap();

    let response = get_signed_in(&app, &format!("/v1/mailboxes/{mailbox}/messages"), &token).await;

    assert_eq!(response.status, StatusCode::OK, "{}", response.body);
    let hex: String = raw.iter().map(|byte| format!("{byte:02x}")).collect();
    assert_eq!(
        response.body,
        json!({
            "messages": [{
                "id": id,
                "thread_id": thread,
                "version": 3,
                "raw": hex,
                "size": 1000,
                "received_at": "2026-12-02T09:14:07Z",
                "date": "2026-12-02T09:14:02Z",
                "from": [{ "name": "Ada Lovelace", "address": "ada@example.org" }],
                "to": [{ "name": null, "address": "joel@example.com" }],
                "cc": [],
                "reply_to": [],
                "subject": "Plans for Thursday",
                "message_id": "<CAF3x9@mail.example.org>",
                "snippet": "Are we still on?",
                "attachments": [{
                    "part": "2", "filename": "agenda.pdf", "type": "application/pdf", "size": 120394,
                }],
                "labels": [inbox],
                "flags": ["read", "starred"],
                "was_sent": false,
            }],
            "next_cursor": null,
            "history": history(&db).await,
        })
    );
}

fn subjects(page: &Value) -> Vec<String> {
    page["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|message| message["subject"].as_str().unwrap().to_owned())
        .collect()
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn messages_come_newest_first_in_pages_of_500(db: PgPool) {
    let (app, joel, token) = signed_in_user(&db).await;
    let mailbox = own_mailbox(&db, joel).await;
    many_messages(&db, mailbox, 501).await;
    let path = format!("/v1/mailboxes/{mailbox}/messages");

    let first = get_signed_in(&app, &path, &token).await;
    let cursor = first.body["next_cursor"]
        .as_str()
        .expect("a next page")
        .to_owned();
    let last = get_signed_in(&app, &format!("{path}?cursor={cursor}"), &token).await;

    let first = subjects(&first.body);
    assert_eq!(first.len(), 500);
    assert_eq!(first[0], "message 501", "newest first");
    assert_eq!(subjects(&last.body), ["message 1"]);
    assert_eq!(last.body["next_cursor"], json!(null));
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_mailbox_the_user_cannot_open_is_not_found(db: PgPool) {
    let (app, joel, token) = signed_in_user(&db).await;
    own_mailbox(&db, joel).await;
    let elsewhere = workspace(&db, "Elsewhere").await;
    let not_theirs = mailbox(&db, elsewhere).await;
    let ids = [
        not_theirs.to_string(),
        uuid::Uuid::now_v7().to_string(),
        "not-a-uuid".to_owned(),
    ];

    let mut seen = HashSet::new();
    for id in ids {
        for call in ["labels", "messages", "changes?since=0"] {
            let response = get_signed_in(&app, &format!("/v1/mailboxes/{id}/{call}"), &token).await;
            seen.insert((response.status, response.problem().to_owned()));
        }
    }

    assert_eq!(
        seen,
        HashSet::from([(StatusCode::NOT_FOUND, "not-found".to_owned())])
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_bad_messages_cursor_is_a_bad_request(db: PgPool) {
    let (app, joel, token) = signed_in_user(&db).await;
    let mailbox = own_mailbox(&db, joel).await;
    let encode = |text: &str| {
        base64::Engine::encode(&base64::engine::general_purpose::URL_SAFE_NO_PAD, text)
    };
    let far_future = encode(&format!("{}:{}", i64::MAX, uuid::Uuid::now_v7()));
    let far_past = encode(&format!("{}:{}", i64::MIN, uuid::Uuid::now_v7()));

    for cursor in [
        "not-ours".to_owned(),
        far_future,
        far_past,
        "a&cursor=b".to_owned(),
    ] {
        let path = format!("/v1/mailboxes/{mailbox}/messages?cursor={cursor}");
        let response = get_signed_in(&app, &path, &token).await;

        assert_eq!(response.status, StatusCode::BAD_REQUEST, "{cursor}");
        assert_eq!(response.problem(), "bad-request");
    }
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn messages_received_before_1970_page_like_any_other(db: PgPool) {
    let (app, joel, token) = signed_in_user(&db).await;
    let mailbox = own_mailbox(&db, joel).await;
    many_messages(&db, mailbox, 501).await;
    sqlx::query("UPDATE messages SET received_at = received_at - interval '60 years'")
        .execute(&db)
        .await
        .unwrap();
    let path = format!("/v1/mailboxes/{mailbox}/messages");
    let first = get_signed_in(&app, &path, &token).await.body;
    let cursor = first["next_cursor"].as_str().unwrap();

    let last = get_signed_in(&app, &format!("{path}?cursor={cursor}"), &token).await;

    assert_eq!(last.status, StatusCode::OK, "{}", last.body);
    assert_eq!(last.body["messages"][0]["subject"], "message 1");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_date_rfc_3339_cannot_write_is_left_out(db: PgPool) {
    let (app, joel, token) = signed_in_user(&db).await;
    let mailbox = own_mailbox(&db, joel).await;
    let message = message(&db, mailbox, "Odd", "2026-12-01T08:00:00Z", &[]).await;

    for date in ["20260-01-01T00:00:00Z", "0044-03-15 BC"] {
        sqlx::query("UPDATE messages SET date = $2::timestamptz WHERE id = $1")
            .bind(message)
            .bind(date)
            .execute(&db)
            .await
            .unwrap();
        let path = format!("/v1/mailboxes/{mailbox}/messages");

        let page = get_signed_in(&app, &path, &token).await.body;

        assert_eq!(
            page["messages"][0]["date"],
            serde_json::Value::Null,
            "{date}"
        );
    }
}
