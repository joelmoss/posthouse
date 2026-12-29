//! Removing stored raw messages that nothing needs (docs/deleted-mail.md), and never one that
//! something does, whatever happens at the same moment.

mod common;

use axum::Router;
use axum::body::Body;
use axum::extract::connect_info::MockConnectInfo;
use axum::http::StatusCode;
use bytes::Bytes;
use common::checks::StandIns;
use common::mail::*;
use common::*;
use futures_util::future::BoxFuture;
use posthouse_server::audit::Actor;
use posthouse_server::cleanup;
use posthouse_server::daily_limit::DailyLimits;
use posthouse_server::db::MIGRATOR;
use posthouse_server::deliver;
use posthouse_server::http::router;
use posthouse_server::ingest::{Ingest, Outcome};
use posthouse_server::jobs::{self, Kinds, NewJob, Ran};
use posthouse_server::state::{AppState, Settings};
use posthouse_server::storage::blobs::{Memory, S3, S3Settings};
use posthouse_server::storage::{self, BlobError, Blobs, Storage, clean_up};
use serde_json::{Value, json};
use sqlx::{AssertSqlSafe, PgPool};
use std::net::SocketAddr;
use std::ops::Range;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;
use tokio::task::JoinHandle;
use uuid::Uuid;

/// A moment at which a test can hold the object storage.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Moment {
    /// Someone has been told the object is there, or isn't, and hasn't acted on it.
    Asked,
    BeforePut,
    BeforeDelete,
    AfterDelete,
}

/// Where a call is held, until the test lets it go on.
struct Stop {
    moment: Moment,
    reached: Semaphore,
    go: Semaphore,
}

impl Stop {
    async fn reached(&self) {
        let reached = tokio::time::timeout(Duration::from_secs(60), self.reached.acquire()).await;
        reached.expect("nothing got there").unwrap().forget();
    }

    fn go_on(&self) {
        self.go.add_permits(1);
    }
}

/// Object storage that holds the next call to reach a [`Moment`].
struct Held {
    blobs: Arc<dyn Blobs>,
    stop: Mutex<Option<Arc<Stop>>>,
    deletes: AtomicUsize,
}

impl Held {
    fn stop_at(&self, moment: Moment) -> Arc<Stop> {
        let stop = Arc::new(Stop {
            moment,
            reached: Semaphore::new(0),
            go: Semaphore::new(0),
        });
        *self.stop.lock().unwrap() = Some(stop.clone());
        stop
    }

    async fn pass(&self, moment: Moment) {
        let stop = self
            .stop
            .lock()
            .unwrap()
            .take_if(|stop| stop.moment == moment);
        if let Some(stop) = stop {
            stop.reached.add_permits(1);
            stop.go.acquire().await.unwrap().forget();
        }
    }
}

impl Blobs for Held {
    fn size<'a>(&'a self, name: &'a str) -> BoxFuture<'a, Result<Option<u64>, BlobError>> {
        Box::pin(async move {
            let size = self.blobs.size(name).await;
            self.pass(Moment::Asked).await;
            size
        })
    }

    fn put<'a>(&'a self, name: &'a str, bytes: Bytes) -> BoxFuture<'a, Result<(), BlobError>> {
        Box::pin(async move {
            self.pass(Moment::BeforePut).await;
            self.blobs.put(name, bytes).await
        })
    }

    fn read<'a>(
        &'a self,
        name: &'a str,
        range: Range<u64>,
    ) -> BoxFuture<'a, Result<Bytes, BlobError>> {
        self.blobs.read(name, range)
    }

    fn list<'a>(
        &'a self,
        prefix: &'a str,
        limit: usize,
    ) -> BoxFuture<'a, Result<Vec<String>, BlobError>> {
        self.blobs.list(prefix, limit)
    }

    fn delete<'a>(&'a self, name: &'a str) -> BoxFuture<'a, Result<(), BlobError>> {
        self.blobs.delete(name)
    }

    fn delete_once<'a>(&'a self, name: &'a str) -> BoxFuture<'a, Result<(), BlobError>> {
        Box::pin(async move {
            self.pass(Moment::BeforeDelete).await;
            self.deletes.fetch_add(1, Ordering::Relaxed);
            let deleted = self.blobs.delete_once(name).await;
            self.pass(Moment::AfterDelete).await;
            deleted
        })
    }
}

/// Joel's Mailbox, which joel@example.com delivers into, and his signed-in Device.
#[derive(Clone)]
struct Joel {
    db: PgPool,
    memory: Arc<Memory>,
    blobs: Arc<Held>,
    app: Router,
    token: String,
    workspace: Uuid,
    mailbox: Uuid,
}

const DAY_OLD: &str = "25 hours";

fn raw(text: &str) -> Vec<u8> {
    format!(
        "From: Joel <joel@example.com>\r\nTo: ada@example.org\r\nSubject: Lunch\r\n\r\n{text}\r\n"
    )
    .into_bytes()
}

impl Joel {
    async fn new(db: &PgPool) -> Joel {
        let memory = Arc::new(Memory::default());
        Self::storing_in(db, memory.clone(), memory).await
    }

    async fn storing_in(db: &PgPool, blobs: Arc<dyn Blobs>, memory: Arc<Memory>) -> Joel {
        let user = user(db, ADDRESS, Some(PASSWORD)).await;
        let mailbox = own_mailbox(db, user).await;
        let workspace = sqlx::query_scalar("SELECT workspace_id FROM mailboxes")
            .fetch_one(db)
            .await
            .unwrap();
        primary_address(db, workspace, mailbox, "joel@example.com").await;
        for sql in [
            "UPDATE domains SET stage = 'sending_ready', dbl_clean_at = now()",
            "UPDATE workspaces SET sending_allowed = true, sending_first_allowed_at = now()",
        ] {
            sqlx::query(sql)
                .execute(&mut setup(db).await)
                .await
                .unwrap();
        }
        for (name, role) in [
            ("Inbox", "inbox"),
            ("Junk", "junk"),
            ("Sent", "sent"),
            ("Drafts", "drafts"),
            ("Trash", "trash"),
        ] {
            label(db, mailbox, name, Some(role)).await;
        }
        let blobs = Arc::new(Held {
            blobs,
            stop: Mutex::default(),
            deletes: AtomicUsize::new(0),
        });
        let mut state = AppState::new(db.clone(), Settings::default()).unwrap();
        state.checks = StandIns::default().checks();
        state.storage.blobs = blobs.clone();
        let app = router(state).layer(MockConnectInfo(SocketAddr::from(CALLER)));
        let signed_in = sign_in_with_password(&app).await;
        Joel {
            db: db.clone(),
            memory,
            blobs,
            app,
            token: signed_in.body["access_token"].as_str().unwrap().to_owned(),
            workspace,
            mailbox,
        }
    }

