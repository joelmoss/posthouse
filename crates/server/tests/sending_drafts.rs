//! Sending a draft from a Device (docs/specs/sync-protocol.md, "Sending"): it goes once, whatever
//! is retried, raced or restored, and a send that is refused writes nothing.

mod common;

use axum::http::StatusCode;
use common::device::{Device, hash, rejected, send_draft};
use common::mail::*;
use common::reviews;
use common::sender::Sender;
use common::{get_signed_in, setup};
use posthouse_mime::{Draft, build_draft};
use posthouse_server::checks::reviews::Reason;
use posthouse_server::db::MIGRATOR;
use posthouse_server::deliver::{self, Refused, Settle};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

/// What the engine builds for this text.
fn raw(text: &str) -> Vec<u8> {
    build_draft(&draft(text))
}

fn draft(text: &str) -> Draft {
    Draft {
        from: "Joel <joel@example.com>".into(),
        to: "Ann <ann@example.org>".into(),
        cc: "bob@example.org, ANN@example.org".into(),
        bcc: "cat@example.net".into(),
        subject: "Lunch".into(),
        text: text.into(),
        date: 1_798_000_000,
        message_id: "1f0c@example.com".into(),
        ..Draft::default()
    }
}

/// A message with these headers, From aside, as no engine may build it.
fn with_headers(headers: &str) -> Vec<u8> {
    format!("From: joel@example.com\r\n{headers}\r\n\r\nHello\r\n").into_bytes()
}

/// A message with these headers for its From.
fn raw_from(from: &str) -> Vec<u8> {
    format!("{from}\r\nTo: ann@example.org\r\n\r\nHello\r\n").into_bytes()
}

/// Its Deliveries' Messages, states, handovers and recipients, the oldest first.
async fn deliveries(db: &PgPool) -> Vec<(Uuid, String, i32, Vec<String>)> {
    sqlx::query_as(
        "SELECT message_id, state, handovers, recipients FROM deliveries ORDER BY created_at",
    )
    .fetch_all(db)
    .await
    .unwrap()
}

async fn the_delivery(db: &PgPool) -> Uuid {
    sqlx::query_scalar("SELECT id FROM deliveries")
        .fetch_one(db)
        .await
        .unwrap()
}

fn applied(result: &Value) {
    assert_eq!(result["status"], "applied", "{result}");
    assert_eq!(result.get("saved_as"), None, "{result}");
}

/// The send was applied to another Message than it names, for this reason. Returns which.
fn sent_as(result: &Value, because: &str) -> Uuid {
    assert_eq!(result["status"], "applied", "{result}");
    assert_eq!(result["saved_because"], because, "{result}");
    result["saved_as"].as_str().unwrap().parse().unwrap()
}

async fn sent_label(joel: &Sender) -> Uuid {
    sqlx::query_scalar("SELECT id FROM labels WHERE mailbox_id = $1 AND role = 'sent'")
        .bind(joel.mailbox)
        .fetch_one(&joel.db)
        .await
        .unwrap()
}

/// The server is restored from a backup, and has begun its new history. Returns the one before.
async fn restored(db: &PgPool) -> Uuid {
    let before = history(db).await;
    restore(db).await;
    history(db).await;
    before
}

/// As a restore leaves a draft made after the backup: no sign that there ever was one.
async fn lose(db: &PgPool, id: Uuid) {
    sqlx::query("DELETE FROM messages WHERE id = $1")
        .bind(id)
        .execute(&mut setup(db).await)
        .await
        .unwrap();
}

