//! What a User can open (docs/specs/sync-protocol.md, section 3).

mod common;

use axum::http::StatusCode;
use common::mail::*;
use common::*;
use posthouse_server::db::MIGRATOR;
use serde_json::json;
use sqlx::PgPool;

#[sqlx::test(migrator = "MIGRATOR")]
async fn me_lists_workspaces_by_membership_and_mailboxes_by_access(db: PgPool) {
    let (app, joel, token) = signed_in_user(&db).await;
    let household = workspace(&db, "Moss household").await;
    member(&db, household, joel).await;
    let joels = mailbox(&db, household).await;
    give_access(&db, household, joels, joel).await;
    primary_address(&db, household, joels, "joel@example.com").await;
    for local_part in ["shop", "abuse"] {
        sqlx::query(
            "INSERT INTO addresses (workspace_id, domain_id, mailbox_id, local_part)
             SELECT workspace_id, domain_id, mailbox_id, $2 FROM addresses
             WHERE mailbox_id = $1 AND is_primary",
        )
        .bind(joels)
        .bind(local_part)
        .execute(&mut setup(&db).await)
        .await
        .unwrap();
    }
    label(&db, joels, "Inbox", Some("inbox")).await;
    // A Mailbox in his Workspace he can't open, and a Workspace with none.
    mailbox(&db, household).await;
    let club = workspace(&db, "Book club").await;
    member(&db, club, joel).await;
    // Someone else's Workspace altogether.
    let other = workspace(&db, "Elsewhere").await;
    mailbox(&db, other).await;

    let response = get_signed_in(&app, "/v1/me", &token).await;

    assert_eq!(response.status, StatusCode::OK, "{}", response.body);
    assert_eq!(
        response.body,
        json!({
            "user": { "id": joel },
            "history": history(&db).await,
            "workspaces": [
                { "id": household, "name": "Moss household" },
                { "id": club, "name": "Book club" },
            ],
            "mailboxes": [{
                "id": joels,
                "workspace_id": household,
                "primary_address": "joel@example.com",
                "name": null,
                "addresses": ["joel@example.com", "abuse@example.com", "shop@example.com"],
                "version": 1,
            }],
        })
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_mailbox_without_a_primary_address_has_none(db: PgPool) {
    let (app, joel, token) = signed_in_user(&db).await;
    own_mailbox(&db, joel).await;

    let response = get_signed_in(&app, "/v1/me", &token).await;

    assert_eq!(response.status, StatusCode::OK, "{}", response.body);
    assert_eq!(
        response.body["mailboxes"][0]["primary_address"],
        json!(null)
    );
    assert_eq!(response.body["mailboxes"][0]["addresses"], json!([]));
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn me_needs_sign_in(db: PgPool) {
    let response = get_signed_in(&app(db), "/v1/me", "pha_nothing").await;

    assert_eq!(response.problem(), "unauthorized");
}