    fn storage(&self) -> Storage {
        Storage {
            blobs: self.blobs.clone(),
            master_key: StandIns::default().master_key(),
        }
    }

    /// Stores a raw message that nothing names, held for this Mailbox `ago`.
    async fn left_behind(&self, mailbox: Uuid, raw: &[u8], ago: &str) {
        let storage = self.storage();
        let key = storage
            .key_for_delivery(&self.db, &Actor::Operator("test".into()), self.workspace)
            .await
            .unwrap();
        let raw = Bytes::copy_from_slice(raw);
        let stored = storage.store(&self.db, &key, mailbox, raw).await;
        let hash = stored.unwrap().unwrap();
        self.held(mailbox, &hash, ago).await;
    }

    async fn held(&self, mailbox: Uuid, hash: &storage::Hash, ago: &str) {
        sqlx::query(
            "INSERT INTO uploads VALUES ($1, $2, now() - $3::interval)
             ON CONFLICT (mailbox_id, raw_hash) DO UPDATE SET held_at = EXCLUDED.held_at",
        )
        .bind(mailbox)
        .bind(&hash[..])
        .bind(ago)
        .execute(&self.db)
        .await
        .unwrap();
    }

    /// Makes everything held so far, and every removal begun, a day older.
    async fn a_day_passes(&self) {
        for sql in [
            "UPDATE uploads SET held_at = held_at - interval '25 hours'",
            "UPDATE raw_removals SET began_at = began_at - interval '25 hours'",
        ] {
            sqlx::query(sql).execute(&self.db).await.unwrap();
        }
    }

    async fn is_stored(&self, raw: &[u8]) -> bool {
        let storage = self.storage();
        let mut conn = self.db.acquire().await.unwrap();
        let key = storage.key(&mut conn, self.workspace).await.unwrap();
        let name = key.unwrap().object_name(&storage::hash(raw));
        self.blobs.blobs.size(&name).await.unwrap().is_some()
    }

    fn kinds(&self) -> Kinds {
        clean_up::kinds(Kinds::default(), &self.db, &self.storage())
    }

    /// Queues the job and runs it, and whatever it queues in its turn. Returns how many ran.
    async fn clean_up(&self) -> usize {
        self.queue_clean_up().await;
        let mut runs = 0;
        while let Some(ran) = jobs::run_next(&self.db, &self.kinds()).await.unwrap() {
            assert!(matches!(ran, Ran::Finished(_)), "{ran:?}");
            runs += 1;
        }
        runs
    }

    async fn queue_clean_up(&self) {
        // With no key, so that two can run at once.
        let mut conn = self.db.acquire().await.unwrap();
        let job = NewJob::new(clean_up::JOB);
        jobs::queue(&mut conn, job).await.unwrap();
    }

    /// Starts the job on a worker of its own.
    async fn start_clean_up(&self) -> JoinHandle<Option<Ran>> {
        self.queue_clean_up().await;
        let (db, kinds) = (self.db.clone(), self.kinds());
        tokio::spawn(async move { jobs::run_next(&db, &kinds).await.unwrap() })
    }

    async fn arrive(&self, raw: &[u8]) -> Outcome {
        let ingest = Ingest::new(self.db.clone(), self.storage());
        let to = ["joel@example.com".to_owned()];
        ingest.deliver(Bytes::copy_from_slice(raw), &to).await[0]
    }

    async fn ask(&self, method: &str, raw: &[u8], body: Vec<u8>) -> StatusCode {
        let hash = storage::hex(&storage::hash(raw));
        let path = format!("/v1/mailboxes/{}/raw/{hash}", self.mailbox);
        let request = request(method, &path)
            .header("authorization", format!("Bearer {}", self.token))
            .body(Body::from(body))
            .unwrap();
        send(&self.app, request).await.status
    }

    async fn save(&self, id: Uuid, base: Option<&[u8]>, raw: &[u8]) -> Value {
        let hash = |raw: &[u8]| storage::hex(&storage::hash(raw));
        let save = json!({ "type": "save_draft", "message_id": id,
                           "base_raw": base.map(hash), "raw": hash(raw) });
        self.act(save).await
    }