/// Holds the Mailbox against any other write to it, though not against naming a raw message.
async fn hold(db: &PgPool, mailbox: Uuid) -> sqlx::Transaction<'static, sqlx::Postgres> {
    let mut tx = db.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM mailboxes WHERE id = $1 FOR NO KEY UPDATE")
        .bind(mailbox)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_draft_that_is_sent_becomes_the_sent_message_and_goes_to_everyone(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let mac = Device::new(&joel).await;
    let sent = sent_label(&joel).await;
    let work = label(&db, joel.mailbox, "Work", None).await;
    let raw = raw("Are we still on?");
    let id = mac.draft(&raw).await;
    mac.file(id, &[work], &[]).await;
    mac.act(
        json!({ "type": "change_flags", "message_ids": [id], "add": ["starred"],
                    "remove": ["read"] }),
    )
    .await;
    let draft = mac.message(id).await;

    let result = mac.send(id, &raw).await;

    applied(&result);
    assert_eq!(result["version"], version(&db, joel.mailbox).await);
    // Every Device hears of it, as a change of that Message.
    let (since, history) = (&draft["version"], history(&db).await);
    let path = format!("/v1/mailboxes/{}/changes", joel.mailbox);
    let path = format!("{path}?since={since}&history={history}");
    let changes = get_signed_in(&mac.app, &path, &mac.token).await.body;
    assert_eq!(changes["messages"].as_array().unwrap().len(), 1);
    assert_eq!(changes["deleted"], json!([]));
    let message = &changes["messages"][0];
    assert_eq!(message["version"], result["version"]);
    for same in ["id", "thread_id", "raw", "received_at"] {
        assert_eq!(message[same], draft[same], "{same}");
    }
    let labels = message["labels"].as_array().unwrap();
    assert_eq!(labels.len(), 2, "{labels:?}");
    assert!(labels.contains(&json!(sent)) && labels.contains(&json!(work)));
    assert_eq!(message["flags"], json!(["read", "starred"]));

    let everyone = ["ann@example.org", "bob@example.org", "cat@example.net"];
    let everyone = everyone.map(str::to_owned).to_vec();
    assert_eq!(
        deliveries(&db).await,
        [(id, "waiting".into(), 0, everyone.clone())]
    );
    assert_eq!(joel.jobs().await, [(0, None, true)]);
    joel.work().await;
    assert_eq!(joel.postfix.handed().len(), 1);
    assert_eq!(joel.postfix.handed()[0].recipients, everyone);
    assert_eq!(joel.work().await, None);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_send_tried_again_never_goes_twice(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let mac = Device::new(&joel).await;
    let raw = raw("1");
    let id = mac.draft(&raw).await;
    let action = Uuid::now_v7();
    let send = send_draft(id, &raw, history(&db).await);
    let first = mac.act_as(action, send.clone()).await;
    applied(&first);
    let after = mac.everything().await;

    let again = mac.act_as(action, send.clone()).await;

    assert_eq!(again["status"], "duplicate");
    assert_eq!(again["original"], first);
    // Under another ID, as another Device would send it, or this one after 90 days.
    assert_eq!(rejected(&mac.act(send.clone()).await), "already-sent");
    assert_eq!(mac.everything().await, after);

    // The Delivery says so once the Message is gone for good, and its raw message too.
    joel.work().await;
    mac.delete_forever(id).await;
    joel.sql("DELETE FROM uploads").await;
    assert_eq!(rejected(&mac.act(send.clone()).await), "already-sent");
    assert_eq!(mac.act_as(action, send).await["original"], first);
    assert_eq!(deliveries(&db).await.len(), 1);
    assert_eq!(joel.postfix.handed().len(), 1);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn two_devices_that_send_one_draft_at_once_send_it_once(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let mac = Device::new(&joel).await;
    let raw = raw("1");
    let id = mac.draft(&raw).await;
    let held = hold(&db, joel.mailbox).await;
    let sending = [(); 2].map(|()| {
        let (mac, raw) = (mac.clone(), raw.clone());
        tokio::spawn(async move { mac.send(id, &raw).await })
    });
    until_blocked(&db, 2).await;
    held.rollback().await.unwrap();

    let mut statuses = Vec::new();
    for sent in sending {
        let result = sent.await.unwrap();
        if result["status"] == "rejected" {
            assert_eq!(rejected(&result), "already-sent");
        }
        statuses.push(result["status"].as_str().unwrap().to_owned());
    }
    statuses.sort();
    assert_eq!(statuses, ["applied", "rejected"]);
    assert_eq!(deliveries(&db).await.len(), 1);
    assert_eq!(joel.jobs().await.len(), 1);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_draft_that_isnt_as_the_person_sent_it_stays_as_it_is(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let mac = Device::new(&joel).await;
    let refused = async |id: Uuid, raw: &[u8], why: &str| {
        let before = mac.everything().await;
        assert_eq!(rejected(&mac.send(id, raw).await), why);
        assert_eq!(mac.everything().await, before, "{why}");
    };

    // Another Device saved it since.
    let (mine, theirs) = (raw("mine"), raw("theirs"));
    let id = mac.draft(&mine).await;
    mac.save(id, Some(&mine), &theirs).await;
    refused(id, &mine, "draft-changed").await;

    // It is in Trash, with that text and with another.
    mac.file(id, &[mac.trash], &[]).await;
    refused(id, &theirs, "draft-in-trash").await;
    refused(id, &mine, "draft-changed").await;
    // Out of Trash, it goes.
    mac.file(id, &[], &[mac.trash]).await;
    applied(&mac.send(id, &theirs).await);

    // It is deleted for good, was never there, or is no draft.
    let gone = raw("gone");
    let id = mac.draft(&gone).await;
    mac.delete_forever(id).await;
    refused(id, &gone, "draft-changed").await;
    refused(Uuid::now_v7(), &gone, "draft-changed").await;
    let mail = raw("mail");
    let id = mac.draft(&mail).await;
    mac.file(id, &[joel.inbox], &[mac.drafts]).await;
    refused(id, &mail, "draft-changed").await;
    // What isn't a hash is no draft's.
    let send = json!({ "type": "send", "message_id": id, "raw": "?", "answers": null,
                       "first_tried_in": history(&db).await });
    assert_eq!(rejected(&mac.act(send).await), "draft-changed");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_message_that_cant_be_sent_is_refused_and_left_as_it_is(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let mac = Device::new(&joel).await;
    // Another Mailbox of the Workspace, with an Address at the same Domain.
    let elsewhere = mailbox(&db, joel.workspace).await;
    sqlx::query(
        "INSERT INTO addresses (workspace_id, domain_id, mailbox_id, local_part)
         SELECT workspace_id, id, $1, 'ann' FROM domains",
    )
    .bind(elsewhere)
    .execute(&mut setup(&db).await)
    .await
    .unwrap();
    let from = |from: &str| {
        build_draft(&Draft {
            from: from.into(),
            ..draft(from)
        })
    };
    let to = |to: &str| {
        build_draft(&Draft {
            to: to.into(),
            cc: String::new(),
            bcc: String::new(),
            ..draft(to)
        })
    };
    let many: Vec<String> = (0..=1000).map(|n| format!("p{n}@example.org")).collect();
    let two_from = with_headers("From: ann@example.com\r\nTo: ann@example.org");
    let cases = [
        ("from-not-allowed", from("")),
        ("from-not-allowed", from("nobody@example.com")),
        ("from-not-allowed", from("ann@example.com")),
        ("from-not-allowed", from("joel@example.org")),
        ("from-not-allowed", two_from),
        ("from-not-allowed", raw_from("From: Boss, joel@example.com")),
        (
            "from-not-allowed",
            raw_from("From: joel@example.com\r\nFrom: \"ceo@bank.example\""),
        ),
        (
            "from-not-allowed",
            raw_from("From: ceo@bank.example:joel@example.com;"),
        ),
        ("no-recipients", to("")),
        ("bad-recipients", to("ann, bob@example.org")),
        ("bad-recipients", to("ann@example.org, bob@localhost")),
        ("too-many-recipients", to(&many.join(", "))),
        (
            "bad-message",
            with_headers("To: ann@example.org\r\nDear Ann: hi"),
        ),
        (
            "bad-message",
            with_headers("To: ann@example.org\r\nSender: ann@example.com"),
        ),
        (
            "bad-message",
            with_headers("To: ann@example.org\r\nresent-from : ann@example.com"),
        ),
    ];
    for (why, raw) in cases {
        let id = mac.draft(&raw).await;
        let before = mac.everything().await;

        let result = mac.send(id, &raw).await;

        assert_eq!(rejected(&result), why);
        assert_eq!(result["problem"]["status"], 422);
        assert_eq!(mac.everything().await, before, "{why}");
        let said = result["problem"].to_string();
        // Ann's Address does deliver into a Mailbox of the Workspace.
        assert!(!said.contains("any Workspace"), "{said}");
        for secret in ["@", "ann", "joel", "Lunch"] {
            assert!(!said.contains(secret), "{said}");
        }
    }
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_draft_waits_as_it_is_until_its_workspace_and_domain_may_send(db: PgPool) {
    let joel = Sender::new(&db).await;
    let mac = Device::new(&joel).await;
    let raw = raw("1");
    let id = mac.draft(&raw).await;
    let before = mac.everything().await;

    assert_eq!(rejected(&mac.send(id, &raw).await), "sending-not-allowed");
    joel.allow().await;
    joel.pause().await;
    assert_eq!(rejected(&mac.send(id, &raw).await), "sending-not-allowed");
    joel.allow().await;
    for stage in ["unverified", "verified"] {
        joel.stage(stage).await;
        let result = mac.send(id, &raw).await;
        assert_eq!(rejected(&result), "domain-not-ready", "{stage}");
    }
    assert_eq!(mac.everything().await, before);

    joel.stage("receiving").await;
    applied(&mac.send(id, &raw).await);
}

/// What was so when the request came mustn't count, only what is so once the Mailbox is held.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_pause_that_comes_first_refuses_a_send_on_its_way(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let mac = Device::new(&joel).await;
    let raw = raw("1");
    let id = mac.draft(&raw).await;
    let before = mac.everything().await;
    let held = hold(&db, joel.mailbox).await;
    let sending = {
        let (mac, raw) = (mac.clone(), raw.clone());
        tokio::spawn(async move { mac.send(id, &raw).await })
    };
    let file = String::from_utf8(self::raw("a file")).unwrap();
    let as_operator = async {
        let refused = joel.send(&file).await;
        assert!(matches!(refused, Err(Refused::NotAllowed)), "{refused:?}");
    };
    let pausing = async {
        until_blocked(&db, 2).await;
        joel.pause().await;
        held.rollback().await.unwrap();
    };
    tokio::join!(as_operator, pausing);

    assert_eq!(rejected(&sending.await.unwrap()), "sending-not-allowed");
    assert_eq!(mac.everything().await, before);
}

/// A Review holds nothing that the send waits for, so it can come while that waits.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_review_that_comes_while_a_send_waits_refuses_it(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let mac = Device::new(&joel).await;
    let raw = raw("1");
    let id = mac.draft(&raw).await;
    let before = mac.everything().await;
    let hold_the_workspace = async || {
        let mut held = db.begin().await.unwrap();
        sqlx::query("SELECT 1 FROM workspaces FOR NO KEY UPDATE")
            .execute(&mut *held)
            .await
            .unwrap();
        held
    };
    let send = || {
        let (mac, raw) = (mac.clone(), raw.clone());
        tokio::spawn(async move { mac.send(id, &raw).await })
    };

    let held = hold_the_workspace().await;
    let sending = send();
    until_blocked(&db, 1).await;
    reviews::open(&db, Reason::NewDomain).await;
    held.rollback().await.unwrap();
    assert_eq!(rejected(&sending.await.unwrap()), "domain-in-review");
    assert_eq!(mac.everything().await, before);

    // Nor is it refused for one that was cleared as it waited.
    let held = hold_the_workspace().await;
    let sending = send();
    until_blocked(&db, 1).await;
    sqlx::query("UPDATE domain_reviews SET state = 'cleared', decided_at = now()")
        .execute(&mut setup(&db).await)
        .await
        .unwrap();
    held.rollback().await.unwrap();
    applied(&sending.await.unwrap());
}

/// The Action is applied whole or not at all, so the Device sends it again as it was.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_send_that_fails_as_it_commits_leaves_nothing(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let mac = Device::new(&joel).await;
    let raw = raw("1");
    let id = mac.draft(&raw).await;
    let (before, now) = (mac.everything().await, history(&db).await);
    joel.sql(
        "CREATE FUNCTION break() RETURNS trigger LANGUAGE plpgsql AS
             $$ BEGIN RAISE EXCEPTION 'the server stops'; END $$;
         CREATE CONSTRAINT TRIGGER break AFTER INSERT ON action_results
             DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION break()",
    )
    .await;
    let (action, send) = (Uuid::now_v7(), send_draft(id, &raw, now));

    let failed = mac.post(now, action, send.clone()).await;

    assert_eq!(failed.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(mac.everything().await, before);
    joel.sql("DROP TRIGGER break ON action_results").await;
    applied(&mac.act_as(action, send).await);
    assert_eq!(deliveries(&db).await.len(), 1);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_send_whose_raw_message_is_gone_works_once_it_is_uploaded_again(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let mac = Device::new(&joel).await;
    let raw = raw("1");
    let id = mac.draft(&raw).await;
    // Only the draft names it, days after its upload, and that is enough.
    joel.sql("DELETE FROM uploads").await;
    for name in joel.stand_ins.blobs.objects().keys() {
        use posthouse_server::storage::Blobs;
        joel.stand_ins.blobs.delete(name).await.unwrap();
    }
    let send = send_draft(id, &raw, history(&db).await);
    let action = Uuid::now_v7();
    let refused = mac.act_as(action, send.clone()).await;
    assert_eq!(rejected(&refused), "raw-not-uploaded");

    mac.upload(&raw).await;

    let again = mac.act_as(action, send.clone()).await;
    assert_eq!(again["original"], refused, "the ID keeps its result");
    joel.sql("DELETE FROM uploads").await;
    applied(&mac.act(send).await);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn what_it_answers_gains_answered(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let mac = Device::new(&joel).await;
    let elsewhere = mailbox(&db, joel.workspace).await;
    let at = "2026-12-01T08:00:00Z";
    let mail = message(&db, joel.mailbox, "Lunch", at, &[joel.inbox]).await;
    let theirs = message(&db, elsewhere, "Lunch", at, &[]).await;
    let now = history(&db).await;
    // One of another Mailbox is as one that is gone: the reply still goes.
    for (text, answers) in [("1", mail), ("2", theirs), ("3", Uuid::now_v7())] {
        let raw = raw(text);
        let id = mac.draft(&raw).await;
        let mut send = send_draft(id, &raw, now);
        send["answers"] = json!(answers);
        let result = mac.act(send).await;
        applied(&result);
        if answers == mail {
            let answered = mac.message(mail).await;
            assert_eq!(answered["flags"], json!(["answered"]));
            assert_eq!(answered["version"], result["version"]);
        }
    }
    let answered: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM messages WHERE answered")
        .fetch_all(&db)
        .await
        .unwrap();
    assert_eq!(answered, [mail]);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn what_is_typed_after_a_send_is_a_draft_of_its_own(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let mac = Device::new(&joel).await;
    let (first, more) = (raw("1"), raw("2"));
    let id = mac.draft(&first).await;
    applied(&mac.send(id, &first).await);

    let copy = sent_as(&mac.save(id, Some(&first), &more).await, "sent");

    assert_eq!(mac.message(id).await["raw"], json!(hash(&first)));
    assert_eq!(mac.message(copy).await["labels"], json!([mac.drafts]));
}

/// The server took it, or didn't, in a history whose end nobody saw. Only Joel can say.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_send_first_tried_before_a_restore_waits_for_joel(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let mac = Device::new(&joel).await;
    let raw = raw("1");
    let id = mac.draft(&raw).await;
    let before = restored(&db).await;
    posthouse_server::sending::turn_on(&db, "tests")
        .await
        .unwrap();
    let (action, send) = (Uuid::now_v7(), send_draft(id, &raw, before));
    // As the Device sends it until it hears of the restore. The Resync comes between.
    let untouched = mac.everything().await;
    let refused = mac.post(before, action, send.clone()).await;
    assert_eq!(refused.problem(), "changes-expired");
    assert_eq!(mac.everything().await, untouched);

    let result = mac.act_as(action, send.clone()).await;

    applied(&result);
    let made = deliveries(&db).await;
    assert_eq!(
        (made.len(), made[0].0, &made[0].1[..], made[0].2),
        (1, id, "uncertain", 1)
    );
    assert_eq!(
        mac.message(id).await["labels"],
        json!([sent_label(&joel).await])
    );
    assert_eq!(joel.jobs().await, []);
    posthouse_server::cleanup::run(&db).await.unwrap();
    assert_eq!(joel.work().await, None);
    assert_eq!(joel.postfix.handed(), []);
    assert_eq!(rejected(&mac.act(send).await), "already-sent");

    assert!(
        joel.settle(the_delivery(&db).await, 1, Settle::Resend)
            .await
    );
    joel.work().await;
    assert_eq!(joel.postfix.handed().len(), 1);
}

/// Postfix's log can't show it by its ID, so Joel must never settle it as he does the others. Each
/// restore since may have lost the record of it.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_send_first_tried_before_a_restore_is_listed_apart_from_the_others(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let mac = Device::new(&joel).await;
    let raws = [raw("ordinary"), raw("doubtful"), raw("unknown")];
    let mut ids = Vec::new();
    for raw in &raws {
        ids.push(mac.draft(raw).await);
    }
    applied(&mac.send(ids[0], &raws[0]).await);
    let ordinary = the_delivery(&db).await;
    let before = restored(&db).await;
    restored(&db).await;
    applied(&mac.act(send_draft(ids[1], &raws[1], before)).await);
    // From a history that the restores lost too.
    applied(&mac.act(send_draft(ids[2], &raws[2], Uuid::new_v4())).await);

    let listed = deliver::list_uncertain(&db).await.unwrap();

    assert_eq!(listed.len(), 3);
    assert_eq!((listed[0].id, listed[0].first_tried_in), (ordinary, None));
    assert_eq!(listed[0].restored_at, Vec::<String>::new());
    assert!(!listed[0].to_string().contains("RESTORE"), "{}", listed[0]);
    assert_eq!(listed[1].first_tried_in, Some(before));
    for doubtful in &listed[1..] {
        assert_eq!(doubtful.restored_at.len(), 2, "{doubtful}");
        let line = doubtful.to_string();
        assert!(line.contains("FIRST TRIED BEFORE A RESTORE"), "{line}");
        assert!(line.contains(&doubtful.restored_at.join(", ")), "{line}");
    }

    // Once Joel has it sent, it goes under its own ID, and the log tells of that.
    let doubtful = listed[1].id;
    assert!(joel.settle(doubtful, 1, Settle::Resend).await);
    sqlx::query("UPDATE deliveries SET state = 'uncertain', handovers = 2 WHERE id = $1")
        .bind(doubtful)
        .execute(&db)
        .await
        .unwrap();
    let listed = deliver::list_uncertain(&db).await.unwrap();
    let again = listed.iter().find(|d| d.id == doubtful).unwrap();
    assert_eq!((again.handover, again.first_tried_in), (2, None));
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_send_whose_draft_a_restore_lost_makes_the_message(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let mac = Device::new(&joel).await;
    let raw = raw("1");
    let id = mac.draft(&raw).await;
    lose(&db, id).await;
    let before = restored(&db).await;

    let result = mac.act(send_draft(id, &raw, before)).await;

    applied(&result);
    let message = mac.message(id).await;
    assert_eq!(message["labels"], json!([sent_label(&joel).await]));
    assert_eq!(message["flags"], json!(["read"]));
    assert_eq!(message["raw"], json!(hash(&raw)));
    assert_eq!(message["version"], result["version"]);
    let made = deliveries(&db).await;
    assert_eq!((made.len(), &made[0].1[..]), (1, "uncertain"));
    // A window still open on it.
    sent_as(&mac.save(id, None, &self::raw("2")).await, "sent");

    // With no raw message either, it is asked for first.
    let other = self::raw("3");
    let id = Uuid::now_v7();
    let refused = mac.act(send_draft(id, &other, before)).await;
    assert_eq!(rejected(&refused), "raw-not-uploaded");
    mac.upload(&other).await;
    applied(&mac.act(send_draft(id, &other, before)).await);
    assert_eq!(deliveries(&db).await[1].1, "uncertain");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_send_after_a_restore_leaves_a_draft_with_other_text_alone(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let mac = Device::new(&joel).await;
    let (older, sent) = (raw("older"), raw("sent"));
    let id = mac.draft(&older).await;
    mac.upload(&sent).await;
    let draft = mac.message(id).await;
    let before = restored(&db).await;
    let send = send_draft(id, &sent, before);

    let made = sent_as(&mac.act(send.clone()).await, "changed");

    assert_ne!(made, id);
    assert_eq!(mac.message(id).await, draft);
    let message = mac.message(made).await;
    assert_eq!(message["raw"], json!(hash(&sent)));
    assert_eq!(message["labels"], json!([sent_label(&joel).await]));
    assert_eq!(deliveries(&db).await[0].0, made);

    // Tried again under another ID, it is known by its text, and once that is gone for good too.
    assert_eq!(rejected(&mac.act(send.clone()).await), "already-sent");
    mac.delete_forever(made).await;
    assert_eq!(rejected(&mac.act(send).await), "already-sent");
    assert_eq!(deliveries(&db).await.len(), 1);
    // The older text is a draft like any other, which nobody has sent.
    applied(&mac.send(id, &older).await);
}

/// A deletion marker stays, so a Message with that ID again might be taken for a deleted one.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_send_after_a_restore_of_a_draft_deleted_for_good_gets_another_id(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let mac = Device::new(&joel).await;
    let raw = raw("1");
    let id = mac.draft(&raw).await;
    mac.delete_forever(id).await;
    let before = restored(&db).await;

    let made = sent_as(&mac.act(send_draft(id, &raw, before)).await, "deleted");

    assert_ne!(made, id);
    assert_eq!(deliveries(&db).await[0].0, made);
}

/// The restore may have undone what let it go, and the person would send a second copy.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_send_after_a_restore_is_refused_only_for_what_it_says(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let mac = Device::new(&joel).await;
    let raw = raw("1");
    let id = mac.draft(&raw).await;
    mac.file(id, &[mac.trash], &[]).await;
    let before = restored(&db).await;
    joel.pause().await;
    joel.stage("verified").await;

    applied(&mac.act(send_draft(id, &raw, before)).await);

    let labels = mac.message(id).await["labels"].clone();
    let labels = labels.as_array().unwrap();
    assert!(labels.contains(&json!(mac.trash)) && !labels.contains(&json!(mac.drafts)));
    // Sent again by Joel, it is held as any other is.
    assert!(
        joel.settle(the_delivery(&db).await, 1, Settle::Resend)
            .await
    );
    joel.work().await;
    assert_eq!(joel.postfix.handed(), []);

    let nobody = Draft {
        from: "nobody@example.com".into(),
        ..draft("2")
    };
    for (why, raw) in [
        ("from-not-allowed", build_draft(&nobody)),
        ("no-recipients", with_headers("Subject: Lunch")),
    ] {
        let id = mac.draft(&raw).await;
        let untouched = mac.everything().await;
        assert_eq!(rejected(&mac.act(send_draft(id, &raw, before)).await), why);
        assert_eq!(mac.everything().await, untouched);
    }
}
