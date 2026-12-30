//! The name of a Mailbox: asked for as someone signs up, and seen and changed on the website
//! (docs/sending-mail.md, "The name in From").

mod common;

use axum::Router;
use axum::http::StatusCode;
use common::mail::{give_access, member, version};
use common::web::*;
use common::*;
use posthouse_server::db::MIGRATOR;
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

const JOEL: &str = "joel@example.com";
const EVE: &str = "eve@example.org";

/// Each name that is refused, and what the person is told.
fn refused() -> Vec<(String, &'static str)> {
    let mut refused = vec![
        (String::new(), "Enter a name"),
        (" \u{a0} ".into(), "Enter a name"),
        // Nobody could see it.
        ("\u{200b}\u{2060}".into(), "Enter a name"),
        ("x".repeat(65), "at most 64 characters"),
        ("é".repeat(65), "at most 64 characters"),
        ("Joel\r\nBcc: eve@example.org".into(), "on one line"),
        ("Joel\u{2028}Moss".into(), "on one line"),
        ("Joel\u{2029}Moss".into(), "on one line"),
        ("Joel\u{85}Moss".into(), "on one line"),
        ("Joel\tMoss".into(), "a tab or another control character"),
        ("Joel\0Moss".into(), "a tab or another control character"),
        (
            "Joel\u{7f}Moss".into(),
            "a tab or another control character",
        ),
    ];
    for direction in [
        '\u{61c}', '\u{200e}', '\u{200f}', '\u{202a}', '\u{202b}', '\u{202c}', '\u{202d}',
        '\u{202e}', '\u{2066}', '\u{2067}', '\u{2068}', '\u{2069}',
    ] {
        refused.push((format!("Joel{direction}ssoM"), "direction of the text"));
    }
    for at in ['@', '\u{ff20}', '\u{fe6b}'] {
        refused.push((format!("joel{at}example.com"), "Leave the @ out"));
        refused.push((format!("Joel {at} Example"), "Leave the @ out"));
    }
    refused
}

/// Each name as typed, and as it is kept.
fn taken() -> Vec<(String, String)> {
    let same = [
        "Zoë \"Zed\" O'Neil, Ltd",
        "山田 太郎",
        "زوي",
        "Joel (at work) [1] <x>; y",
        "👩‍🚀 Joel",
        "J",
    ];
    let mut taken: Vec<_> = same.map(|name| (name.to_owned(), name.to_owned())).into();
    taken.push(("  Joel \u{a0}  Moss ".into(), "Joel Moss".into()));
    // Counted in characters, once it is tidy.
    taken.push((format!(" {} ", "é".repeat(64)), "é".repeat(64)));
    taken.push(("👋".repeat(64), "👋".repeat(64)));
    taken
}

/// The Mailbox with this primary Address, whatever its Domain's stage.
async fn mailbox_of(db: &PgPool, address: &str) -> Uuid {
    sqlx::query_scalar(
        "SELECT a.mailbox_id FROM addresses a JOIN domains d ON d.id = a.domain_id
         WHERE a.is_primary AND a.local_part || '@' || d.name = $1",
    )
    .bind(address)
    .fetch_one(db)
    .await
    .unwrap()
}

async fn name_of(db: &PgPool, mailbox: Uuid) -> Option<String> {
    sqlx::query_scalar("SELECT name FROM mailboxes WHERE id = $1")
        .bind(mailbox)
        .fetch_one(db)
        .await
        .unwrap()
}

/// As a Mailbox from before there were names has it.
async fn unname(db: &PgPool, mailbox: Uuid) {
    sqlx::query("UPDATE mailboxes SET name = NULL WHERE id = $1")
        .bind(mailbox)
        .execute(&mut setup(db).await)
        .await
        .unwrap();
}

/// What the audit trail says was done to Mailboxes' names by people on the website.
async fn renames(db: &PgPool) -> Vec<Value> {
    sqlx::query_scalar(
        "SELECT to_jsonb(e) FROM audit_entries e
         WHERE table_name = 'mailboxes' AND action = 'update' AND actor LIKE 'user:%' ORDER BY at",
    )
    .fetch_all(db)
    .await
    .unwrap()
}

