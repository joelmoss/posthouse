//! Making, renaming and deleting Labels, and the rule that a Message always has one
//! (docs/specs/sync-protocol.md, section 9).

mod common;

use axum::Router;
use axum::body::Body;
use axum::http::StatusCode;
use common::mail::*;
use common::*;
use posthouse_protocol::label_name_key;
use posthouse_server::db::MIGRATOR;
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

/// Joel's Mailbox, and his signed-in Device.
struct Joel {
    db: PgPool,
    app: Router,
    token: String,
    mailbox: Uuid,
    inbox: Uuid,
    junk: Uuid,
    trash: Uuid,
}

impl Joel {
    async fn new(db: &PgPool) -> Joel {
        let (app, user, token) = signed_in_user(db).await;
        let mailbox = own_mailbox(db, user).await;
        Joel {
            inbox: label(db, mailbox, "Inbox", Some("inbox")).await,
            junk: label(db, mailbox, "Junk", Some("junk")).await,
            trash: label(db, mailbox, "Trash", Some("trash")).await,
            db: db.clone(),
            app,
            token,
            mailbox,
        }
    }

    async fn label(&self, name: &str) -> Uuid {
        label(&self.db, self.mailbox, name, None).await
    }

    async fn message(&self, labels: &[Uuid]) -> Uuid {
        let at = "2026-12-01T08:00:00Z";
        message(&self.db, self.mailbox, "Lunch", at, labels).await
    }

    /// Sends one Action, and returns its result.
    async fn act(&self, action: &Value) -> Value {
        let me = get_signed_in(&self.app, "/v1/me", &self.token).await;
        let batch = json!({ "history": me.body["history"], "actions": [action] });
        let path = format!("/v1/mailboxes/{}/actions", self.mailbox);
        let request = request("POST", &path)
            .header("authorization", format!("Bearer {}", self.token))
            .header("content-type", "application/json")
            .body(Body::from(batch.to_string()))
            .unwrap();
        let response = send(&self.app, request).await;
        assert_eq!(response.status, StatusCode::OK, "{}", response.body);
        response.body["results"][0].clone()
    }

    /// The Action's result, which must be that it was applied, and at this version.
    async fn applied(&self, action: &Value, version: i64) {
        let result = json!({ "id": action["id"], "status": "applied", "version": version });
        assert_eq!(self.act(action).await, result, "{action}");
    }

    async fn changes(&self, since: i64) -> Value {
        let path = format!("/v1/mailboxes/{}/changes?since={since}", self.mailbox);
        get_signed_in(&self.app, &path, &self.token).await.body
    }

    /// The Message's Labels, as a Device syncs them.
    async fn labels(&self, message: Uuid) -> Vec<Uuid> {
        let page = self.changes(0).await;
        let mut found = page["messages"].as_array().unwrap().iter();
        let found = found.find(|m| m["id"] == json!(message)).unwrap();
        let mut labels: Vec<Uuid> = serde_json::from_value(found["labels"].clone()).unwrap();
        labels.sort_unstable();
        labels
    }

    /// The names of the Labels a person made.
    async fn names(&self) -> Vec<String> {
        sqlx::query_scalar("SELECT name FROM labels WHERE role IS NULL ORDER BY name")
            .fetch_all(&self.db)
            .await
            .unwrap()
    }

    async fn version(&self) -> i64 {
        version(&self.db, self.mailbox).await
    }
}

fn create(label: Uuid, name: &str) -> Value {
    json!({ "id": Uuid::now_v7(), "type": "create_label", "label_id": label, "name": name })
}

fn rename(label: Uuid, name: &str) -> Value {
    json!({ "id": Uuid::now_v7(), "type": "rename_label",
            "label_id": label, "name": name, "nested": [] })
}

/// Renames the first Label, and lists the rest.
fn rename_all(labels: &[(Uuid, &str)]) -> Value {
    let nested = labels[1..].iter();
    let nested = nested.map(|(label, name)| json!({ "label_id": label, "name": name }));
    let mut action = rename(labels[0].0, labels[0].1);
    action["nested"] = nested.collect();
    action
}

fn delete(label: Uuid) -> Value {
    json!({ "id": Uuid::now_v7(), "type": "delete_label", "label_id": label })
}

fn change(message: Uuid, add: &[Uuid], remove: &[Uuid]) -> Value {
    json!({
        "id": Uuid::now_v7(), "type": "change_labels",
        "message_ids": [message], "add": add, "remove": remove
    })
}