    /// Sends one Action, and returns its result.
    async fn act(&self, mut action: Value) -> Value {
        action["id"] = json!(Uuid::now_v7());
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

    /// Moves this Mailbox's Message with this raw message to Trash, and returns the Action that
    /// deletes it for good.
    async fn unwanted(&self, raw: &[u8]) -> Value {
        let id: Uuid =
            sqlx::query_scalar("SELECT id FROM messages WHERE mailbox_id = $1 AND raw_hash = $2")
                .bind(self.mailbox)
                .bind(&storage::hash(raw)[..])
                .fetch_one(&self.db)
                .await
                .unwrap();
        let trash: Uuid =
            sqlx::query_scalar("SELECT id FROM labels WHERE mailbox_id = $1 AND role = 'trash'")
                .bind(self.mailbox)
                .fetch_one(&self.db)
                .await
                .unwrap();
        let binned = json!({ "type": "change_labels", "message_ids": [id],
                             "add": [trash], "remove": [] });
        assert_eq!(self.act(binned).await["status"], "applied");
        json!({ "type": "delete_forever", "message_ids": [id], "drafts": {} })
    }

    async fn send(&self, raw: &[u8]) -> Uuid {
        let actor = Actor::Operator("test".into());
        let storage = self.storage();
        let limits = DailyLimits::LOCAL;
        let from = "joel@example.com";
        deliver::send(&self.db, &storage, limits, &actor, from, raw.into())
            .await
            .unwrap()
    }

    /// Does what makes something rely on the raw message, and says whether something now does.
    async fn rely(&self, how: Relying, raw: &[u8]) -> bool {
        match how {
            Relying::Arriving => {
                assert_eq!(self.arrive(raw).await, Outcome::Delivered);
                true
            }
            Relying::Sending => {
                self.send(raw).await;
                true
            }
            Relying::Uploading => {
                let answer = self.ask("PUT", raw, raw.to_vec()).await;
                assert_eq!(answer, StatusCode::NO_CONTENT);
                true
            }
            Relying::Asking => match self.ask("HEAD", raw, vec![]).await {
                StatusCode::OK => true,
                StatusCode::NOT_FOUND => false,
                other => panic!("{other}"),
            },
            Relying::Saving => self.was_applied(&self.save(Uuid::now_v7(), None, raw).await),
            Relying::SendingAgain => {
                let send = json!({ "type": "send", "message_id": Uuid::now_v7(),
                                   "raw": storage::hex(&storage::hash(raw)), "answers": null,
                                   "first_tried_in": Uuid::now_v7() });
                let was_sent = self.was_applied(&self.act(send).await);
                // Only its Delivery keeps it from here on.
                sqlx::query("DELETE FROM messages WHERE raw_hash = $1")
                    .bind(&storage::hash(raw)[..])
                    .execute(&mut setup(&self.db).await)
                    .await
                    .unwrap();
                was_sent
            }
        }
    }

    /// Whether the Action was, or was told that the raw message isn't there.
    fn was_applied(&self, result: &Value) -> bool {
        if result["status"] == "applied" {
            return true;
        }
        let kind = result["problem"]["type"].as_str().unwrap();
        assert!(kind.ends_with("raw-not-uploaded"), "{result}");
        false
    }

    async fn count(&self, sql: &'static str) -> i64 {
        sqlx::query_scalar(sql).fetch_one(&self.db).await.unwrap()
    }
}

/// How something comes to rely on a raw message.
#[derive(Clone, Copy, Debug)]
enum Relying {
    Arriving,
    Sending,
    Uploading,
    Asking,
    Saving,
    /// A draft that a restore lost, first sent before that, so that only an upload has its text.
    SendingAgain,
}

const EVERY_WAY: [Relying; 6] = [
    Relying::Arriving,
    Relying::Sending,
    Relying::Uploading,
    Relying::Asking,
    Relying::Saving,
    Relying::SendingAgain,
];

#[sqlx::test(migrator = "MIGRATOR")]
async fn the_hourly_clean_up_has_what_nothing_needs_removed(db: PgPool) {
    let joel = Joel::new(&db).await;
    cleanup::run(&db).await.unwrap();
    let queued = "SELECT count(*) FROM jobs WHERE kind = 'raw-clean-up'";
    assert_eq!(joel.count(queued).await, 0, "there is nothing to look at");
    joel.left_behind(joel.mailbox, &raw("1"), DAY_OLD).await;

    cleanup::run(&db).await.unwrap();
    cleanup::run(&db).await.unwrap();

    assert_eq!(joel.count(queued).await, 1);
    // Those the clean-up queues for the Domain.
    sqlx::query("DELETE FROM jobs WHERE kind <> 'raw-clean-up'")
        .execute(&db)
        .await
        .unwrap();
    joel.clean_up().await;
    assert!(!joel.is_stored(&raw("1")).await);
    assert_eq!(joel.count("SELECT count(*) FROM uploads").await, 0);
    assert_eq!(joel.count("SELECT count(*) FROM raw_removals").await, 0);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn what_a_message_anywhere_in_the_workspace_names_is_kept(db: PgPool) {
    let joel = Joel::new(&db).await;
    let raw = raw("1");
    assert_eq!(joel.arrive(&raw).await, Outcome::Delivered);
    // The row that is old is of another Mailbox, which nothing in it names.
    let other = mailbox(&db, joel.workspace).await;
    joel.left_behind(other, &raw, DAY_OLD).await;
    joel.a_day_passes().await;

    joel.clean_up().await;
    assert!(joel.is_stored(&raw).await);
    assert_eq!(
        joel.count("SELECT count(*) FROM uploads").await,
        0,
        "it isn't looked at again while a Message names it"
    );

    // Deleted for good, which notes it, it goes a day later.
    let id = sqlx::query_scalar("SELECT id FROM messages")
        .fetch_one(&db)
        .await
        .unwrap();
    delete_message(&db, joel.mailbox, id).await;
    joel.held(joel.mailbox, &storage::hash(&raw), "23 hours")
        .await;
    joel.clean_up().await;
    assert!(joel.is_stored(&raw).await);
    joel.a_day_passes().await;
    joel.clean_up().await;
    assert!(!joel.is_stored(&raw).await);
}

/// What may still name a raw message whose Message a Device deleted for good.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StillNamed {
    Nowhere,
    InAnotherMailbox,
    ByADelivery,
    /// The same mail comes again within the day.
    ByMailThatCame,
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn what_a_device_deletes_for_good_is_removed_a_day_later_unless_it_is_named(db: PgPool) {
    let joel = Joel::new(&db).await;
    for still in [
        StillNamed::Nowhere,
        StillNamed::InAnotherMailbox,
        StillNamed::ByADelivery,
        StillNamed::ByMailThatCame,
    ] {
        let raw = raw(&format!("{still:?}"));
        if still == StillNamed::ByADelivery {
            joel.send(&raw).await;
            sqlx::query("DELETE FROM jobs").execute(&db).await.unwrap();
        } else {
            assert_eq!(joel.arrive(&raw).await, Outcome::Delivered);
        }
        if still == StillNamed::InAnotherMailbox {
            let other = mailbox(&db, joel.workspace).await;
            let copy = message(&db, other, "Lunch", "2026-01-01T00:00:00Z", &[]).await;
            sqlx::query("UPDATE messages SET raw_hash = $2 WHERE id = $1")
                .bind(copy)
                .bind(&storage::hash(&raw)[..])
                .execute(&mut setup(&db).await)
                .await
                .unwrap();
        }
        // Its row from when it came is dropped, so that only the delete says when it stopped being
        // named.
        joel.a_day_passes().await;
        joel.clean_up().await;
        assert_eq!(joel.count("SELECT count(*) FROM uploads").await, 0);

        let delete = joel.unwanted(&raw).await;
        assert_eq!(joel.act(delete).await["status"], "applied");
        joel.clean_up().await;
        assert!(
            joel.is_stored(&raw).await,
            "{still:?}: a day has yet to pass"
        );
        if still == StillNamed::ByMailThatCame {
            assert_eq!(joel.arrive(&raw).await, Outcome::Delivered);
        }
        joel.a_day_passes().await;
        joel.clean_up().await;

        let is_named = still != StillNamed::Nowhere;
        assert_eq!(joel.is_stored(&raw).await, is_named, "{still:?}");
        sqlx::query("DELETE FROM uploads")
            .execute(&db)
            .await
            .unwrap();
    }
}

/// Which of the two has locks that the other waits for, and what it is waiting for itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum First {
    /// The delete holds the Mailbox, and is about to note the raw message.
    DeleteBeforeItNotes,
    /// It has noted it, and is about to delete the Message.
    DeleteBeforeItDeletes,
    /// The Device's request holds the object and the Mailbox, and is about to note it.
    AskBeforeItNotes,
}

/// Both take the Mailbox and then the `uploads` row, so neither can have what the other waits for.
#[sqlx::test(migrator = "MIGRATOR")]
async fn asking_for_what_is_deleted_for_good_never_deadlocks(db: PgPool) {
    let joel = Joel::new(&db).await;
    for method in ["HEAD", "PUT"] {
        for first in [
            First::DeleteBeforeItNotes,
            First::DeleteBeforeItDeletes,
            First::AskBeforeItNotes,
        ] {
            let case = format!("{method}, {first:?}");
            let raw = raw(&case);
            assert_eq!(joel.arrive(&raw).await, Outcome::Delivered);
            let delete = joel.unwanted(&raw).await;
            let table = if first == First::DeleteBeforeItDeletes {
                "messages"
            } else {
                "uploads"
            };
            // Whoever comes to this row waits there, with all it has taken so far.
            let mut held = db.begin().await.unwrap();
            let hold = format!("SELECT 1 FROM {table} WHERE raw_hash = $1 FOR UPDATE");
            sqlx::query(AssertSqlSafe(hold))
                .bind(&storage::hash(&raw)[..])
                .execute(&mut *held)
                .await
                .unwrap();
            let deleting = || {
                let (joel, delete) = (joel.clone(), delete.clone());
                tokio::spawn(async move { joel.act(delete).await })
            };
            let asking = || {
                let (joel, raw) = (joel.clone(), raw.clone());
                tokio::spawn(async move { joel.ask(method, &raw, raw.clone()).await })
            };
            let blocked = async |count| {
                let blocked =
                    tokio::time::timeout(Duration::from_secs(20), until_blocked(&db, count));
                blocked
                    .await
                    .unwrap_or_else(|_| panic!("{case}: {count} didn't wait"));
            };

            let (deleted, asked) = if first == First::AskBeforeItNotes {
                let asked = asking();
                blocked(1).await;
                let deleted = deleting();
                (deleted, asked)
            } else {
                let deleted = deleting();
                blocked(1).await;
                (deleted, asking())
            };
            blocked(2).await;
            held.rollback().await.unwrap();

            // The victim of a deadlock would hear of an error.
            assert_eq!(deleted.await.unwrap()["status"], "applied", "{case}");
            let ok = if method == "HEAD" {
                StatusCode::OK
            } else {
                StatusCode::NO_CONTENT
            };
            assert_eq!(asked.await.unwrap(), ok, "{case}");
            assert_eq!(joel.count("SELECT count(*) FROM messages").await, 0);
            joel.clean_up().await;
            assert!(joel.is_stored(&raw).await, "{case}");
            sqlx::query("DELETE FROM jobs").execute(&db).await.unwrap();
        }
    }
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn what_an_unfinished_delivery_names_is_kept_until_it_is_finished(db: PgPool) {
    let joel = Joel::new(&db).await;
    let raw = raw("1");
    let delivery = joel.send(&raw).await;
    let id = sqlx::query_scalar("SELECT id FROM messages")
        .fetch_one(&db)
        .await
        .unwrap();
    delete_message(&db, joel.mailbox, id).await;
    sqlx::query("DELETE FROM jobs").execute(&db).await.unwrap();

    for (state, needed) in [
        ("waiting", true),
        ("handing_over", true),
        ("uncertain", true),
        ("handed_over", false),
        ("failed", false),
    ] {
        sqlx::query("UPDATE deliveries SET state = $2 WHERE id = $1")
            .bind(delivery)
            .bind(state)
            .execute(&db)
            .await
            .unwrap();
        joel.left_behind(joel.mailbox, &raw, DAY_OLD).await;

        joel.clean_up().await;

        assert_eq!(joel.is_stored(&raw).await, needed, "{state}");
        // Nothing says when the Delivery is finished, so its row stays for it to be looked at
        // again.
        let rows = joel.count("SELECT count(*) FROM uploads").await;
        assert_eq!(rows, i64::from(needed), "{state}");
    }
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn what_any_mailbox_of_the_workspace_held_in_the_last_day_is_kept(db: PgPool) {
    let joel = Joel::new(&db).await;
    let raw = raw("1");
    joel.left_behind(joel.mailbox, &raw, "23 hours").await;
    joel.clean_up().await;
    assert!(joel.is_stored(&raw).await);

    let other = mailbox(&db, joel.workspace).await;
    joel.left_behind(other, &raw, "23 hours").await;
    joel.held(joel.mailbox, &storage::hash(&raw), DAY_OLD).await;
    joel.clean_up().await;
    assert!(joel.is_stored(&raw).await);

    joel.a_day_passes().await;
    joel.clean_up().await;
    assert!(!joel.is_stored(&raw).await);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn another_workspaces_copy_is_neither_removed_nor_a_reason_to_keep_this_one(db: PgPool) {
    let joel = Joel::new(&db).await;
    let raw = raw("1");
    joel.left_behind(joel.mailbox, &raw, DAY_OLD).await;
    let elsewhere = workspace(&db, "Elsewhere").await;
    let theirs = Joel {
        workspace: elsewhere,
        mailbox: mailbox(&db, elsewhere).await,
        ..joel.clone()
    };
    theirs.left_behind(theirs.mailbox, &raw, "1 hour").await;

    joel.clean_up().await;

    assert!(!joel.is_stored(&raw).await);
    assert!(theirs.is_stored(&raw).await);
}

/// A backup can hold a Delivery that has finished since, whose Message had been deleted for good,
/// and whose raw message the job then removed. `missing-raw` must name that one, or nobody knows
/// of it.
#[sqlx::test(migrator = "MIGRATOR")]
async fn what_the_job_keeps_for_a_delivery_is_missed_when_it_is_gone(db: PgPool) {
    let joel = Joel::new(&db).await;
    let raw = raw("1");
    let delivery = joel.send(&raw).await;
    let id = sqlx::query_scalar("SELECT id FROM messages")
        .fetch_one(&db)
        .await
        .unwrap();
    delete_message(&db, joel.mailbox, id).await;
    let key = {
        let mut conn = db.acquire().await.unwrap();
        joel.storage().key(&mut conn, joel.workspace).await.unwrap()
    };
    let name = key.unwrap().object_name(&storage::hash(&raw));
    assert!(joel.storage().missing(&db).await.unwrap().is_empty());
    joel.blobs.blobs.delete(&name).await.unwrap();

    for (state, needed) in [
        ("waiting", true),
        ("handing_over", true),
        ("uncertain", true),
        ("handed_over", false),
        ("failed", false),
    ] {
        sqlx::query("UPDATE deliveries SET state = $2 WHERE id = $1")
            .bind(delivery)
            .bind(state)
            .execute(&db)
            .await
            .unwrap();
        let missing = joel.storage().missing(&db).await.unwrap();
        assert_eq!(missing.contains(&name), needed, "{state}");
        assert_eq!(missing.len(), usize::from(needed), "{state}");
    }
}

/// The row stays so that the same report isn't filed again. The report was a Message.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_report_whose_message_was_deleted_is_not_kept(db: PgPool) {
    let joel = Joel::new(&db).await;
    let delivery = joel.send(&raw("sent")).await;
    let report = raw("report");
    sqlx::query(
        "INSERT INTO delivery_reports (delivery_id, raw_hash, from_postfix) VALUES ($1, $2, true)",
    )
    .bind(delivery)
    .bind(&storage::hash(&report)[..])
    .execute(&db)
    .await
    .unwrap();
    joel.left_behind(joel.mailbox, &report, DAY_OLD).await;
    sqlx::query("DELETE FROM jobs").execute(&db).await.unwrap();

    joel.clean_up().await;

    assert!(!joel.is_stored(&report).await);
    assert!(joel.is_stored(&raw("sent")).await);
}

/// The job has found that nothing needs the raw message, and is about to delete it.
#[sqlx::test(migrator = "MIGRATOR")]
async fn what_comes_to_need_it_between_the_check_and_the_delete_has_a_copy(db: PgPool) {
    let joel = Joel::new(&db).await;
    for how in EVERY_WAY {
        let raw = raw(&format!("{how:?}"));
        joel.left_behind(joel.mailbox, &raw, DAY_OLD).await;
        let stop = joel.blobs.stop_at(Moment::BeforeDelete);
        let job = joel.start_clean_up().await;
        stop.reached().await;

        let relying = {
            let (joel, raw) = (joel.clone(), raw.clone());
            tokio::spawn(async move { joel.rely(how, &raw).await })
        };
        // It waits for the job, or hears that the raw message isn't there.
        tokio::select! {
            () = until_blocked(&db, 1) => {}
            () = tokio::time::sleep(Duration::from_millis(300)) => {}
        }
        stop.go_on();
        assert!(matches!(job.await.unwrap(), Some(Ran::Finished(_))));

        let relies = relying.await.unwrap();
        assert_eq!(joel.is_stored(&raw).await, relies, "{how:?}");
        sqlx::query("DELETE FROM jobs").execute(&db).await.unwrap();
    }
}

/// It has been told that the object is there, so it writes none, and hasn't committed what names
/// it.
#[sqlx::test(migrator = "MIGRATOR")]
async fn what_has_seen_the_object_and_not_named_it_yet_keeps_it(db: PgPool) {
    let joel = Joel::new(&db).await;
    for how in EVERY_WAY {
        let raw = raw(&format!("{how:?}"));
        joel.left_behind(joel.mailbox, &raw, DAY_OLD).await;
        let stop = joel.blobs.stop_at(Moment::Asked);
        let relying = {
            let (joel, raw) = (joel.clone(), raw.clone());
            tokio::spawn(async move { joel.rely(how, &raw).await })
        };
        stop.reached().await;

        joel.clean_up().await;
        stop.go_on();

        assert!(relying.await.unwrap(), "{how:?}");
        assert!(joel.is_stored(&raw).await, "{how:?}");
        sqlx::query("DELETE FROM jobs").execute(&db).await.unwrap();
    }
}

/// It has the object's lock, and its row isn't committed for the job to see.
#[sqlx::test(migrator = "MIGRATOR")]
async fn what_is_about_to_hold_it_is_passed_over(db: PgPool) {
    let joel = Joel::new(&db).await;
    let raw = raw("1");
    joel.left_behind(joel.mailbox, &raw, DAY_OLD).await;
    let mut held = db.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM mailboxes FOR UPDATE")
        .execute(&mut *held)
        .await
        .unwrap();
    let arriving = {
        let (joel, raw) = (joel.clone(), raw.clone());
        tokio::spawn(async move { joel.arrive(&raw).await })
    };
    until_blocked(&db, 1).await;

    let stop = joel.blobs.stop_at(Moment::BeforeDelete);
    let mut job = joel.start_clean_up().await;
    let passed_over = tokio::select! {
        ran = &mut job => matches!(ran.unwrap(), Some(Ran::Finished(_))),
        () = stop.reached() => false,
    };
    held.rollback().await.unwrap();

    assert_eq!(arriving.await.unwrap(), Outcome::Delivered);
    assert!(passed_over, "it was about to be deleted");
    assert!(joel.is_stored(&raw).await);
}

async fn arrives_as_it_is_removed(joel: &Joel, times: usize) {
    joel.left_behind(joel.mailbox, &raw("alone"), DAY_OLD).await;
    let started = Instant::now();
    let alone = joel.start_clean_up().await.await.unwrap();
    assert!(matches!(alone, Some(Ran::Finished(_))));
    let takes = started.elapsed();
    let removed = &joel.blobs.deletes;
    assert_eq!(removed.swap(0, Ordering::Relaxed), 1);
    sqlx::query("DELETE FROM jobs")
        .execute(&joel.db)
        .await
        .unwrap();
    for time in 0..times {
        let raw = raw(&format!("{} {time}", joel.workspace));
        joel.left_behind(joel.mailbox, &raw, DAY_OLD).await;
        let job = joel.start_clean_up().await;
        // From before the job begins to after it ends, however fast this machine is.
        tokio::time::sleep(takes * (time as u32 % 40) / 30).await;

        assert_eq!(joel.arrive(&raw).await, Outcome::Delivered);
        assert!(matches!(job.await.unwrap(), Some(Ran::Finished(_))));

        assert!(joel.is_stored(&raw).await, "lost at time {time}");
        sqlx::query("DELETE FROM jobs")
            .execute(&joel.db)
            .await
            .unwrap();
    }
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn mail_arriving_as_the_same_message_is_removed_never_loses_its_copy(db: PgPool) {
    let joel = Joel::new(&db).await;
    arrives_as_it_is_removed(&joel, 100).await;
    let removed = joel.blobs.deletes.load(Ordering::Relaxed);
    assert!(removed > 0 && removed < 100, "{removed} came first");
}

/// The same on a real object storage. CI's Rust job has none, so its local stack job runs this one.
#[sqlx::test(migrator = "MIGRATOR")]
#[ignore = "needs the local stack's object storage, and the bucket bin/dev smoke makes"]
async fn on_s3_mail_arriving_as_the_same_message_is_removed_never_loses_its_copy(db: PgPool) {
    let s3 = S3::new(&S3Settings {
        bucket: "smoke".into(),
        ..S3Settings::local()
    })
    .unwrap();
    let joel = Joel::storing_in(&db, Arc::new(s3), Arc::default()).await;

    arrives_as_it_is_removed(&joel, 100).await;

    let prefix = format!("workspaces/{}/raw/", joel.workspace);
    // One that isn't there is deleted.
    let gone = format!("{prefix}gone");
    joel.blobs.delete_once(&gone).await.unwrap();
    assert_eq!(joel.blobs.list(&prefix, 1000).await.unwrap().len(), 100);
    delete_every_message(&joel).await;
    joel.clean_up().await;
    assert!(joel.blobs.list(&prefix, 1).await.unwrap().is_empty());
}

/// Deletes them for good, a day ago, as the Action does.
async fn delete_every_message(joel: &Joel) {
    let sql = "INSERT INTO uploads SELECT mailbox_id, raw_hash, now() - interval '25 hours'
               FROM messages
               ON CONFLICT (mailbox_id, raw_hash) DO UPDATE SET held_at = EXCLUDED.held_at";
    for sql in [sql, "DELETE FROM messages"] {
        sqlx::query(sql)
            .execute(&mut setup(&joel.db).await)
            .await
            .unwrap();
    }
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_job_stopped_between_the_row_and_the_object_is_finished_later(db: PgPool) {
    let joel = Joel::new(&db).await;
    for moment in [Moment::BeforeDelete, Moment::AfterDelete] {
        let raw = raw(&format!("{moment:?}"));
        joel.left_behind(joel.mailbox, &raw, DAY_OLD).await;
        let stop = joel.blobs.stop_at(moment);
        let job = joel.start_clean_up().await;
        stop.reached().await;
        job.abort();
        assert!(job.await.unwrap_err().is_cancelled());

        // Its delete may yet land, so for a few minutes nobody may rely on the object.
        let old = "SELECT count(*) FROM uploads WHERE held_at < now() - interval '1 day'";
        assert_eq!(joel.count(old).await, 0);
        assert_eq!(joel.arrive(&raw).await, Outcome::TryLater);
        joel.clean_up().await;
        assert_eq!(joel.count("SELECT count(*) FROM raw_removals").await, 1);

        joel.a_day_passes().await;
        joel.clean_up().await;
        assert!(!joel.is_stored(&raw).await, "{moment:?}");
        assert_eq!(joel.count("SELECT count(*) FROM raw_removals").await, 0);
        assert_eq!(joel.arrive(&raw).await, Outcome::Delivered);
        assert!(joel.is_stored(&raw).await);
    }
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn mail_that_comes_after_a_job_stopped_part_way_keeps_its_copy(db: PgPool) {
    let joel = Joel::new(&db).await;
    let raw = raw("1");
    joel.left_behind(joel.mailbox, &raw, DAY_OLD).await;
    let stop = joel.blobs.stop_at(Moment::BeforeDelete);
    let job = joel.start_clean_up().await;
    stop.reached().await;
    job.abort();
    let _ = job.await;
    sqlx::query("UPDATE raw_removals SET began_at = now() - interval '6 minutes'")
        .execute(&db)
        .await
        .unwrap();

    assert_eq!(joel.arrive(&raw).await, Outcome::Delivered);
    joel.clean_up().await;
    joel.a_day_passes().await;
    joel.clean_up().await;

    assert!(joel.is_stored(&raw).await);
    assert_eq!(joel.count("SELECT count(*) FROM raw_removals").await, 0);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_delete_that_fails_is_tried_again(db: PgPool) {
    let joel = Joel::new(&db).await;
    joel.left_behind(joel.mailbox, &raw("1"), DAY_OLD).await;
    joel.memory.refuse_deletes(true);
    joel.queue_clean_up().await;
    let ran = jobs::run_next(&db, &joel.kinds()).await.unwrap();
    assert!(matches!(ran, Some(Ran::Failed { .. })), "{ran:?}");
    assert!(joel.is_stored(&raw("1")).await);

    joel.memory.refuse_deletes(false);
    joel.a_day_passes().await;
    joel.clean_up().await;

    assert!(!joel.is_stored(&raw("1")).await);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn two_workers_remove_each_once(db: PgPool) {
    let joel = Joel::new(&db).await;
    let raws: Vec<Vec<u8>> = (0..30).map(|i| raw(&i.to_string())).collect();
    for raw in &raws {
        joel.left_behind(joel.mailbox, raw, DAY_OLD).await;
    }
    // The first stops with one in hand, which the second passes over.
    let stop = joel.blobs.stop_at(Moment::BeforeDelete);
    let first = joel.start_clean_up().await;
    stop.reached().await;
    joel.clean_up().await;
    assert_eq!(joel.blobs.deletes.load(Ordering::Relaxed), 29);
    stop.go_on();

    assert!(matches!(first.await.unwrap(), Some(Ran::Finished(_))));
    assert_eq!(joel.blobs.deletes.load(Ordering::Relaxed), 30);
    for raw in &raws {
        assert!(!joel.is_stored(raw).await);
    }
    // Both at once, from the start.
    for raw in &raws {
        joel.left_behind(joel.mailbox, raw, DAY_OLD).await;
    }
    let workers = [joel.start_clean_up().await, joel.start_clean_up().await];
    for worker in workers {
        assert!(matches!(worker.await.unwrap(), Some(Ran::Finished(_))));
    }
    joel.clean_up().await;
    assert_eq!(joel.blobs.deletes.load(Ordering::Relaxed), 60);
    assert!(joel.memory.objects().is_empty());
}

/// A save holds the Mailbox, and then takes the `uploads` row of what it replaces. Asking whether
/// that is there takes both too, and must take the Mailbox first.
#[sqlx::test(migrator = "MIGRATOR")]
async fn asking_for_what_a_save_replaces_never_deadlocks(db: PgPool) {
    let joel = Joel::new(&db).await;
    let raw = raw("1");
    joel.ask("PUT", &raw, raw.clone()).await;
    let saved = joel.save(Uuid::now_v7(), None, &raw).await;
    assert_eq!(saved["status"], "applied");
    // As it is once the draft is a day old, and the job has looked at it.
    joel.a_day_passes().await;
    joel.clean_up().await;
    assert_eq!(joel.count("SELECT count(*) FROM uploads").await, 0);

    let mut save = db.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM mailboxes WHERE id = $1 FOR UPDATE")
        .bind(joel.mailbox)
        .execute(&mut *save)
        .await
        .unwrap();
    let asking = {
        let (joel, raw) = (joel.clone(), raw.clone());
        tokio::spawn(async move { joel.ask("HEAD", &raw, vec![]).await })
    };
    let waiting = tokio::time::timeout(Duration::from_secs(20), until_blocked(&db, 1)).await;
    waiting.expect("asking didn't wait for the Mailbox");
    // The job, meanwhile, waits for neither.
    joel.clean_up().await;
    let noted = sqlx::query("INSERT INTO uploads VALUES ($1, $2)")
        .bind(joel.mailbox)
        .bind(&storage::hash(&raw)[..])
        .execute(&mut *save)
        .await;

    noted.expect("the save was the victim of a deadlock");
    save.commit().await.unwrap();
    assert_eq!(asking.await.unwrap(), StatusCode::OK);
}

/// All three on one raw message, over and over.
#[sqlx::test(migrator = "MIGRATOR")]
async fn asking_saving_and_cleaning_up_at_once_all_finish(db: PgPool) {
    let joel = Joel::new(&db).await;
    let id = Uuid::now_v7();
    let mut last = raw("first");
    joel.ask("PUT", &last, last.clone()).await;
    joel.save(id, None, &last).await;
    for time in 0..40 {
        let next = raw(&time.to_string());
        joel.ask("PUT", &next, next.clone()).await;
        joel.a_day_passes().await;
        joel.queue_clean_up().await;
        let kinds = joel.kinds();

        let (asked, saved, ran) = tokio::join!(
            joel.ask("HEAD", &last, vec![]),
            joel.save(id, Some(&last), &next),
            jobs::run_next(&db, &kinds),
        );

        assert_eq!(asked, StatusCode::OK);
        assert!(matches!(ran, Ok(Some(Ran::Finished(_)))), "{ran:?}");
        if saved["status"] == "applied" {
            assert!(joel.is_stored(&next).await);
            last = next;
        }
        sqlx::query("DELETE FROM jobs").execute(&db).await.unwrap();
    }
}

/// A Mailbox is held for as long as an Action takes, and the job is done meanwhile.
#[sqlx::test(migrator = "MIGRATOR")]
async fn the_job_never_waits_for_a_mailbox_or_a_row(db: PgPool) {
    let joel = Joel::new(&db).await;
    let (noted, other) = (raw("noted"), raw("other"));
    assert_eq!(joel.arrive(&noted).await, Outcome::Delivered);
    joel.a_day_passes().await;
    joel.left_behind(joel.mailbox, &other, DAY_OLD).await;
    let mut deleting = db.begin().await.unwrap();
    for sql in [
        "SELECT 1 FROM mailboxes FOR UPDATE",
        "UPDATE uploads SET held_at = now() WHERE raw_hash IN (SELECT raw_hash FROM messages)",
    ] {
        sqlx::query(sql).execute(&mut *deleting).await.unwrap();
    }

    let cleaning = tokio::time::timeout(Duration::from_secs(60), joel.clean_up()).await;

    cleaning.expect("the job waited");
    assert!(joel.is_stored(&noted).await);
    assert!(!joel.is_stored(&other).await);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn nothing_is_removed_for_15_days_after_a_restore(db: PgPool) {
    let joel = Joel::new(&db).await;
    joel.left_behind(joel.mailbox, &raw("1"), DAY_OLD).await;
    history(&db).await;
    restore(&db).await;

    joel.clean_up().await;
    assert!(joel.is_stored(&raw("1")).await);
    for (days, stored) in [(14, true), (16, false)] {
        sqlx::query(
            "UPDATE histories SET began_at = now() - make_interval(days => $1)
             WHERE timeline = (SELECT max(timeline) FROM histories)",
        )
        .bind(days)
        .execute(&db)
        .await
        .unwrap();
        joel.clean_up().await;
        assert_eq!(joel.is_stored(&raw("1")).await, stored, "{days} days");
    }
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn many_are_looked_at_a_batch_at_a_time(db: PgPool) {
    let joel = Joel::new(&db).await;
    for i in 0..201 {
        let raw = raw(&i.to_string());
        joel.left_behind(joel.mailbox, &raw, DAY_OLD).await;
    }
    // Three with something to do, and one that finds nothing.
    assert_eq!(joel.clean_up().await, 4);
    assert!(joel.memory.objects().is_empty());
}

/// An S3 that answers its first request `503`, and then deletes whatever it is asked to. Returns
/// where it is, and how many requests it has had.
async fn failing_once() -> (S3, Arc<AtomicUsize>) {
    let requests = Arc::new(AtomicUsize::new(0));
    let count = requests.clone();
    let app = Router::new().fallback(move || {
        let first = count.fetch_add(1, Ordering::Relaxed) == 0;
        async move {
            if first {
                return (StatusCode::SERVICE_UNAVAILABLE, "");
            }
            let done = "<DeleteResult><Deleted><Key>it</Key></Deleted></DeleteResult>";
            (StatusCode::OK, done)
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await });
    let s3 = S3::new(&S3Settings {
        endpoint,
        ..S3Settings::local()
    });
    (s3.unwrap(), requests)
}

impl Joel {
    /// As if this many raw messages had been stored a day ago, whose objects nothing looks for.
    async fn noted_a_day_ago(&self, count: usize) {
        let storage = self.storage();
        storage
            .key_for_delivery(&self.db, &Actor::Operator("test".into()), self.workspace)
            .await
            .unwrap();
        for i in 0..count {
            let hash = storage::hash(&raw(&i.to_string()));
            self.held(self.mailbox, &hash, DAY_OLD).await;
        }
    }
}

/// The one that failed may still be waiting behind the gateway, and land after a later one has
/// succeeded, and the same message has been stored again.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_delete_with_no_clear_answer_is_not_sent_again_at_once(db: PgPool) {
    let (s3, requests) = failing_once().await;
    let joel = Joel::storing_in(&db, Arc::new(s3), Arc::default()).await;
    joel.noted_a_day_ago(1).await;

    joel.queue_clean_up().await;
    let ran = jobs::run_next(&db, &joel.kinds()).await.unwrap();

    assert_eq!(requests.load(Ordering::Relaxed), 1);
    assert_eq!(joel.count("SELECT count(*) FROM raw_removals").await, 1);
    assert!(matches!(ran, Some(Ran::Failed { .. })), "{ran:?}");
    assert_eq!(joel.arrive(&raw("0")).await, Outcome::TryLater);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_delete_that_fails_holds_up_no_other(db: PgPool) {
    let (s3, requests) = failing_once().await;
    let joel = Joel::storing_in(&db, Arc::new(s3), Arc::default()).await;
    joel.noted_a_day_ago(3).await;

    joel.clean_up().await;

    assert_eq!(requests.load(Ordering::Relaxed), 3);
    assert_eq!(joel.count("SELECT count(*) FROM raw_removals").await, 1);
    assert_eq!(joel.count("SELECT count(*) FROM uploads").await, 0);
}

/// The second worker read what is due before the first one's delete failed, which may yet land.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_removal_that_has_just_failed_is_passed_over_by_who_heard_of_it_before(db: PgPool) {
    let joel = Joel::new(&db).await;
    for text in ["1", "2"] {
        joel.left_behind(joel.mailbox, &raw(text), DAY_OLD).await;
    }
    let stop = joel.blobs.stop_at(Moment::BeforeDelete);
    let second = joel.start_clean_up().await;
    stop.reached().await;
    joel.memory.refuse_deletes(true);
    joel.queue_clean_up().await;
    let first = jobs::run_next(&db, &joel.kinds()).await.unwrap();
    assert!(matches!(first, Some(Ran::Failed { .. })), "{first:?}");
    assert_eq!(joel.blobs.deletes.load(Ordering::Relaxed), 1);
    joel.memory.refuse_deletes(false);

    stop.go_on();
    second.await.unwrap();

    assert_eq!(joel.blobs.deletes.load(Ordering::Relaxed), 2);
    assert_eq!(joel.count("SELECT count(*) FROM raw_removals").await, 1);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn workspaces_whose_keys_cant_be_read_hold_up_no_other(db: PgPool) {
    let joel = Joel::new(&db).await;
    // Each has two that are older than Joel's, under a master key this server hasn't got.
    sqlx::raw_sql(
        "WITH w AS (
             INSERT INTO workspaces (name) SELECT 'w' || i FROM generate_series(1, 120) i
             RETURNING id
         ), b AS (
             INSERT INTO mailboxes (workspace_id) SELECT id FROM w RETURNING id
         ), k AS (
             INSERT INTO workspace_keys (workspace_id, key, nonce, master_key_version)
             SELECT id, 'x', '123456789012', 99 FROM w
         )
         INSERT INTO uploads
         SELECT b.id, sha256(i::text::bytea), now() - interval '3 days'
         FROM b, generate_series(1, 2) i",
    )
    .execute(&mut setup(&db).await)
    .await
    .unwrap();
    joel.left_behind(joel.mailbox, &raw("1"), DAY_OLD).await;

    joel.queue_clean_up().await;
    let failed = loop {
        match jobs::run_next(&db, &joel.kinds()).await.unwrap() {
            Some(Ran::Finished(_)) => {}
            other => break other,
        }
    };

    assert!(!joel.is_stored(&raw("1")).await);
    assert!(matches!(failed, Some(Ran::Failed { .. })), "{failed:?}");
    let error: String = sqlx::query_scalar("SELECT last_error FROM jobs")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(error, "a Workspace's key can't be read");
    assert_eq!(joel.count("SELECT count(*) FROM uploads").await, 240);
}

/// A Message of Joel's, copied by the runbook's SQL and then deleted for good a day ago.
async fn copied_and_deleted(joel: &Joel, raw: &[u8]) -> String {
    assert_eq!(joel.arrive(raw).await, Outcome::Delivered);
    let mut conn = joel.db.acquire().await.unwrap().detach();
    let id: Uuid = sqlx::query_scalar("SELECT id FROM messages")
        .fetch_one(&mut conn)
        .await
        .unwrap();
    for (name, value) in [
        ("posthouse.mailbox", joel.mailbox),
        ("posthouse.message", id),
    ] {
        sqlx::query("SELECT set_config($1, $2, false)")
            .bind(name)
            .bind(value.to_string())
            .execute(&mut conn)
            .await
            .unwrap();
    }
    let copy = include_str!("../../../infra/recovery/copy-message.sql");
    let copied = sqlx::query_scalar(copy).fetch_one(&mut conn).await.unwrap();
    delete_every_message(joel).await;
    copied
}

async fn paste(db: PgPool, copied: String) -> sqlx::Result<()> {
    let mut conn = db.acquire().await?.detach();
    let paste = include_str!("../../../infra/recovery/paste-message.sql");
    sqlx::raw_sql(AssertSqlSafe(format!("{copied}\n{paste}")))
        .execute(&mut conn)
        .await?;
    Ok(())
}

/// It has the lock the server takes, or it wouldn't wait.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_message_pasted_as_its_raw_message_is_removed_is_named_missing(db: PgPool) {
    let joel = Joel::new(&db).await;
    let raw = raw("1");
    let copied = copied_and_deleted(&joel, &raw).await;
    let stop = joel.blobs.stop_at(Moment::BeforeDelete);
    let job = joel.start_clean_up().await;
    stop.reached().await;

    let pasting = tokio::spawn(paste(db.clone(), copied));
    let waiting = tokio::time::timeout(Duration::from_secs(20), until_blocked(&db, 1)).await;
    waiting.expect("it didn't wait for the removal");
    stop.go_on();
    assert!(matches!(job.await.unwrap(), Some(Ran::Finished(_))));
    pasting.await.unwrap().unwrap();

    assert!(!joel.is_stored(&raw).await);
    assert_eq!(joel.storage().missing(&db).await.unwrap().len(), 1);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_message_cant_be_pasted_just_after_a_removal_stopped_part_way(db: PgPool) {
    let joel = Joel::new(&db).await;
    let raw = raw("1");
    let copied = copied_and_deleted(&joel, &raw).await;
    joel.memory.refuse_deletes(true);
    joel.queue_clean_up().await;
    jobs::run_next(&db, &joel.kinds()).await.unwrap();
    joel.memory.refuse_deletes(false);

    let refused = paste(db.clone(), copied.clone()).await.unwrap_err();
    assert!(refused.to_string().contains("in 5 minutes"), "{refused}");
    assert_eq!(joel.count("SELECT count(*) FROM messages").await, 0);

    joel.a_day_passes().await;
    paste(db.clone(), copied).await.unwrap();
    let held = "SELECT count(*) FROM uploads WHERE held_at > now() - interval '1 minute'";
    assert_eq!(joel.count(held).await, 1);
    joel.clean_up().await;
    assert!(joel.is_stored(&raw).await);
}
