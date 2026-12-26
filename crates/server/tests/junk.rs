//! What marking mail as Junk, and as not Junk, does to Threads
//! (docs/specs/sync-protocol.md, "Junk changes Threads").

mod common;

use axum::Router;
use axum::body::Body;
use axum::http::StatusCode;
use bytes::Bytes;
use common::checks::StandIns;
use common::mail::*;
use common::*;
use posthouse_server::db::MIGRATOR;
use posthouse_server::ingest::{Ingest, Outcome};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

/// Joel's Mailbox, at an Address mail arrives for, and his signed-in Device.
struct Joel {
    db: PgPool,
    app: Router,
    token: String,
    mailbox: Uuid,
    inbox: Uuid,
    archive: Uuid,
    junk: Uuid,
    trash: Uuid,
    mail: StandIns,
}

/// A Message as a Device syncs it.
#[derive(Clone, Debug, PartialEq)]
struct Synced {
    thread: Uuid,
    version: i64,
    labels: Vec<Uuid>,
}

impl Joel {
    async fn new(db: &PgPool) -> Joel {
        let (app, user, token) = signed_in_user(db).await;
        let mailbox = own_mailbox(db, user).await;
        let workspace = sqlx::query_scalar("SELECT workspace_id FROM mailboxes WHERE id = $1")
            .bind(mailbox)
            .fetch_one(db)
            .await
            .unwrap();
        primary_address(db, workspace, mailbox, "joel@example.com").await;
        sqlx::query("UPDATE domains SET stage = 'verified', dbl_clean_at = now()")
            .execute(&mut setup(db).await)
            .await
            .unwrap();
        Joel {
            inbox: label(db, mailbox, "Inbox", Some("inbox")).await,
            archive: label(db, mailbox, "Archive", Some("archive")).await,
            junk: label(db, mailbox, "Junk", Some("junk")).await,
            trash: label(db, mailbox, "Trash", Some("trash")).await,
            db: db.clone(),
            app,
            token,
            mailbox,
            mail: StandIns::default(),
        }
    }

    /// A message arrives with the Message-ID `<id@x>`, naming those in `refers_to` as its
    /// `References`. Returns its Message.
    async fn arrives(&self, id: &str, subject: &str, refers_to: &[&str]) -> Uuid {
        self.scanned("no action", id, subject, refers_to).await
    }

    /// As `arrives`, with Rspamd's verdict.
    async fn scanned(&self, action: &str, id: &str, subject: &str, refers_to: &[&str]) -> Uuid {
        let references: String = refers_to.iter().map(|id| format!(" <{id}@x>")).collect();
        let raw = format!(
            "X-Rspamd-Action: {action}\r\n\
             From: Ada Lovelace <ada@example.org>\r\n\
             To: joel@example.com\r\n\
             Subject: {subject}\r\n\
             Message-ID: <{id}@x>\r\n\
             References:{references}\r\n\
             \r\n\
             Hello\r\n"
        );
        let outcomes = Ingest::new(self.db.clone(), self.mail.storage())
            .deliver(Bytes::from(raw), &["joel@example.com".into()])
            .await;
        assert_eq!(outcomes, [Outcome::Delivered]);
        sqlx::query_scalar("SELECT id FROM messages WHERE message_id_header = $1")
            .bind(format!("<{id}@x>"))
            .fetch_one(&self.db)
            .await
            .unwrap()
    }

    /// As the app does for mail in the Inbox or Archive.
    fn mark_junk(&self, messages: &[Uuid]) -> Value {
        change(messages, &[self.junk], &[self.inbox, self.archive])
    }

