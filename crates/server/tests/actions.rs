//! Applying the Actions a Device sends (docs/specs/sync-protocol.md, section 9).

mod common;

use axum::Router;
use axum::body::Body;
use axum::http::StatusCode;
use common::mail::*;
use common::*;
use posthouse_server::cleanup;
use posthouse_server::db::MIGRATOR;
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

/// Sends a batch, naming the history the server is in.
async fn act(app: &Router, token: &str, mailbox: Uuid, actions: &[Value]) -> Response {
    let history = &get_signed_in(app, "/v1/me", token).await.body["history"];
    act_in(
        app,
        token,
        mailbox,
        json!({ "history": history, "actions": actions }),
    )
    .await
}

async fn act_in(app: &Router, token: &str, mailbox: Uuid, batch: Value) -> Response {
    let request = request("POST", &format!("/v1/mailboxes/{mailbox}/actions"))
        .header("authorization", format!("Bearer {token}"))
        .header("content-type", "application/json")
        .body(Body::from(batch.to_string()))
        .unwrap();
    send(app, request).await
}

/// The results of a batch the server took.
async fn results(app: &Router, token: &str, mailbox: Uuid, actions: &[Value]) -> Value {
    let response = act(app, token, mailbox, actions).await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.body);
    response.body["results"].clone()
}

fn change_flags(messages: &[Uuid], add: &[&str], remove: &[&str]) -> Value {
    json!({
        "id": Uuid::now_v7(), "type": "change_flags",
        "message_ids": messages, "add": add, "remove": remove
    })
}

fn change_labels(messages: &[Uuid], add: &[Uuid], remove: &[Uuid]) -> Value {
    json!({
        "id": Uuid::now_v7(), "type": "change_labels",
        "message_ids": messages, "add": add, "remove": remove
    })
}

/// The Message, as a Device syncs it.
async fn synced_message(app: &Router, token: &str, mailbox: Uuid, message: Uuid) -> Value {
    let path = format!("/v1/mailboxes/{mailbox}/changes?since=0");
    let page = get_signed_in(app, &path, token).await.body;
    let mut found = page["messages"].as_array().unwrap().iter();
    found.find(|m| m["id"] == json!(message)).unwrap().clone()
}

/// The Message's Flags and version, as a Device syncs them.
async fn synced(app: &Router, token: &str, mailbox: Uuid, message: Uuid) -> (Value, i64) {
    let message = synced_message(app, token, mailbox, message).await;
    (
        message["flags"].clone(),
        message["version"].as_i64().unwrap(),
    )
}