fn sorted(mut labels: Vec<Uuid>) -> Vec<Uuid> {
    labels.sort_unstable();
    labels
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_label_is_made_put_on_mail_renamed_and_deleted(db: PgPool) {
    let joel = Joel::new(&db).await;
    let (named, other) = (
        joel.message(&[joel.inbox]).await,
        joel.message(&[joel.inbox]).await,
    );
    let start = joel.version().await;
    let work = Uuid::now_v7();

    let made = create(work, " Work / Clients/");
    joel.applied(&made, start + 1).await;
    assert_eq!(joel.names().await, ["Work/Clients"], "it is tidied");
    joel.applied(&change(named, &[work], &[]), start + 2).await;
    joel.applied(&rename(work, "Jobs"), start + 3).await;

    let page = joel.changes(start).await;
    let label = json!({ "id": work, "version": start + 3, "name": "Jobs", "role": null });
    assert_eq!(page["labels"], json!([label]));
    assert_eq!(
        joel.labels(named).await,
        sorted(vec![joel.inbox, work]),
        "a rename touches no Message"
    );

    joel.applied(&delete(work), start + 4).await;

    let page = joel.changes(start + 3).await;
    assert_eq!(page["labels"], json!([]));
    let gone = json!({ "kind": "label", "id": work, "version": start + 4 });
    assert_eq!(page["deleted"], json!([gone]));
    let messages = page["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 1, "the one that carried it");
    assert_eq!(messages[0]["id"], json!(named));
    assert_eq!(messages[0]["version"], start + 4);
    assert_eq!(joel.labels(named).await, [joel.inbox]);
    assert_eq!(joel.labels(other).await, [joel.inbox]);

    // Sent again, as when the answer was lost, it isn't made again.
    assert_eq!(joel.act(&made).await["status"], "duplicate");
    assert!(joel.names().await.is_empty());
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_name_that_is_taken_or_wont_do_is_refused_and_changes_nothing(db: PgPool) {
    let joel = Joel::new(&db).await;
    let work = joel.label("Work/Émile").await;
    let home = joel.label("Home").await;
    let before = joel.version().await;
    let long = "é".repeat(256);

    for (name, problem, status_title, holder) in [
        (
            " work//éMILE ",
            "label-name-taken",
            "Another label has that name",
            Some(work),
        ),
        (
            "work/E\u{301}mile",
            "label-name-taken",
            "Another label has that name",
            Some(work),
        ),
        (
            "INBOX",
            "label-name-taken",
            "Another label has that name",
            None,
        ),
        (
            "",
            "label-name-invalid",
            "A label's name can't be empty, or longer than 255 characters",
            None,
        ),
        (
            " /\0/ ",
            "label-name-invalid",
            "A label's name can't be empty, or longer than 255 characters",
            None,
        ),
        (
            &long,
            "label-name-invalid",
            "A label's name can't be empty, or longer than 255 characters",
            None,
        ),
    ] {
        for action in [create(Uuid::now_v7(), name), rename(home, name)] {
            let mut why = json!({
                "type": format!("https://posthouse.email/problems/{problem}"),
                "title": status_title, "status": 422
            });
            if let Some(holder) = holder {
                why["label_id"] = json!(holder);
            }
            let refused = json!({ "id": action["id"], "status": "rejected", "problem": why });
            assert_eq!(joel.act(&action).await, refused, "{name:?}");
        }
    }
    assert_eq!(joel.names().await, ["Home", "Work/Émile"]);
    assert_eq!(joel.version().await, before);

    // Its own name is free to it, in any case, and the same one is no change.
    joel.applied(&rename(home, " Home"), before).await;
    joel.applied(&rename(home, "HOME"), before + 1).await;
    joel.applied(&create(Uuid::now_v7(), &"é".repeat(255)), before + 2)
        .await;
}

/// Each may take the name that another gives up. A Label may even have one's ID for a name.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_rename_moves_all_it_lists_or_none(db: PgPool) {
    let joel = Joel::new(&db).await;
    let work = joel.label("Work").await;
    let a = joel.label("Work/A").await;
    let theirs = joel.label("Work/Theirs").await;
    let odd = joel.label(&work.to_string()).await;
    let gone = joel.label("Work/Gone").await;
    joel.act(&delete(gone)).await;
    let before = joel.version().await;

    let all = [(work, "Work/A"), (a, "Work/A/A"), (gone, "Work/A/Gone")];
    joel.applied(&rename_all(&all), before + 1).await;

    let label = |id, name| json!({ "id": id, "version": before + 1, "name": name, "role": null });
    let mut labels = [label(work, "Work/A"), label(a, "Work/A/A")];
    labels.sort_by_key(|label| label["id"].to_string());
    assert_eq!(joel.changes(before).await["labels"], json!(labels));

    let names = joel.names().await;
    let long = "é".repeat(256);
    let inbox: Uuid = sqlx::query_scalar("SELECT id FROM labels WHERE role = 'inbox'")
        .fetch_one(&db)
        .await
        .unwrap();
    for (second, why, holder) in [
        ((a, "work/THEIRS"), "label-name-taken", Some(theirs)),
        ((a, &long), "label-name-invalid", None),
        ((inbox, "Jobs/In"), "system-label", None),
    ] {
        let refused = joel.act(&rename_all(&[(work, "Jobs"), second])).await;
        let kind = format!("https://posthouse.email/problems/{why}");
        assert_eq!(refused["problem"]["type"], kind);
        assert_eq!(refused["problem"]["label_id"], json!(holder));
    }
    assert_eq!(joel.names().await, names);

    // The rest move though the Label itself has gone.
    joel.act(&delete(work)).await;
    let all = [(work, "Jobs"), (a, "Jobs/A"), (odd, "Odd")];
    joel.act(&rename_all(&all)).await;
    assert_eq!(joel.names().await, ["Jobs/A", "Odd", "Work/Theirs"]);
}

/// The app refuses a name by `label_name_key`, and the server by its index on `lower(name)`. Rust
/// may know letters of a newer Unicode, which Postgres takes for no letter yet. There the app is the
/// stricter.
#[sqlx::test(migrator = "MIGRATOR")]
async fn the_apps_rule_for_case_is_postgress_for_every_character(db: PgPool) {
    let characters: Vec<String> = ('\u{1}'..=char::MAX).map(String::from).collect();
    let lowered: Vec<Option<String>> = sqlx::query_scalar(
        "SELECT CASE WHEN unicode_assigned(c) THEN lower(c) END
         FROM unnest($1::text[]) WITH ORDINALITY AS t (c, place) ORDER BY place",
    )
    .bind(&characters)
    .fetch_all(&db)
    .await
    .unwrap();
    let known = characters.iter().zip(&lowered);
    let known: Vec<_> = known
        .filter_map(|(c, lowered)| Some((c, lowered.as_ref()?)))
        .collect();
    assert!(known.len() > 150_000, "{}", known.len());
    for (c, lowered) in known {
        assert_eq!(label_name_key(c), *lowered, "{c:?}");
    }
    // Nor does what is around a character matter.
    let lowered: String = sqlx::query_scalar("SELECT lower('ΟΔΟΣ ΣΑΣ İI')")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(label_name_key("ΟΔΟΣ ΣΑΣ İI"), lowered);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn system_labels_cant_be_renamed_or_deleted(db: PgPool) {
    let joel = Joel::new(&db).await;
    let before = joel.version().await;

    for (action, title) in [
        (rename(joel.inbox, "Post"), "System labels can't be renamed"),
        (
            rename(joel.inbox, "INBOX"),
            "System labels can't be renamed",
        ),
        (delete(joel.trash), "System labels can't be deleted"),
    ] {
        let result = joel.act(&action).await;
        assert_eq!(result["status"], "rejected");
        assert_eq!(
            result["problem"]["type"],
            "https://posthouse.email/problems/system-label"
        );
        assert_eq!(result["problem"]["title"], title);
    }
    assert_eq!(joel.version().await, before);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn an_action_on_a_label_that_is_gone_is_passed_over(db: PgPool) {
    let joel = Joel::new(&db).await;
    let work = joel.label("Work").await;
    joel.act(&delete(work)).await;
    let before = joel.version().await;

    // Deleted by another Device, so a rename, another delete and even a second making lose.
    for action in [rename(work, "Jobs"), delete(work), create(work, "Work")] {
        joel.applied(&action, before).await;
    }
    assert!(joel.names().await.is_empty());

    // One that is there isn't made again, nor renamed by that.
    let home = joel.label("Home").await;
    joel.applied(&create(home, "House"), before + 1).await;
    assert_eq!(joel.names().await, ["Home"]);
}

/// Whichever is first, the other finds the name taken, and hears by which Label.
#[sqlx::test(migrator = "MIGRATOR")]
async fn two_devices_that_make_the_same_label_at_once_leave_one(db: PgPool) {
    let joel = Joel::new(&db).await;
    let made = [
        create(Uuid::now_v7(), "Work"),
        create(Uuid::now_v7(), "WORK"),
    ];

    // Holds the Mailbox until both are waiting for it.
    let held = begin(&db, joel.mailbox).await;
    let release = async {
        until_blocked(&db, 2).await;
        drop(held);
    };

    let (one, other, ()) = tokio::join!(joel.act(&made[0]), joel.act(&made[1]), release);

    let first = usize::from(other["status"] == "applied");
    let results = [one, other];
    assert_eq!(results[first]["status"], "applied");
    let refused = &results[1 - first]["problem"];
    assert_eq!(refused["label_id"], made[first]["label_id"]);
    assert_eq!(joel.names().await.len(), 1);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_message_that_loses_its_last_label_goes_to_the_inbox(db: PgPool) {
    let joel = Joel::new(&db).await;
    let (inbox, trash) = (joel.inbox, joel.trash);
    let work = joel.label("Work").await;
    let home = joel.label("Home").await;
    let gone = Uuid::now_v7();

    // Whatever Device, and whatever it knew, each takes effect on what the last one left.
    for (has, changes, left) in [
        // Each Device takes one off.
        (
            vec![work, home],
            vec![(vec![], vec![work]), (vec![], vec![home])],
            vec![inbox],
        ),
        (
            vec![work, home],
            vec![(vec![], vec![work, home])],
            vec![inbox],
        ),
        // In Trash it keeps only that, and comes out to the Inbox.
        (vec![work, trash], vec![(vec![], vec![work])], vec![trash]),
        (
            vec![work, trash],
            vec![(vec![], vec![work]), (vec![], vec![trash])],
            vec![inbox],
        ),
        // What it was to have in place of the one taken off has gone.
        (vec![work], vec![(vec![gone], vec![work])], vec![inbox]),
        (
            vec![joel.junk],
            vec![(vec![gone], vec![joel.junk])],
            vec![inbox],
        ),
        (vec![work, home], vec![(vec![gone], vec![work])], vec![home]),
        // In both lists, so it is only taken off.
        (
            vec![work],
            vec![(vec![home], vec![work, home])],
            vec![inbox],
        ),
        (vec![work], vec![(vec![home], vec![work])], vec![home]),
    ] {
        let message = joel.message(&has).await;
        for (add, remove) in changes {
            let before = joel.version().await;
            joel.applied(&change(message, &add, &remove), before + 1)
                .await;
        }
        assert_eq!(joel.labels(message).await, left);
    }

    // One in the Inbox alone doesn't leave it, so nothing changes.
    let message = joel.message(&[inbox]).await;
    let before = joel.version().await;
    joel.applied(&change(message, &[], &[inbox]), before).await;
    assert_eq!(joel.labels(message).await, [inbox]);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn deleting_a_label_puts_mail_that_had_no_other_in_the_inbox(db: PgPool) {
    let joel = Joel::new(&db).await;
    let (inbox, trash) = (joel.inbox, joel.trash);
    let work = joel.label("Work").await;
    let home = joel.label("Home").await;
    let mut expected = Vec::new();
    for (has, left) in [
        (vec![work], vec![inbox]),
        (vec![work, inbox], vec![inbox]),
        (vec![work, home], vec![home]),
        (vec![work, trash], vec![trash]),
        (vec![home], vec![home]),
    ] {
        expected.push((joel.message(&has).await, left));
    }

    joel.act(&delete(work)).await;

    for (message, left) in &expected {
        assert_eq!(joel.labels(*message).await, *left);
    }
    // One deleted by this Device while the Label was there comes out of Trash to the Inbox.
    let (trashed, _) = expected[3];
    joel.act(&change(trashed, &[], &[trash])).await;
    assert_eq!(joel.labels(trashed).await, [inbox]);
}

/// Its Thread changes as when it is marked as not Junk.
#[sqlx::test(migrator = "MIGRATOR")]
async fn undoing_junk_whose_label_has_gone_takes_it_to_the_inbox(db: PgPool) {
    let joel = Joel::new(&db).await;
    let work = joel.label("Work").await;
    let message = joel.message(&[work]).await;
    let marked = change(message, &[joel.junk], &[joel.inbox, work]);
    joel.act(&marked).await;
    joel.act(&delete(work)).await;

    joel.act(&change(message, &[work], &[joel.junk])).await;

    assert_eq!(joel.labels(message).await, [joel.inbox]);
    let junk: bool = sqlx::query_scalar(
        "SELECT t.junk FROM threads t JOIN messages m ON m.thread_id = t.id WHERE m.id = $1",
    )
    .bind(message)
    .fetch_one(&db)
    .await
    .unwrap();
    assert!(!junk);
}