/// Someone signed up, with their session and their Mailbox.
async fn signed_up(app: &Router, db: &PgPool, address: &str) -> (String, Uuid) {
    let session = sign_up(app, address, PASSWORD).await;
    (session, mailbox_of(db, address).await)
}

async fn rename(app: &Router, mailbox: Uuid, name: &str, session: &str) -> Page {
    let path = format!("/mailboxes/{mailbox}");
    submit(app, &path, &[("name", name)], Some(session)).await
}

/// How a name comes back in the field it was typed in.
fn in_field(name: &str) -> String {
    let escaped = name
        .replace('&', "&#38;")
        .replace('"', "&#34;")
        .replace('\'', "&#39;")
        .replace('<', "&#60;")
        .replace('>', "&#62;");
    format!("value=\"{escaped}\"")
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_sign_up_with_a_bad_name_makes_nothing_and_keeps_what_was_typed(db: PgPool) {
    for (name, said) in refused() {
        // Another server each time, since one takes only so many from one caller.
        let app = app(db.clone());
        let fields = [("name", &*name), ("address", JOEL), ("password", PASSWORD)];
        let page = submit(&app, "/sign-up", &fields, None).await;

        assert_eq!(page.status, StatusCode::UNPROCESSABLE_ENTITY, "{name:?}");
        assert!(page.text.contains(said), "{name:?}: {}", page.text);
        assert!(page.text.contains("id=\"name-error\""), "{name:?}");
        assert!(page.text.contains(&in_field(JOEL)), "{name:?}");
        assert!(page.session().is_none());
    }
    let app = app(db.clone());
    // A form that was open since before it asked.
    let fields = [("address", JOEL), ("password", PASSWORD)];
    let page = submit(&app, "/sign-up", &fields, None).await;
    assert!(page.text.contains("Enter a name"), "{}", page.text);
    let made: i64 = sqlx::query_scalar("SELECT count(*) FROM mailboxes")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(made, 0);

    // What is wrong elsewhere loses no name.
    let name = "Zoë \"Zed\" <b>";
    let fields = [("name", name), ("address", "zoe"), ("password", "short")];
    let page = submit(&app, "/sign-up", &fields, None).await;
    assert!(page.text.contains(&in_field(name)), "{}", page.text);
    assert!(!page.text.contains("id=\"name-error\""), "{}", page.text);
}

/// The name is there however they go on from the page that offers a passkey.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_sign_up_names_its_mailbox(db: PgPool) {
    let app = app(db.clone());
    let form = get_page(&app, "/sign-up", None).await.text;
    assert!(form.contains("Your name"), "{form}");
    assert!(form.contains("autocomplete=\"name\""), "{form}");
    let fields = [
        ("name", "  Zoë   \"Zed\" "),
        ("address", JOEL),
        ("password", PASSWORD),
    ];

    let page = submit(&app, "/sign-up", &fields, None).await;

    assert_eq!(page.location(), "/sign-up/passkey");
    let mailbox = mailbox_of(&db, JOEL).await;
    assert_eq!(name_of(&db, mailbox).await.as_deref(), Some("Zoë \"Zed\""));
    // The User has none of their own.
    let user: Option<String> = sqlx::query_scalar("SELECT name FROM users")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(user, None);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_name_is_changed_on_the_website_and_each_bad_one_says_why(db: PgPool) {
    let app = app(db.clone());
    let (session, mailbox) = signed_up(&app, &db, JOEL).await;

    for (typed, kept) in taken() {
        let page = rename(&app, mailbox, &typed, &session).await;
        assert_eq!(page.status, StatusCode::SEE_OTHER, "{typed:?}");
        assert_eq!(page.location(), "/");
        assert_eq!(name_of(&db, mailbox).await, Some(kept.clone()));
        let shown = get_page(&app, &format!("/mailboxes/{mailbox}"), Some(&session)).await;
        assert!(shown.text.contains(&in_field(&kept)), "{}", shown.text);
    }

    let before = name_of(&db, mailbox).await;
    for (name, said) in refused() {
        let page = rename(&app, mailbox, &name, &session).await;
        assert_eq!(page.status, StatusCode::UNPROCESSABLE_ENTITY, "{name:?}");
        assert!(page.text.contains(said), "{name:?}: {}", page.text);
        assert_eq!(name_of(&db, mailbox).await, before, "{name:?}");
    }
    let page = rename(&app, mailbox, "<b>@", &session).await;
    assert!(page.text.contains(&in_field("<b>@")), "{}", page.text);
    let bare = submit(&app, &format!("/mailboxes/{mailbox}"), &[], Some(&session)).await;
    assert!(bare.text.contains("Enter a name"), "{}", bare.text);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn only_somebody_with_access_can_see_or_change_a_name(db: PgPool) {
    let app = app(db.clone());
    let (_, mailbox) = signed_up(&app, &db, JOEL).await;
    let (eve, _) = signed_up(&app, &db, EVE).await;
    let path = format!("/mailboxes/{mailbox}");
    let assert_kept_out = async || {
        for id in [mailbox.to_string(), Uuid::now_v7().to_string(), "x".into()] {
            let path = format!("/mailboxes/{id}");
            let shown = get_page(&app, &path, Some(&eve)).await;
            assert_eq!(shown.status, StatusCode::NOT_FOUND);
            assert!(!shown.text.contains(NAME), "{}", shown.text);
            // A bad name says no more than a good one.
            for name in ["Eve", ""] {
                let changed = submit(&app, &path, &[("name", name)], Some(&eve)).await;
                assert_eq!(changed.status, StatusCode::NOT_FOUND);
            }
        }
        let home = get_page(&app, "/", Some(&eve)).await;
        assert!(!home.text.contains(&path), "{}", home.text);
    };
    assert_kept_out().await;
    // Being in the Workspace isn't enough.
    let (workspace, user): (Uuid, Uuid) = sqlx::query_as(
        "SELECT m.workspace_id, u.id FROM mailboxes m, users u
         WHERE m.id = $1 AND u.sign_in_address = $2",
    )
    .bind(mailbox)
    .bind(EVE)
    .fetch_one(&db)
    .await
    .unwrap();
    member(&db, workspace, user).await;
    assert_kept_out().await;

    let nobody = submit(&app, &path, &[("name", "Eve")], None).await;
    assert_eq!(nobody.location(), "/sign-in");
    assert_eq!(name_of(&db, mailbox).await.as_deref(), Some(NAME));
    assert_eq!(renames(&db).await, [] as [Value; 0]);

    give_access(&db, workspace, mailbox, user).await;
    let home = get_page(&app, "/", Some(&eve)).await;
    assert!(home.text.contains(&path), "{}", home.text);
    rename(&app, mailbox, "The Mosses", &eve).await;
    assert_eq!(name_of(&db, mailbox).await.as_deref(), Some("The Mosses"));
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_name_from_another_site_is_refused(db: PgPool) {
    let app = app(db.clone());
    let (session, mailbox) = signed_up(&app, &db, JOEL).await;

    let path = format!("/mailboxes/{mailbox}");
    let elsewhere = "https://elsewhere.example";
    let page = submit_from(&app, &path, &[("name", "Eve")], Some(&session), elsewhere).await;

    assert_eq!(page.status, StatusCode::FORBIDDEN);
    assert_eq!(name_of(&db, mailbox).await.as_deref(), Some(NAME));
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_change_is_in_the_audit_trail_and_the_same_name_again_isnt(db: PgPool) {
    let app = app(db.clone());
    let (session, mailbox) = signed_up(&app, &db, JOEL).await;
    let before = version(&db, mailbox).await;

    rename(&app, mailbox, "Zoë", &session).await;
    let same = rename(&app, mailbox, "  Zoë ", &session).await;

    assert_eq!(same.location(), "/");
    let (id, user): (Uuid, Uuid) = sqlx::query_as("SELECT id, user_id FROM web_sessions")
        .fetch_one(&db)
        .await
        .unwrap();
    let entries = renames(&db).await;
    assert_eq!(entries.len(), 1, "{entries:#?}");
    let entry = &entries[0];
    assert_eq!(entry["actor"], format!("user:{user} web-session:{id}"));
    assert_eq!(entry["row_id"], json!(mailbox));
    assert_eq!(entry["before"], json!({ "name": NAME }));
    assert_eq!(entry["after"], json!({ "name": "Zoë" }));
    assert_eq!(entry["ip"], "203.0.113.7");
    // No mail has changed.
    assert_eq!(version(&db, mailbox).await, before);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_mailbox_with_no_name_is_asked_for_one_until_it_has_it(db: PgPool) {
    let app = app(db.clone());
    let (session, mailbox) = signed_up(&app, &db, JOEL).await;
    let home = async || get_page(&app, "/", Some(&session)).await.text;
    let named = home().await;
    assert!(named.contains(&format!("<bdi>{NAME}</bdi>")), "{named}");
    assert!(!named.contains("Add a name"), "{named}");
    unname(&db, mailbox).await;

    let asked = home().await;
    assert!(asked.contains("joel@example.com has no name"), "{asked}");
    assert!(asked.contains("Add a name"), "{asked}");

    rename(&app, mailbox, "زوي", &session).await;
    let named = home().await;
    assert!(named.contains("<bdi>زوي</bdi>"), "{named}");
    assert!(!named.contains("Add a name"), "{named}");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn everybody_with_access_is_nudged_and_me_has_the_name(db: PgPool) {
    let server = live::server(&db).await;
    let (session, mailbox) = signed_up(&server.app, &db, JOEL).await;
    unname(&db, mailbox).await;
    let workspace: Uuid = sqlx::query_scalar("SELECT workspace_id FROM mailboxes")
        .fetch_one(&db)
        .await
        .unwrap();
    let (alice, alices) = live::other_user(&db, &server, "alice@example.net").await;
    member(&db, workspace, alice).await;
    give_access(&db, workspace, mailbox, alice).await;
    let joels = live::sign_in(&server, JOEL).await;
    let me = async |token: &str| {
        let me = get_signed_in(&server.app, "/v1/me", token).await.body;
        me["mailboxes"][0]["name"].clone()
    };
    assert_eq!(me(&joels).await, json!(null));
    let mut sockets = Vec::new();
    for token in [&joels, &alices] {
        sockets.push(live::connect(&server, token).await);
    }

    rename(&server.app, mailbox, "Zoë", &session).await;

    for socket in &mut sockets {
        assert_eq!(live::next_nudge(socket).await, json!({ "type": "me" }));
    }
    for token in [&joels, &alices] {
        assert_eq!(me(token).await, "Zoë");
    }
    rename(&server.app, mailbox, "Zoë", &session).await;
    live::assert_quiet(&mut sockets[0]).await;
}

/// `bin/deploy` can go back to the build from before names, whose statements these are.
#[sqlx::test(migrator = "MIGRATOR")]
async fn the_build_from_before_names_runs_on_this_database(db: PgPool) {
    let conn = &mut setup(&db).await;
    let mailbox: Uuid = sqlx::query_scalar(
        "WITH w AS (INSERT INTO workspaces (name) VALUES ('example.com') RETURNING id)
         INSERT INTO mailboxes (workspace_id, version) SELECT id, 1 FROM w RETURNING id",
    )
    .fetch_one(&mut *conn)
    .await
    .unwrap();
    assert_eq!(name_of(&db, mailbox).await, None);

    // What it has of names stays through that build's writes.
    let set = "UPDATE mailboxes SET name = $2 WHERE id = $1";
    sqlx::query(set)
        .bind(mailbox)
        .bind("Zoë")
        .execute(&mut *conn)
        .await
        .unwrap();
    sqlx::query("UPDATE mailboxes SET version = version + 1 WHERE id = $1")
        .bind(mailbox)
        .execute(&mut *conn)
        .await
        .unwrap();
    assert_eq!(name_of(&db, mailbox).await.as_deref(), Some("Zoë"));

    // Nothing gets past the database that could end a header.
    for bad in [
        "",
        " Zoë",
        "Zoë\nBcc: x",
        "zoë@example.com",
        &"x".repeat(65),
    ] {
        let done = sqlx::query(set)
            .bind(mailbox)
            .bind(bad)
            .execute(&mut *conn)
            .await;
        assert!(done.is_err(), "{bad:?}");
    }
}