async fn one_message(db: &PgPool, mailbox: Uuid) -> Uuid {
    message(db, mailbox, "Lunch", "2026-12-01T08:00:00Z", &[]).await
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_batch_applies_in_order_with_a_version_for_each_action(db: PgPool) {
    let (app, joel, token) = signed_in_user(&db).await;
    let mailbox = own_mailbox(&db, joel).await;
    let message = one_message(&db, mailbox).await;
    let batch = [
        change_flags(&[message], &["read", "starred"], &[]),
        change_flags(&[message], &[], &["read"]),
    ];

    let results = results(&app, &token, mailbox, &batch).await;

    assert_eq!(
        results,
        json!([
            { "id": batch[0]["id"], "status": "applied", "version": 2 },
            { "id": batch[1]["id"], "status": "applied", "version": 3 }
        ])
    );
    assert_eq!(
        synced(&app, &token, mailbox, message).await,
        (json!(["starred"]), 3)
    );
    assert_eq!(version(&db, mailbox).await, 3);
}

/// As when the first answer was lost, and another change came before the Device tried again.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_batch_sent_again_changes_nothing_and_gets_the_first_results(db: PgPool) {
    let (app, joel, token) = signed_in_user(&db).await;
    let mailbox = own_mailbox(&db, joel).await;
    let message = one_message(&db, mailbox).await;
    let batch = [
        change_flags(&[message], &["starred"], &[]),
        change_flags(&[message], &["read"], &[]),
    ];
    let first = results(&app, &token, mailbox, &batch).await;
    let unstar = change_flags(&[message], &[], &["starred"]);
    results(&app, &token, mailbox, &[unstar]).await;

    let again = results(&app, &token, mailbox, &batch).await;

    for (n, action) in batch.iter().enumerate() {
        let duplicate = json!({ "id": action["id"], "status": "duplicate", "original": first[n] });
        assert_eq!(again[n], duplicate);
    }
    assert_eq!(
        synced(&app, &token, mailbox, message).await,
        (json!(["read"]), 4)
    );
    assert_eq!(version(&db, mailbox).await, 4);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn the_same_batch_sent_twice_at_once_applies_once(db: PgPool) {
    let (app, joel, token) = signed_in_user(&db).await;
    let mailbox = own_mailbox(&db, joel).await;
    let message = one_message(&db, mailbox).await;
    let batch = [change_flags(&[message], &["starred"], &[])];
    // Holds the Mailbox until both are waiting for it.
    let held = begin(&db, mailbox).await;
    let both = async {
        tokio::join!(
            results(&app, &token, mailbox, &batch),
            results(&app, &token, mailbox, &batch)
        )
    };
    let release = async {
        until_blocked(&db, 2).await;
        drop(held);
    };

    let ((one, other), ()) = tokio::join!(both, release);

    let mut statuses = [&one[0]["status"], &other[0]["status"]];
    statuses.sort_by_key(|status| status.to_string());
    assert_eq!(statuses, ["applied", "duplicate"]);
    assert_eq!(version(&db, mailbox).await, 2);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn changes_to_one_message_from_two_devices_merge(db: PgPool) {
    let (app, joel, mac) = signed_in_user(&db).await;
    let phone = sign_in_with_password(&app).await.body["access_token"]
        .as_str()
        .unwrap()
        .to_owned();
    let mailbox = own_mailbox(&db, joel).await;
    let message = one_message(&db, mailbox).await;

    // Neither has seen the other's.
    let starred = change_flags(&[message], &["starred"], &[]);
    results(&app, &mac, mailbox, &[starred]).await;
    let read = change_flags(&[message], &["read"], &[]);
    results(&app, &phone, mailbox, &[read]).await;

    let (flags, _) = synced(&app, &mac, mailbox, message).await;
    assert_eq!(flags, json!(["read", "starred"]));
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn an_action_that_changes_nothing_is_applied_and_makes_no_version(db: PgPool) {
    let (app, joel, token) = signed_in_user(&db).await;
    let mailbox = own_mailbox(&db, joel).await;
    let read = one_message(&db, mailbox).await;
    mark_read(&db, mailbox, read).await;
    let deleted = one_message(&db, mailbox).await;
    delete_message(&db, mailbox, deleted).await;
    let batch = [change_flags(&[read, deleted], &["read"], &[])];

    let results = results(&app, &token, mailbox, &batch).await;

    assert_eq!(results[0]["status"], "applied");
    assert_eq!(results[0]["version"], 4);
    assert_eq!(version(&db, mailbox).await, 4);
}

/// The most Messages one Action may name fit in a request; one more is rejected.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_rejected_action_doesnt_stop_the_rest_and_stays_rejected(db: PgPool) {
    let (app, joel, token) = signed_in_user(&db).await;
    let mailbox = own_mailbox(&db, joel).await;
    let message = one_message(&db, mailbox).await;
    let mut most = vec![Uuid::nil(); 999];
    most.push(message);
    let mut too_many = most.clone();
    too_many.push(message);
    let too_large = change_flags(&too_many, &["starred"], &[]);

    let first = results(&app, &token, mailbox, std::slice::from_ref(&too_large)).await;
    let next = change_flags(&most, &["read"], &[]);
    let second = results(&app, &token, mailbox, &[next]).await;
    let small = change_flags(&[message], &["read"], &[]);
    let mut reused = change_flags(&[message], &["starred"], &[]);
    reused["id"] = too_large["id"].clone();
    let third = results(&app, &token, mailbox, &[reused, small]).await;

    let rejected = json!({
        "id": too_large["id"], "status": "rejected",
        "problem": {
            "type": "https://posthouse.email/problems/too-large",
            "title": "Too many messages to change at once",
            "status": 413
        }
    });
    assert_eq!(first, json!([rejected]));
    assert_eq!(second[0]["status"], "applied");
    // Under the same ID it stays rejected, and the Action after it is applied.
    assert_eq!(third[0]["status"], "duplicate");
    assert_eq!(third[0]["original"], rejected);
    assert_eq!(third[1]["status"], "applied");
    let (flags, _) = synced(&app, &token, mailbox, message).await;
    assert_eq!(flags, json!(["read"]));
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn nobody_can_act_on_mail_in_a_mailbox_they_cant_open(db: PgPool) {
    let (app, joel, token) = signed_in_user(&db).await;
    let own = own_mailbox(&db, joel).await;
    let ada = user(&db, "ada@example.net", None).await;
    let foreign = own_mailbox(&db, ada).await;
    let theirs = one_message(&db, foreign).await;
    let star = [change_flags(&[theirs], &["starred"], &[])];

    let refused = act(&app, &token, foreign, &star).await;
    // Nor through a Mailbox of their own.
    let through_own = results(&app, &token, own, &star).await;

    assert_eq!(refused.status, StatusCode::NOT_FOUND);
    assert_eq!(refused.problem(), "not-found");
    assert_eq!(through_own[0]["status"], "applied");
    let starred: bool = sqlx::query_scalar("SELECT starred FROM messages WHERE id = $1")
        .bind(theirs)
        .fetch_one(&db)
        .await
        .unwrap();
    assert!(!starred);
    assert_eq!(version(&db, foreign).await, 1);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_batch_the_spec_doesnt_allow_is_a_bad_request_and_changes_nothing(db: PgPool) {
    let (app, joel, token) = signed_in_user(&db).await;
    let mailbox = own_mailbox(&db, joel).await;
    let message = one_message(&db, mailbox).await;
    let star = || change_flags(&[message], &["starred"], &[]);
    let mut unknown_type = star();
    unknown_type["type"] = json!("explode");

    for batch in [
        (0..101).map(|_| star()).collect(),
        vec![star(), unknown_type],
        vec![star(), change_flags(&[message], &["shiny"], &[])],
    ] {
        let response = act(&app, &token, mailbox, &batch).await;

        assert_eq!(response.status, StatusCode::BAD_REQUEST);
        assert_eq!(response.problem(), "bad-request");
    }
    assert_eq!(version(&db, mailbox).await, 1);
}

/// Actions taken before these may have been lost, so none goes ahead of them.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_batch_from_before_a_restore_is_refused_whole_and_leaves_nothing(db: PgPool) {
    let (app, joel, token) = signed_in_user(&db).await;
    let mailbox = own_mailbox(&db, joel).await;
    let message = one_message(&db, mailbox).await;
    let before = history(&db).await;
    let actions = [
        change_flags(&[message], &["starred"], &[]),
        change_flags(&[message], &["read"], &[]),
    ];
    let batch = |history: Uuid| json!({ "history": history, "actions": actions });

    restore(&db).await;
    let refused = act_in(&app, &token, mailbox, batch(before)).await;

    assert_eq!(refused.status, StatusCode::GONE);
    assert_eq!(refused.problem(), "changes-expired");
    let kept: i64 = sqlx::query_scalar("SELECT count(*) FROM action_results")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(kept, 0);
    assert_eq!(synced(&app, &token, mailbox, message).await, (json!([]), 1));
    // Under the same IDs, once the Device names the new history.
    let taken = act_in(&app, &token, mailbox, batch(history(&db).await)).await;
    assert_eq!(taken.body["results"][1]["status"], "applied");
    // One that names none is no batch at all.
    let unnamed = act_in(&app, &token, mailbox, json!({ "actions": actions })).await;
    assert_eq!(unnamed.problem(), "bad-request");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_restore_while_a_batch_waits_for_the_mailbox_refuses_it_too(db: PgPool) {
    let (app, joel, token) = signed_in_user(&db).await;
    let mailbox = own_mailbox(&db, joel).await;
    let message = one_message(&db, mailbox).await;
    let star = [change_flags(&[message], &["starred"], &[])];
    let held = begin(&db, mailbox).await;

    let (refused, ()) = tokio::join!(act(&app, &token, mailbox, &star), async {
        until_blocked(&db, 1).await;
        restore(&db).await;
        drop(held);
    });

    assert_eq!(refused.problem(), "changes-expired");
    assert_eq!(version(&db, mailbox).await, 1);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn results_are_kept_for_90_days_rejections_included(db: PgPool) {
    let (app, joel, token) = signed_in_user(&db).await;
    let mailbox = own_mailbox(&db, joel).await;
    let message = one_message(&db, mailbox).await;
    let applied = change_flags(&[message], &["starred"], &[]);
    let rejected = change_flags(&vec![message; 1001], &["starred"], &[]);
    let forgotten = change_flags(&[message], &["read"], &[]);
    for action in [&applied, &rejected, &forgotten] {
        results(&app, &token, mailbox, std::slice::from_ref(action)).await;
    }
    let age = |days: i32, id: &Value| {
        sqlx::query("UPDATE action_results SET created_at = now() - make_interval(days => $1) WHERE id = $2::uuid")
            .bind(days)
            .bind(id.as_str().unwrap().to_owned())
            .execute(&db)
    };
    age(89, &applied["id"]).await.unwrap();
    age(89, &rejected["id"]).await.unwrap();
    age(91, &forgotten["id"]).await.unwrap();

    cleanup::run(&db).await.unwrap();

    let kept: Vec<String> = sqlx::query_scalar(
        "SELECT result ->> 'status' FROM action_results ORDER BY result ->> 'status'",
    )
    .fetch_all(&db)
    .await
    .unwrap();
    assert_eq!(kept, ["applied", "rejected"]);
}

/// The Message's Labels and version, as a Device syncs them.
async fn labelled(app: &Router, token: &str, mailbox: Uuid, message: Uuid) -> (Vec<Uuid>, i64) {
    let message = synced_message(app, token, mailbox, message).await;
    let mut labels: Vec<Uuid> = serde_json::from_value(message["labels"].clone()).unwrap();
    labels.sort_unstable();
    (labels, message["version"].as_i64().unwrap())
}

fn sorted(mut labels: Vec<Uuid>) -> Vec<Uuid> {
    labels.sort_unstable();
    labels
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn archiving_swaps_inbox_for_archive_and_the_opposite_puts_it_back(db: PgPool) {
    let (app, joel, token) = signed_in_user(&db).await;
    let mailbox = own_mailbox(&db, joel).await;
    let inbox = label(&db, mailbox, "Inbox", Some("inbox")).await;
    let archive = label(&db, mailbox, "Archive", Some("archive")).await;
    let work = label(&db, mailbox, "Work", None).await;
    let at = "2026-12-01T08:00:00Z";
    let named = message(&db, mailbox, "Lunch", at, &[inbox, work]).await;
    let other = message(&db, mailbox, "Dinner", at, &[inbox]).await;
    let before = version(&db, mailbox).await;

    let archived = change_labels(&[named], &[archive], &[inbox]);
    let first = results(&app, &token, mailbox, &[archived]).await;

    assert_eq!(first[0]["status"], "applied");
    assert_eq!(first[0]["version"], before + 1);
    assert_eq!(
        labelled(&app, &token, mailbox, named).await,
        (sorted(vec![archive, work]), before + 1)
    );
    assert_eq!(
        labelled(&app, &token, mailbox, other).await,
        (vec![inbox], before)
    );

    let undone = change_labels(&[named], &[inbox], &[archive]);
    results(&app, &token, mailbox, &[undone]).await;

    assert_eq!(
        labelled(&app, &token, mailbox, named).await,
        (sorted(vec![inbox, work]), before + 2)
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn labels_that_change_nothing_or_have_gone_are_passed_over(db: PgPool) {
    let (app, joel, token) = signed_in_user(&db).await;
    let mailbox = own_mailbox(&db, joel).await;
    let inbox = label(&db, mailbox, "Inbox", Some("inbox")).await;
    let archive = label(&db, mailbox, "Archive", Some("archive")).await;
    let ada = user(&db, "ada@example.net", None).await;
    let foreign = own_mailbox(&db, ada).await;
    let theirs = label(&db, foreign, "Archive", Some("archive")).await;
    let gone = Uuid::now_v7();
    let archived = message(&db, mailbox, "Lunch", "2026-12-01T08:00:00Z", &[archive]).await;
    let before = version(&db, mailbox).await;
    let batch = [
        change_labels(&[archived, gone], &[archive], &[inbox]),
        change_labels(&[archived], &[gone, theirs], &[gone]),
        // In both lists, it ends up removed.
        change_labels(&[archived], &[inbox], &[inbox]),
    ];

    let unchanged = results(&app, &token, mailbox, &batch).await;

    for result in unchanged.as_array().unwrap() {
        assert_eq!(result["status"], "applied");
        assert_eq!(result["version"], before);
    }
    assert_eq!(version(&db, mailbox).await, before);

    // The rest of a change is made all the same.
    let batch = [change_labels(&[archived], &[theirs, inbox], &[archive])];
    results(&app, &token, mailbox, &batch).await;
    let (labels, _) = labelled(&app, &token, mailbox, archived).await;
    assert_eq!(labels, [inbox]);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_change_of_labels_names_no_more_messages_than_a_change_of_flags(db: PgPool) {
    let (app, joel, token) = signed_in_user(&db).await;
    let mailbox = own_mailbox(&db, joel).await;
    let inbox = label(&db, mailbox, "Inbox", Some("inbox")).await;
    let message = one_message(&db, mailbox).await;
    let batch = [change_labels(&vec![message; 1001], &[inbox], &[])];

    let rejected = results(&app, &token, mailbox, &batch).await;

    assert_eq!(rejected[0]["status"], "rejected");
    let (labels, _) = labelled(&app, &token, mailbox, message).await;
    assert!(labels.is_empty());
}

/// The results it has are worth keeping: without them, the Device can't tell what was applied.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_batch_the_server_fails_part_way_answers_with_the_results_it_has(db: PgPool) {
    let (app, joel, token) = signed_in_user(&db).await;
    let mailbox = own_mailbox(&db, joel).await;
    let message = one_message(&db, mailbox).await;
    let batch = [
        change_flags(&[message], &["read"], &[]),
        change_flags(&[message], &["starred"], &[]),
        change_flags(&[message], &["answered"], &[]),
    ];
    sqlx::raw_sql(
        "CREATE FUNCTION fail() RETURNS trigger LANGUAGE plpgsql AS
           $$ BEGIN RAISE EXCEPTION 'broken'; END $$;
         CREATE TRIGGER fail BEFORE UPDATE ON messages
           FOR EACH ROW WHEN (NEW.starred) EXECUTE FUNCTION fail();",
    )
    .execute(&db)
    .await
    .unwrap();

    // One from an engine that knows no such answer, which takes it for a bug.
    let old = act(&app, &token, mailbox, &batch).await;
    let history = &get_signed_in(&app, "/v1/me", &token).await.body["history"];
    let take =
        |actions: &[Value]| json!({ "history": history, "actions": actions, "some_results": true });
    let some = act_in(&app, &token, mailbox, take(&batch)).await;
    let none = act_in(&app, &token, mailbox, take(&batch[1..])).await;

    assert_eq!(old.status, StatusCode::INTERNAL_SERVER_ERROR);
    let some = &some.body["results"];
    assert_eq!(some.as_array().unwrap().len(), 1);
    assert_eq!(some[0]["id"], batch[0]["id"]);
    assert_eq!(some[0]["original"]["status"], "applied");
    assert_eq!(none.status, StatusCode::INTERNAL_SERVER_ERROR);
    let (flags, _) = synced(&app, &token, mailbox, message).await;
    assert_eq!(flags, json!(["read"]));
}

fn delete_forever(messages: &[Uuid]) -> Value {
    json!({ "id": Uuid::now_v7(), "type": "delete_forever", "message_ids": messages })
}

/// What a Device that has synced to `since` hears next.
async fn changes(app: &Router, token: &str, mailbox: Uuid, since: i64) -> Value {
    let path = format!("/v1/mailboxes/{mailbox}/changes?since={since}");
    get_signed_in(app, &path, token).await.body
}

/// Another Device has taken one out of Trash since the person chose, and one has gone already.
#[sqlx::test(migrator = "MIGRATOR")]
async fn deleting_for_good_takes_only_what_is_still_in_trash(db: PgPool) {
    let (app, joel, token) = signed_in_user(&db).await;
    let mailbox = own_mailbox(&db, joel).await;
    let inbox = label(&db, mailbox, "Inbox", Some("inbox")).await;
    let trash = label(&db, mailbox, "Trash", Some("trash")).await;
    let at = "2026-12-01T08:00:00Z";
    let trashed = message(&db, mailbox, "Lunch", at, &[inbox, trash]).await;
    let taken_out = message(&db, mailbox, "Dinner", at, &[inbox]).await;
    let unnamed = message(&db, mailbox, "Tea", at, &[trash]).await;
    let before = version(&db, mailbox).await;
    let raw: Vec<u8> = sqlx::query_scalar("SELECT raw_hash FROM messages WHERE id = $1")
        .bind(trashed)
        .fetch_one(&db)
        .await
        .unwrap();
    let delete = delete_forever(&[trashed, taken_out, Uuid::now_v7()]);

    let done = results(&app, &token, mailbox, std::slice::from_ref(&delete)).await;

    let applied = json!({ "id": delete["id"], "status": "applied", "version": before + 1 });
    assert_eq!(done, json!([applied]));
    // Every other Device hears of it, and of nothing else.
    let heard = changes(&app, &token, mailbox, before).await;
    let marker = json!({ "kind": "message", "id": trashed, "version": before + 1 });
    assert_eq!(heard["deleted"], json!([marker]));
    assert_eq!(heard["messages"], json!([]));
    let left: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM messages ORDER BY id")
        .fetch_all(&db)
        .await
        .unwrap();
    assert_eq!(left, sorted(vec![taken_out, unnamed]));
    // Its Thread goes with it, and the clean-up job hears of its raw message.
    let threads: i64 = sqlx::query_scalar("SELECT count(*) FROM threads")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(threads, 2);
    let noted: Vec<Vec<u8>> = sqlx::query_scalar("SELECT raw_hash FROM uploads")
        .fetch_all(&db)
        .await
        .unwrap();
    assert_eq!(noted, [raw]);

    // Again, as when the answer was lost, and then by another Device that hadn't heard.
    let again = results(&app, &token, mailbox, &[delete, delete_forever(&[trashed])]).await;
    assert_eq!(again[0]["original"], applied);
    assert_eq!(again[1]["status"], "applied");
    assert_eq!(version(&db, mailbox).await, before + 1);
}

/// An upload's row may be days old, and is needed for another day from now.
#[sqlx::test(migrator = "MIGRATOR")]
async fn deleting_a_thousand_for_good_leaves_the_rest_of_a_thread(db: PgPool) {
    let (app, joel, token) = signed_in_user(&db).await;
    let mailbox = own_mailbox(&db, joel).await;
    label(&db, mailbox, "Trash", Some("trash")).await;
    many_messages(&db, mailbox, 1001).await;
    let ids: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM messages ORDER BY received_at")
        .fetch_all(&db)
        .await
        .unwrap();
    // The first two are one Thread.
    for change in [
        "UPDATE messages
         SET thread_id = (SELECT thread_id FROM messages ORDER BY received_at LIMIT 1)
         WHERE id = (SELECT id FROM messages ORDER BY received_at OFFSET 1 LIMIT 1)",
        "DELETE FROM threads t WHERE NOT EXISTS (
           SELECT 1 FROM messages m WHERE m.mailbox_id = t.mailbox_id AND m.thread_id = t.id)",
        "INSERT INTO uploads (mailbox_id, raw_hash, held_at)
         SELECT mailbox_id, raw_hash, now() - interval '2 days' FROM messages
         ORDER BY received_at OFFSET 1 LIMIT 1",
        "INSERT INTO message_labels (mailbox_id, message_id, label_id)
         SELECT m.mailbox_id, m.id, l.id FROM messages m JOIN labels l USING (mailbox_id)",
    ] {
        sqlx::query(change)
            .execute(&mut setup(&db).await)
            .await
            .unwrap();
    }

    let too_many = results(&app, &token, mailbox, &[delete_forever(&ids)]).await;
    assert_eq!(
        too_many[0]["problem"]["type"],
        "https://posthouse.email/problems/too-large"
    );
    let done = results(&app, &token, mailbox, &[delete_forever(&ids[1..])]).await;

    assert_eq!(done[0]["status"], "applied");
    let left: Vec<Uuid> = sqlx::query_scalar(
        "SELECT m.id FROM messages m JOIN threads t
           ON t.mailbox_id = m.mailbox_id AND t.id = m.thread_id",
    )
    .fetch_all(&db)
    .await
    .unwrap();
    assert_eq!(left, ids[..1]);
    let counts: (i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM deletion_markers), (SELECT count(*) FROM threads),
                (SELECT count(*) FROM uploads WHERE held_at > now() - interval '1 day')",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(counts, (1000, 1, 1000));
}