    fn mark_not_junk(&self, messages: &[Uuid]) -> Value {
        change(messages, &[self.inbox], &[self.junk])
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

    async fn synced(&self, message: Uuid) -> Synced {
        let path = format!("/v1/mailboxes/{}/changes?since=0", self.mailbox);
        let page = get_signed_in(&self.app, &path, &self.token).await.body;
        let mut found = page["messages"].as_array().unwrap().iter();
        let found = found.find(|m| m["id"] == json!(message)).unwrap();
        let read = |field: &str| serde_json::from_value(found[field].clone()).unwrap();
        let mut labels: Vec<Uuid> = serde_json::from_value(found["labels"].clone()).unwrap();
        labels.sort_unstable();
        Synced {
            thread: read("thread_id"),
            version: found["version"].as_i64().unwrap(),
            labels,
        }
    }

    async fn thread(&self, message: Uuid) -> Uuid {
        self.synced(message).await.thread
    }

    /// Every Thread the server holds, with its subject key and whether it is Junk's.
    async fn threads(&self) -> Vec<(Uuid, String, bool)> {
        sqlx::query_as("SELECT id, subject_key, junk FROM threads ORDER BY id")
            .fetch_all(&self.db)
            .await
            .unwrap()
    }
}

fn change(messages: &[Uuid], add: &[Uuid], remove: &[Uuid]) -> Value {
    json!({
        "id": Uuid::now_v7(), "type": "change_labels",
        "message_ids": messages, "add": add, "remove": remove
    })
}

fn sorted(mut labels: Vec<Uuid>) -> Vec<Uuid> {
    labels.sort_unstable();
    labels
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_message_marked_as_junk_leaves_its_thread_alone_and_later_mail_never_joins_it(
    db: PgPool,
) {
    let joel = Joel::new(&db).await;
    let lunch = joel.arrives("lunch", "Lunch", &[]).await;
    let spam = joel.arrives("spam", "Re: Lunch", &["lunch"]).await;
    let reply = joel.arrives("reply", "Re: Lunch", &["lunch"]).await;
    let (before, reply_before) = (joel.synced(lunch).await, joel.synced(reply).await);

    let result = joel.act(&joel.mark_junk(&[spam])).await;

    let junk = joel.synced(spam).await;
    assert_ne!(junk.thread, before.thread);
    assert_eq!(junk.labels, [joel.junk]);
    assert_eq!(result["version"], junk.version);
    assert_eq!(joel.synced(lunch).await, before, "the rest are untouched");
    assert_eq!(joel.synced(reply).await, reply_before);
    let own = (junk.thread, "lunch".to_owned(), true);
    assert!(joel.threads().await.contains(&own));

    // One names only the Junk, and the other its Thread's genuine mail too.
    let alone = joel.arrives("alone", "Re: Lunch", &["spam"]).await;
    let answer = joel
        .arrives("answer", "Re: Lunch", &["lunch", "spam"])
        .await;
    assert!(![junk.thread, before.thread].contains(&joel.thread(alone).await));
    assert_eq!(joel.thread(answer).await, before.thread);
    assert_eq!(joel.synced(spam).await, junk);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_reply_taken_out_of_junk_rejoins_its_conversation_in_the_inbox(db: PgPool) {
    let joel = Joel::new(&db).await;
    let lunch = joel.arrives("lunch", "Lunch", &[]).await;
    let reply = joel
        .scanned("add header", "reply", "Re: Lunch", &["lunch"])
        .await;
    let (conversation, junk) = (joel.synced(lunch).await, joel.synced(reply).await);
    assert_ne!(junk.thread, conversation.thread);

    joel.act(&joel.mark_not_junk(&[reply])).await;

    let back = joel.synced(reply).await;
    assert_eq!(back.thread, conversation.thread);
    assert_eq!(back.labels, [joel.inbox]);
    assert!(back.version > junk.version);
    assert_eq!(joel.synced(lunch).await, conversation);
    let threads = joel.threads().await;
    assert_eq!(threads.len(), 1, "the emptied Thread is gone: {threads:?}");

    // Marked again, it leaves again.
    joel.act(&joel.mark_junk(&[reply])).await;
    assert_ne!(joel.thread(reply).await, conversation.thread);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn the_rest_stay_together_when_the_message_that_began_their_thread_leaves(db: PgPool) {
    let joel = Joel::new(&db).await;
    let first = joel.arrives("first", "Lunch", &[]).await;
    let second = joel.arrives("second", "Re: Lunch", &["first"]).await;
    let third = joel.arrives("third", "Re: Lunch", &["first"]).await;
    let thread = joel.thread(first).await;

    joel.act(&joel.mark_junk(&[first])).await;
    let later = joel
        .arrives("later", "Re: Lunch", &["first", "second"])
        .await;

    assert_ne!(joel.thread(first).await, thread);
    for message in [second, third, later] {
        assert_eq!(joel.thread(message).await, thread);
    }

    joel.act(&joel.mark_not_junk(&[first])).await;
    assert_eq!(joel.thread(first).await, thread);
}

/// Its replies came first, while it was in Junk, so each began a Thread.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_message_taken_out_of_junk_joins_the_threads_it_links(db: PgPool) {
    let joel = Joel::new(&db).await;
    let first = joel.scanned("add header", "first", "Lunch", &[]).await;
    let second = joel.arrives("second", "Re: Lunch", &["first"]).await;
    let third = joel.arrives("third", "Re: Lunch", &["first"]).await;
    let dinner = joel.arrives("dinner", "Dinner", &["first"]).await;
    let (kept, moved) = (joel.synced(second).await, joel.synced(third).await);
    let apart = joel.synced(dinner).await;
    assert_ne!(kept.thread, moved.thread);

    let result = joel.act(&joel.mark_not_junk(&[first])).await;

    assert_eq!(joel.thread(first).await, kept.thread, "the earliest stays");
    assert_eq!(joel.synced(second).await, kept);
    let moved = joel.synced(third).await;
    assert_eq!(moved.thread, kept.thread);
    assert_eq!(result["version"], moved.version);
    assert_eq!(joel.synced(dinner).await, apart, "another subject");
    let left: Vec<_> = joel.threads().await.into_iter().map(|t| t.0).collect();
    assert_eq!(left, sorted(vec![kept.thread, apart.thread]));
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn messages_marked_together_each_get_a_thread_and_come_back_to_one(db: PgPool) {
    let joel = Joel::new(&db).await;
    let first = joel.arrives("first", "Lunch", &[]).await;
    let second = joel.arrives("second", "Re: Lunch", &["first"]).await;
    let third = joel.arrives("third", "Re: Lunch", &["second"]).await;
    let thread = joel.thread(first).await;
    // In no order.
    let all = [third, first, second];

    joel.act(&joel.mark_junk(&all)).await;

    let mut own = Vec::new();
    for message in all {
        own.push((joel.thread(message).await, "lunch".to_owned(), true));
    }
    own.sort();
    own.dedup();
    assert_eq!(own.len(), 3);
    assert_eq!(joel.threads().await, own, "the Thread they left is gone");

    joel.act(&joel.mark_not_junk(&all)).await;

    let together = joel.thread(first).await;
    assert_ne!(together, thread);
    assert_eq!(joel.thread(second).await, together);
    assert_eq!(joel.thread(third).await, together);
    assert_eq!(
        joel.threads().await,
        [(together, "lunch".to_owned(), false)]
    );
}

/// A report is in the Thread of the message it is about, whose subject isn't its own.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_message_is_threaded_by_its_own_subject_not_its_threads(db: PgPool) {
    let joel = Joel::new(&db).await;
    let lunch = joel.arrives("lunch", "Lunch", &[]).await;
    let report = joel.arrives("report", "Re: Not delivered", &[]).await;
    let thread = joel.thread(lunch).await;
    sqlx::query("UPDATE messages SET thread_id = $2 WHERE id = $1")
        .bind(report)
        .bind(thread)
        .execute(&db)
        .await
        .unwrap();

    joel.act(&joel.mark_junk(&[report])).await;
    joel.act(&joel.mark_not_junk(&[report])).await;

    let own = joel.thread(report).await;
    assert_ne!(own, thread);
    let key = "not delivered".to_owned();
    assert!(joel.threads().await.contains(&(own, key, false)));
    let answer = joel.arrives("answer", "Not delivered", &["report"]).await;
    assert_eq!(joel.thread(answer).await, own);
}

/// By two Devices, neither of which has heard of the other's change, then by one whose answer was
/// lost.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_message_marked_twice_moves_once(db: PgPool) {
    let joel = Joel::new(&db).await;
    let spam = joel.arrives("spam", "Lunch", &[]).await;
    let first = joel.mark_junk(&[spam]);
    joel.act(&first).await;
    let junk = joel.synced(spam).await;

    let other = joel.act(&joel.mark_junk(&[spam])).await;
    let again = joel.act(&first).await;

    assert_eq!(other["status"], "applied");
    assert_eq!(again["status"], "duplicate");
    assert_eq!(joel.synced(spam).await, junk);
    assert_eq!(version(&db, joel.mailbox).await, junk.version);

    // Nor does the first's retry undo what has been done since.
    joel.act(&joel.mark_not_junk(&[spam])).await;
    let back = joel.synced(spam).await;
    joel.act(&first).await;
    assert_eq!(joel.synced(spam).await, back);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn junk_on_one_device_and_a_delete_on_another_leave_it_in_both(db: PgPool) {
    let joel = Joel::new(&db).await;
    for junk_first in [true, false] {
        let id = format!("spam-{junk_first}");
        let lunch = joel.arrives(&format!("lunch-{junk_first}"), &id, &[]).await;
        let parent = format!("lunch-{junk_first}");
        let spam = joel.arrives(&id, &id, &[&parent]).await;
        let mut actions = [joel.mark_junk(&[spam]), change(&[spam], &[joel.trash], &[])];
        if !junk_first {
            actions.reverse();
        }

        for action in &actions {
            joel.act(action).await;
        }

        let both = joel.synced(spam).await;
        assert_eq!(both.labels, sorted(vec![joel.junk, joel.trash]));
        assert_ne!(both.thread, joel.thread(lunch).await);

        // Out of Trash, it is Junk still. Out of Junk first, it stays in Trash.
        if junk_first {
            joel.act(&change(&[spam], &[], &[joel.trash])).await;
            let junk = joel.synced(spam).await;
            assert_eq!((junk.labels, junk.thread), (vec![joel.junk], both.thread));
        } else {
            joel.act(&joel.mark_not_junk(&[spam])).await;
            let trashed = joel.synced(spam).await;
            assert_eq!(trashed.labels, sorted(vec![joel.inbox, joel.trash]));
            assert_eq!(trashed.thread, joel.thread(lunch).await);
        }
    }
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn junk_on_one_device_and_an_archive_on_another_leave_it_in_junk(db: PgPool) {
    let joel = Joel::new(&db).await;
    for junk_first in [true, false] {
        let id = format!("spam-{junk_first}");
        let spam = joel.arrives(&id, &id, &[]).await;
        let thread = joel.thread(spam).await;
        let mut actions = [
            joel.mark_junk(&[spam]),
            change(&[spam], &[joel.archive], &[joel.inbox]),
        ];
        if !junk_first {
            actions.reverse();
        }

        for action in &actions {
            joel.act(action).await;
        }

        let junk = joel.synced(spam).await;
        assert!(junk.labels.contains(&joel.junk));
        assert!(!junk.labels.contains(&joel.inbox));
        // The later change stands beside the earlier one.
        assert_eq!(junk.labels.contains(&joel.archive), junk_first);
        assert_ne!(junk.thread, thread);

        // Marked by a third, it is Junk already, so it only leaves Archive.
        joel.act(&joel.mark_junk(&[spam])).await;
        let again = joel.synced(spam).await;
        assert_eq!((again.labels, again.thread), (vec![joel.junk], junk.thread));
    }
}

/// The backup was made before the Message was marked, so its result went with the change.
#[sqlx::test(migrator = "MIGRATOR")]
async fn an_action_sent_again_after_a_restore_moves_the_message_again(db: PgPool) {
    let joel = Joel::new(&db).await;
    let lunch = joel.arrives("lunch", "Lunch", &[]).await;
    let spam = joel.arrives("spam", "Re: Lunch", &["lunch"]).await;
    let thread = joel.thread(lunch).await;
    let action = joel.mark_junk(&[spam]);
    joel.act(&action).await;
    let lost = joel.thread(spam).await;

    for (undo, id) in [
        ("DELETE FROM action_results WHERE $1 <> $2", thread),
        ("UPDATE messages SET thread_id = $2 WHERE id = $1", thread),
        ("DELETE FROM threads WHERE $1 <> $2 AND id = $2", lost),
        (
            "UPDATE message_labels SET label_id = $2 WHERE message_id = $1",
            joel.inbox,
        ),
    ] {
        let undone = sqlx::query(undo).bind(spam).bind(id).execute(&db).await;
        assert_eq!(undone.unwrap().rows_affected(), 1, "{undo}");
    }
    restore(&db).await;

    let result = joel.act(&action).await;

    assert_eq!(result["status"], "applied");
    let junk = joel.synced(spam).await;
    assert!(![thread, lost].contains(&junk.thread));
    assert_eq!(junk.labels, [joel.junk]);
    assert_eq!(joel.thread(lunch).await, thread);
}
