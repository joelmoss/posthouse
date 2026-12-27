//! Uploading raw messages and saving drafts (docs/specs/sync-protocol.md, section 7 and
//! "Drafts").

mod common;

use axum::Router;
use axum::body::Body;
use axum::http::StatusCode;
use common::checks::StandIns;
use common::mail::*;
use common::sender::Sender;
use common::*;
use posthouse_mime::{Draft, build_draft};
use posthouse_protocol::MAX_RAW_BYTES;
use posthouse_server::db::MIGRATOR;
use posthouse_server::storage;
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

/// Joel's Mailbox, and his signed-in Device.
struct Joel {
    stand_ins: StandIns,
    app: Router,
    token: String,
    user: Uuid,
    mailbox: Uuid,
    drafts: Uuid,
    trash: Uuid,
}

fn raw(subject: &str, text: &str) -> Vec<u8> {
    build_draft(&Draft {
        from: "joel@example.com".into(),
        to: "ada@example.org".into(),
        bcc: "secret@example.org".into(),
        subject: subject.into(),
        text: text.into(),
        date: 1_798_000_000,
        message_id: "1f0c@example.com".into(),
        ..Draft::default()
    })
}

fn hash(raw: &[u8]) -> String {
    storage::hex(&storage::hash(raw))
}

impl Joel {
    async fn new(db: &PgPool) -> Joel {
        let user = user(db, ADDRESS, Some(PASSWORD)).await;
        let stand_ins = StandIns::default();
        let app = app_checked(db.clone(), &stand_ins);
        let token = sign_in_with_password(&app).await.body["access_token"]
            .as_str()
            .unwrap()
            .to_owned();
        let mailbox = own_mailbox(db, user).await;
        label(db, mailbox, "Inbox", Some("inbox")).await;
        Joel {
            drafts: label(db, mailbox, "Drafts", Some("drafts")).await,
            trash: label(db, mailbox, "Trash", Some("trash")).await,
            stand_ins,
            app,
            token,
            user,
            mailbox,
        }
    }

    async fn raw(
        &self,
        method: &str,
        mailbox: Uuid,
        hash: &str,
        range: Option<&str>,
        body: Vec<u8>,
    ) -> Response {
        let path = format!("/v1/mailboxes/{mailbox}/raw/{hash}");
        let mut request =
            request(method, &path).header("authorization", format!("Bearer {}", self.token));
        if let Some(range) = range {
            request = request.header("content-range", range);
        }
        send(&self.app, request.body(Body::from(body)).unwrap()).await
    }

    async fn is_held(&self, hash: &str) -> StatusCode {
        let answer = self.raw("HEAD", self.mailbox, hash, None, vec![]).await;
        answer.status
    }

    /// Uploads the raw message, and returns its hash.
    async fn upload(&self, raw: &[u8]) -> String {
        let hash = hash(raw);
        let answer = self
            .raw("PUT", self.mailbox, &hash, None, raw.to_vec())
            .await;
        assert_eq!(answer.status, StatusCode::NO_CONTENT, "{}", answer.body);
        hash
    }

    async fn act(&self, change: Value) -> Value {
        self.act_as(Uuid::now_v7(), change).await
    }

    /// Sends one Action under this ID, and returns its result.
    async fn act_as(&self, id: Uuid, mut change: Value) -> Value {
        change["id"] = json!(id);
        let me = get_signed_in(&self.app, "/v1/me", &self.token).await;
        let batch = json!({ "history": me.body["history"], "actions": [change] });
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

    /// Uploads and saves `raw` as this draft, and returns the result.
    async fn save(&self, id: Uuid, base: Option<&[u8]>, raw: &[u8]) -> Value {
        let raw = self.upload(raw).await;
        self.act(save_draft(id, base.map(hash), raw)).await
    }

    async fn messages(&self) -> Vec<Value> {
        let path = format!("/v1/mailboxes/{}/messages", self.mailbox);
        let page = get_signed_in(&self.app, &path, &self.token).await;
        page.body["messages"].as_array().unwrap().clone()
    }

    async fn message(&self, id: Uuid) -> Value {
        let messages = self.messages().await;
        let mut messages = messages.into_iter();
        messages.find(|m| m["id"] == json!(id)).unwrap()
    }
}

fn save_draft(id: Uuid, base: Option<String>, raw: String) -> Value {
    json!({ "type": "save_draft", "message_id": id, "base_raw": base, "raw": raw })
}

/// The save was kept elsewhere, for this reason. Returns where.
fn saved_as(result: &Value, because: &str) -> Uuid {
    assert_eq!(result["status"], "applied", "{result}");
    assert_eq!(result["saved_because"], because, "{result}");
    result["saved_as"].as_str().unwrap().parse().unwrap()
}

fn saved(result: &Value) {
    assert_eq!(result["status"], "applied", "{result}");
    assert_eq!(result.get("saved_as"), None, "{result}");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn an_upload_is_stored_once_its_hash_matches(db: PgPool) {
    let joel = Joel::new(&db).await;
    let raw = raw("Lunch", "Are we still on?");
    let hash = hash(&raw);
    let asked = joel.raw("HEAD", joel.mailbox, &hash, None, vec![]).await;
    assert_eq!(asked.status, StatusCode::NOT_FOUND);
    assert_eq!(asked.headers["upload-offset"], "0");

    let other = one_byte_off(&raw);
    let wrong = joel.raw("PUT", joel.mailbox, &hash, None, other).await;
    assert_eq!(wrong.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(wrong.problem(), "hash-mismatch");
    assert!(joel.stand_ins.blobs.objects().is_empty());
    assert_eq!(joel.is_held(&hash).await, StatusCode::NOT_FOUND);

    joel.upload(&raw).await;
    assert_eq!(joel.is_held(&hash).await, StatusCode::OK);
    joel.upload(&raw).await;
    assert_eq!(joel.stand_ins.blobs.puts(), 1);
    let objects = joel.stand_ins.blobs.objects();
    let stored = objects.values().next().unwrap();
    let find = |needle: &[u8]| stored.windows(needle.len()).any(|bytes| bytes == needle);
    assert!(!find(b"Are we still on?"), "stored encrypted");
}

/// The raw message with one byte changed.
fn one_byte_off(raw: &[u8]) -> Vec<u8> {
    let mut other = raw.to_vec();
    *other.last_mut().unwrap() = b'!';
    other
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_part_of_an_upload_is_answered_with_where_to_go_on_from(db: PgPool) {
    let joel = Joel::new(&db).await;
    let raw = raw("Lunch", "Are we still on?");
    let (hash, len) = (hash(&raw), raw.len());
    let put = |range: String, body: Vec<u8>| {
        let (joel, hash) = (&joel, &hash);
        async move {
            joel.raw("PUT", joel.mailbox, hash, Some(&range), body)
                .await
        }
    };
    for (range, body) in [
        (format!("bytes 0-9/{len}"), raw[..10].to_vec()),
        (format!("bytes 10-{}/{len}", len - 1), raw[10..].to_vec()),
    ] {
        let part = put(range, body).await;
        assert_eq!(part.status, StatusCode::ACCEPTED);
        assert_eq!(part.headers["upload-offset"], "0");
    }
    let ten = raw[..10].to_vec();
    for (range, body) in [
        (format!("bytes 0-9/{len}"), &raw),
        ("bytes 0-9/5".into(), &ten),
        ("bytes 9-0/10".into(), &ten),
        ("bytes */10".into(), &ten),
        ("lines 0-9/10".into(), &ten),
    ] {
        let answer = put(range.clone(), body.clone()).await;
        assert_eq!(answer.problem(), "bad-request", "{range}");
    }
    let whole = put(format!("bytes 0-{}/{len}", len - 1), raw.clone()).await;
    assert_eq!(whole.status, StatusCode::NO_CONTENT);
    assert_eq!(joel.is_held(&hash).await, StatusCode::OK);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn an_upload_over_25_mb_is_refused(db: PgPool) {
    let joel = Joel::new(&db).await;
    let mut most = vec![b'x'; MAX_RAW_BYTES];
    joel.upload(&most).await;
    most.push(b'x');
    let over = hash(&most);
    let answer = joel.raw("PUT", joel.mailbox, &over, None, most).await;
    assert_eq!(answer.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(answer.problem(), "too-large");
    // Before the rest of it is sent.
    let range = format!("bytes 0-9/{}", MAX_RAW_BYTES + 1);
    let part = joel.raw("PUT", joel.mailbox, &over, Some(&range), vec![0; 10]);
    assert_eq!(part.await.problem(), "too-large");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn nothing_says_that_another_mailbox_has_a_raw_message(db: PgPool) {
    let joel = Joel::new(&db).await;
    // Another User's, in the same Workspace, so that the object is the very same.
    let workspace: Uuid = sqlx::query_scalar("SELECT workspace_id FROM mailboxes WHERE id = $1")
        .bind(joel.mailbox)
        .fetch_one(&db)
        .await
        .unwrap();
    let theirs = mailbox(&db, workspace).await;
    give_access(&db, workspace, theirs, joel.user).await;
    let (known, unknown) = (raw("Secret", "plan"), raw("Nothing", "here"));
    let known_hash = hash(&known);
    let answer = joel.raw("PUT", theirs, &known_hash, None, known.clone());
    assert_eq!(answer.await.status, StatusCode::NO_CONTENT);

    let mut answers = Vec::new();
    for raw in [&known, &unknown] {
        let hash = hash(raw);
        let head = joel.raw("HEAD", joel.mailbox, &hash, None, vec![]).await;
        let save = save_draft(Uuid::from_u128(1), None, hash.clone());
        let mut saved = joel.act(save).await;
        saved["id"].take();
        let wrong = joel.raw("PUT", joel.mailbox, &hash, None, b"no".to_vec());
        answers.push((head.status, head.headers, saved, wrong.await.body));
    }
    assert_eq!(answers[0], answers[1]);
    assert_eq!(answers[0].2["status"], "rejected");
    let problem = "https://posthouse.email/problems/raw-not-uploaded";
    assert_eq!(answers[0].2["problem"]["type"], problem);

    // And a Mailbox that isn't theirs to open is no Mailbox at all.
    let elsewhere = mailbox(&db, workspace).await;
    for method in ["HEAD", "PUT"] {
        let answer = joel.raw(method, elsewhere, &known_hash, None, known.clone());
        let answer = answer.await;
        assert_eq!(answer.status, StatusCode::NOT_FOUND);
        assert!(!answer.headers.contains_key("upload-offset"));
    }
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_new_draft_shows_as_one_and_a_save_replaces_it(db: PgPool) {
    let joel = Joel::new(&db).await;
    let id = Uuid::now_v7();
    let (first, second) = (raw("Lun", "Are"), raw("Lunch", "Are we still on?"));

    saved(&joel.save(id, None, &first).await);
    let made = joel.message(id).await;
    assert_eq!(made["labels"], json!([joel.drafts]));
    assert_eq!(made["flags"], json!(["read"]));
    assert_eq!(made["thread_id"], json!(id));
    assert_eq!(made["subject"], "Lun");
    assert_eq!(made["to"][0]["address"], "ada@example.org");
    assert!(!made.to_string().contains("secret@"), "Bcc isn't synced");

    saved(&joel.save(id, Some(&first), &second).await);
    let messages = joel.messages().await;
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0]["raw"], json!(hash(&second)));
    assert_eq!(messages[0]["subject"], "Lunch");
    assert_eq!(messages[0]["snippet"], "Are we still on?");
    assert_eq!(messages[0]["size"], second.len());
    assert!(messages[0]["version"].as_i64() > made["version"].as_i64());
    // What answers it is threaded by the subject it has now.
    let key: String = sqlx::query_scalar("SELECT subject_key FROM threads")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(key, "lunch");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_save_sent_twice_changes_nothing_more(db: PgPool) {
    let joel = Joel::new(&db).await;
    let (id, action) = (Uuid::now_v7(), Uuid::now_v7());
    let (first, second) = (raw("One", "1"), raw("Two", "2"));
    saved(&joel.save(id, None, &first).await);
    joel.upload(&second).await;
    let save = save_draft(id, Some(hash(&first)), hash(&second));
    let applied = joel.act_as(action, save.clone()).await;
    saved(&applied);
    let version = version(&db, joel.mailbox).await;

    let again = joel.act_as(action, save.clone()).await;
    assert_eq!(again["status"], "duplicate");
    assert_eq!(again["original"], applied);
    // Under another ID, as after 90 days.
    let result = joel.act(save).await;
    saved(&result);
    assert_eq!(result["version"], version);
    assert_eq!(joel.messages().await.len(), 1);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_save_over_anothers_keeps_both(db: PgPool) {
    let joel = Joel::new(&db).await;
    let id = Uuid::now_v7();
    let (first, theirs, mine) = (raw("One", "1"), raw("Two", "2"), raw("Three", "3"));
    saved(&joel.save(id, None, &first).await);
    saved(&joel.save(id, Some(&first), &theirs).await);

    let copy = saved_as(&joel.save(id, Some(&first), &mine).await, "changed");

    assert_ne!(copy, id);
    let (held, kept) = (joel.message(id).await, joel.message(copy).await);
    assert_eq!(held["raw"], json!(hash(&theirs)));
    assert_eq!(kept["raw"], json!(hash(&mine)));
    assert_eq!(kept["labels"], json!([joel.drafts]));
    assert_eq!(kept["thread_id"], json!(copy), "each shows by itself");
    // What was made from the copy goes in the copy.
    let next = raw("Four", "4");
    saved(&joel.save(copy, Some(&mine), &next).await);
    assert_eq!(joel.messages().await.len(), 2);

    // A new draft whose ID is taken is never written over either.
    let new = raw("Five", "5");
    saved_as(&joel.save(id, None, &new).await, "changed");
    assert_eq!(joel.messages().await.len(), 3);
    // Text that another draft holds already isn't kept twice.
    let result = joel.save(id, Some(&first), &new).await;
    let holder = saved_as(&result, "changed");
    assert_eq!(joel.message(holder).await["raw"], json!(hash(&new)));
    assert_eq!(joel.messages().await.len(), 3);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_save_of_a_draft_that_is_gone_is_kept(db: PgPool) {
    let joel = Joel::new(&db).await;
    let (first, second) = (raw("One", "1"), raw("Two", "2"));
    let deleted = Uuid::now_v7();
    saved(&joel.save(deleted, None, &first).await);
    delete_message(&db, joel.mailbox, deleted).await;

    let result = joel.save(deleted, Some(&first), &second).await;
    let copy = saved_as(&result, "deleted");
    assert_eq!(joel.message(copy).await["raw"], json!(hash(&second)));

    // Its marker says so for a while, even to a save that thinks the draft is new.
    let third = raw("Three", "3");
    saved_as(&joel.save(deleted, None, &third).await, "deleted");
    // Without one, as after 30 days, or a restore, what it was written from says so.
    let fourth = raw("Four", "4");
    let unknown = Uuid::now_v7();
    saved_as(&joel.save(unknown, Some(&first), &fourth).await, "deleted");
    assert_eq!(joel.messages().await.len(), 3);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_save_of_a_draft_that_was_sent_never_changes_what_was_sent(db: PgPool) {
    let joel = Joel::new(&db).await;
    let id = Uuid::now_v7();
    let (first, second, third) = (raw("One", "1"), raw("Two", "2"), raw("Three", "3"));
    saved(&joel.save(id, None, &first).await);
    let sent = label(&db, joel.mailbox, "Sent", Some("sent")).await;
    sqlx::query("UPDATE message_labels SET label_id = $1 WHERE message_id = $2")
        .bind(sent)
        .bind(id)
        .execute(&mut setup(&db).await)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO deliveries (workspace_id, mailbox_id, message_id, raw_hash, sender, recipients)
         SELECT workspace_id, id, $2, $3, 'joel@example.com', '{ada@example.org}'
         FROM mailboxes WHERE id = $1",
    )
    .bind(joel.mailbox)
    .bind(id)
    .bind(&storage::hash(&first)[..])
    .execute(&mut setup(&db).await)
    .await
    .unwrap();

    saved_as(&joel.save(id, Some(&first), &second).await, "sent");
    assert_eq!(joel.message(id).await["raw"], json!(hash(&first)));
    // Even once it has been deleted for good.
    delete_message(&db, joel.mailbox, id).await;
    saved_as(&joel.save(id, Some(&first), &third).await, "sent");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_flag_a_label_or_the_thread_changing_is_no_conflict(db: PgPool) {
    let joel = Joel::new(&db).await;
    let id = Uuid::now_v7();
    let (first, second) = (raw("One", "1"), raw("Two", "2"));
    saved(&joel.save(id, None, &first).await);
    let work = label(&db, joel.mailbox, "Work", None).await;
    for change in [
        json!({ "type": "change_flags", "message_ids": [id], "add": ["starred"], "remove": [] }),
        json!({ "type": "change_labels", "message_ids": [id], "add": [work], "remove": [] }),
    ] {
        saved(&joel.act(change).await);
    }
    let thread = message(&db, joel.mailbox, "Two", "2026-12-01T08:00:00Z", &[]).await;
    let mut write = begin(&db, joel.mailbox).await;
    sqlx::query(
        "UPDATE messages SET thread_id = (SELECT thread_id FROM messages WHERE id = $2), version = $3
         WHERE id = $1",
    )
    .bind(id)
    .bind(thread)
    .bind(write.version())
    .execute(&mut *write)
    .await
    .unwrap();
    write.commit().await.unwrap();

    saved(&joel.save(id, Some(&first), &second).await);

    let draft = joel.message(id).await;
    assert_eq!(draft["raw"], json!(hash(&second)));
    assert_eq!(draft["flags"], json!(["read", "starred"]));
    let labels = draft["labels"].as_array().unwrap();
    assert!(labels.contains(&json!(work)) && labels.contains(&json!(joel.drafts)));
    assert_eq!(draft["thread_id"], joel.message(thread).await["thread_id"]);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_save_leaves_a_draft_in_trash_there(db: PgPool) {
    let joel = Joel::new(&db).await;
    let id = Uuid::now_v7();
    let (first, second) = (raw("One", "1"), raw("Two", "2"));
    saved(&joel.save(id, None, &first).await);
    let delete = json!({ "type": "change_labels", "message_ids": [id], "add": [joel.trash],
                         "remove": [] });
    saved(&joel.act(delete).await);

    saved(&joel.save(id, Some(&first), &second).await);

    let messages = joel.messages().await;
    assert_eq!(messages.len(), 1);
    let labels = messages[0]["labels"].as_array().unwrap();
    assert!(labels.contains(&json!(joel.trash)));
    assert_eq!(messages[0]["raw"], json!(hash(&second)));
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_raw_message_that_is_gone_from_storage_is_asked_for_again(db: PgPool) {
    let joel = Joel::new(&db).await;
    let raw = raw("One", "1");
    let hash = joel.upload(&raw).await;
    for name in joel.stand_ins.blobs.objects().keys() {
        use posthouse_server::storage::Blobs;
        joel.stand_ins.blobs.delete(name).await.unwrap();
    }

    assert_eq!(joel.is_held(&hash).await, StatusCode::NOT_FOUND);
    let id = Uuid::now_v7();
    let refused = joel.act(save_draft(id, None, hash)).await;
    assert_eq!(refused["status"], "rejected");
    saved(&joel.save(id, None, &raw).await);
}

/// What the clean-up job of POST-77 will go by: a raw message is needed for 24 hours after its row
/// says, and a save leaves the row of the one before it.
#[sqlx::test(migrator = "MIGRATOR")]
async fn what_was_uploaded_and_when_is_kept_for_the_clean_up(db: PgPool) {
    let joel = Joel::new(&db).await;
    let id = Uuid::now_v7();
    let (first, second) = (raw("One", "1"), raw("Two", "2"));
    saved(&joel.save(id, None, &first).await);
    saved(&joel.save(id, Some(&first), &second).await);
    let rows = "SELECT count(*) FROM uploads WHERE held_at < now() - interval '1 day'";
    let old = async || {
        sqlx::query_scalar::<_, i64>(rows)
            .fetch_one(&db)
            .await
            .unwrap()
    };
    sqlx::query("UPDATE uploads SET held_at = now() - interval '2 days'")
        .execute(&db)
        .await
        .unwrap();
    assert_eq!(old().await, 2);

    assert_eq!(joel.is_held(&hash(&first)).await, StatusCode::OK);
    assert_eq!(old().await, 1, "being told keeps it another 24 hours");
    // One that only a Message names is kept for a day too, should that be deleted meanwhile.
    sqlx::query("DELETE FROM uploads")
        .execute(&db)
        .await
        .unwrap();
    assert_eq!(joel.is_held(&hash(&second)).await, StatusCode::OK);
    let kept: i64 = sqlx::query_scalar("SELECT count(*) FROM uploads")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(kept, 1);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_save_never_writes_over_mail_that_is_no_draft(db: PgPool) {
    let joel = Joel::new(&db).await;
    let id = Uuid::now_v7();
    let (first, second) = (raw("One", "1"), raw("Two", "2"));
    saved(&joel.save(id, None, &first).await);
    let undraft = json!({ "type": "change_labels", "message_ids": [id], "add": [],
                          "remove": [joel.drafts] });
    saved(&joel.act(undraft).await);

    let copy = saved_as(&joel.save(id, Some(&first), &second).await, "deleted");

    assert_eq!(joel.message(id).await["raw"], json!(hash(&first)));
    assert_eq!(joel.message(copy).await["raw"], json!(hash(&second)));
}

/// It is in the Thread of what it replies to, and later saves leave it and that Thread as they are.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_draft_that_replies_to_other_mail_joins_its_thread(db: PgPool) {
    let joel = Joel::new(&db).await;
    let mail = message(&db, joel.mailbox, "Lunch", "2026-12-01T08:00:00Z", &[]).await;
    let mut write = begin(&db, joel.mailbox).await;
    sqlx::query(
        "UPDATE messages SET message_id_header = '<lunch@example.org>', version = $2 WHERE id = $1",
    )
    .bind(mail)
    .bind(write.version())
    .execute(&mut *write)
    .await
    .unwrap();
    write.commit().await.unwrap();
    let thread = joel.message(mail).await["thread_id"].clone();
    let reply = |subject: &str, text: &str| {
        let mut reply = b"In-Reply-To: <lunch@example.org>\r\n".to_vec();
        reply.extend(raw(subject, text));
        reply
    };
    let id = Uuid::now_v7();
    let (first, second) = (reply("Re: Lunch", "Yes"), reply("Re: Dinner", "Yes, later"));

    saved(&joel.save(id, None, &first).await);
    assert_eq!(joel.message(id).await["thread_id"], thread);
    saved(&joel.save(id, Some(&first), &second).await);

    let draft = joel.message(id).await;
    assert_eq!(draft["thread_id"], thread);
    assert_eq!(draft["subject"], "Re: Dinner");
    let keys: Vec<String> = sqlx::query_scalar("SELECT subject_key FROM threads")
        .fetch_all(&db)
        .await
        .unwrap();
    assert_eq!(
        keys,
        ["lunch"],
        "what else answers the mail is still found by its subject"
    );
}

impl Joel {
    /// Moves these to Trash, each draft among them only if it has the text named.
    async fn delete(&self, messages: &[Uuid], drafts: Value) -> Value {
        let change = json!({ "type": "change_labels", "message_ids": messages,
                             "add": [self.trash], "remove": [], "drafts": drafts });
        self.act(change).await
    }

    async fn is_in_trash(&self, id: Uuid) -> bool {
        let message = self.message(id).await;
        message["labels"]
            .as_array()
            .unwrap()
            .contains(&json!(self.trash))
    }
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_change_of_labels_meant_for_other_text_leaves_a_draft_alone(db: PgPool) {
    let joel = Joel::new(&db).await;
    let mail = message(&db, joel.mailbox, "Lunch", "2026-12-01T08:00:00Z", &[]).await;
    let id = Uuid::now_v7();
    let (first, theirs) = (raw("One", "1"), raw("Two", "2"));
    saved(&joel.save(id, None, &first).await);
    saved(&joel.save(id, Some(&first), &theirs).await);
    let held = joel.message(id).await;
    let before = version(&db, joel.mailbox).await;

    // By itself it changes nothing, and is applied.
    let skipped = joel
        .delete(&[id], json!({ id.to_string(): hash(&first) }))
        .await;
    saved(&skipped);
    assert_eq!(skipped["version"], before);
    // Mail that isn't a draft goes all the same, though another Message's text is named.
    let both = joel
        .delete(&[id, mail], json!({ id.to_string(): hash(&first) }))
        .await;
    saved(&both);
    assert_eq!(joel.message(id).await, held);
    assert!(joel.is_in_trash(mail).await);

    saved(
        &joel
            .delete(&[id], json!({ id.to_string(): hash(&theirs) }))
            .await,
    );
    assert!(joel.is_in_trash(id).await);
}

/// As an app from before this sends it.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_change_of_labels_that_names_no_text_is_for_any(db: PgPool) {
    let joel = Joel::new(&db).await;
    let id = Uuid::now_v7();
    saved(&joel.save(id, None, &raw("One", "1")).await);
    let change = json!({ "type": "change_labels", "message_ids": [id], "add": [joel.trash],
                         "remove": [] });
    saved(&joel.act(change).await);
    assert!(joel.is_in_trash(id).await);
}

/// The operator sends the very file that a draft holds, while a change meant for the draft waits.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_draft_that_is_sent_is_no_draft_and_not_to_be_deleted_as_one(db: PgPool) {
    let sender = Sender::allowed(&db).await;
    let mut joel = Joel::new(&db).await;
    member(&db, sender.workspace, joel.user).await;
    give_access(&db, sender.workspace, sender.mailbox, joel.user).await;
    joel.app = app_checked(db.clone(), &sender.stand_ins);
    joel.mailbox = sender.mailbox;
    joel.drafts = label(&db, sender.mailbox, "Drafts", Some("drafts")).await;
    joel.trash = label(&db, sender.mailbox, "Trash", Some("trash")).await;
    let (id, raw) = (Uuid::now_v7(), raw("Lunch", "Are we still on?"));
    saved(&joel.save(id, None, &raw).await);
    let text = String::from_utf8(raw.clone()).unwrap();
    sender.send(&text).await.unwrap();
    let delete = async || {
        joel.delete(&[id], json!({ id.to_string(): hash(&raw) }))
            .await
    };

    saved(&delete().await);

    assert!(!joel.is_in_trash(id).await);
    let sent = joel.message(id).await;
    assert!(
        !sent["labels"]
            .as_array()
            .unwrap()
            .contains(&json!(joel.drafts))
    );
    // Nor if it is under Drafts again: its Delivery says that it was sent, as it does to a save.
    add_label(&db, joel.mailbox, id, joel.drafts).await;
    saved(&delete().await);
    assert!(!joel.is_in_trash(id).await);
    let later = joel
        .save(id, Some(&raw), &self::raw("Lunch", "Later"))
        .await;
    saved_as(&later, "sent");
}

/// It has the very text that the change was meant for. One that only lost its Drafts label was
/// never sent, and is still that draft. So is one that somebody put under Sent and left in Drafts.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_change_of_labels_meant_for_a_draft_leaves_a_sent_message_alone(db: PgPool) {
    let joel = Joel::new(&db).await;
    let sent_label = label(&db, joel.mailbox, "Sent", Some("sent")).await;
    let work = label(&db, joel.mailbox, "Work", None).await;
    for (label, is_moved) in [(sent_label, false), (work, true)] {
        let id = Uuid::now_v7();
        let raw = raw("One", &id.to_string());
        saved(&joel.save(id, None, &raw).await);
        sqlx::query("UPDATE message_labels SET label_id = $1 WHERE message_id = $2")
            .bind(label)
            .bind(id)
            .execute(&mut setup(&db).await)
            .await
            .unwrap();

        saved(
            &joel
                .delete(&[id], json!({ id.to_string(): hash(&raw) }))
                .await,
        );

        assert_eq!(joel.is_in_trash(id).await, is_moved);
    }
    let id = Uuid::now_v7();
    let raw = raw("One", "by hand");
    saved(&joel.save(id, None, &raw).await);
    add_label(&db, joel.mailbox, id, sent_label).await;
    saved(
        &joel
            .delete(&[id], json!({ id.to_string(): hash(&raw) }))
            .await,
    );
    assert!(joel.is_in_trash(id).await);
}

/// The clean-up job hears only of what has a row, so there is one before there is an object.
#[sqlx::test(migrator = "MIGRATOR")]
async fn an_upload_is_noted_before_it_is_stored(db: PgPool) {
    let joel = Joel::new(&db).await;
    let raw = raw("One", "1");
    let hash = hash(&raw);
    joel.stand_ins.blobs.refuse_puts(true);
    let failed = joel
        .raw("PUT", joel.mailbox, &hash, None, raw.clone())
        .await;
    assert_eq!(failed.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(joel.stand_ins.blobs.objects().is_empty());

    assert_eq!(uploads(&db).await, [storage::hash(&raw)]);
    assert_eq!(joel.is_held(&hash).await, StatusCode::NOT_FOUND);
    joel.stand_ins.blobs.refuse_puts(false);
    joel.upload(&raw).await;
    assert_eq!(joel.is_held(&hash).await, StatusCode::OK);
}

/// The hashes noted for the clean-up job in the last day.
async fn uploads(db: &PgPool) -> Vec<storage::Hash> {
    let new = "SELECT raw_hash FROM uploads WHERE held_at > now() - interval '1 day'";
    let hashes: Vec<Vec<u8>> = sqlx::query_scalar(new).fetch_all(db).await.unwrap();
    let hashes = hashes.into_iter().map(|hash| hash.try_into().unwrap());
    hashes.collect()
}

/// Days after an upload its row has gone, though the draft still needed the object then.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_save_notes_what_it_replaces_however_old_that_is(db: PgPool) {
    let joel = Joel::new(&db).await;
    let id = Uuid::now_v7();
    let (first, second) = (raw("One", "1"), raw("Two", "2"));
    saved(&joel.save(id, None, &first).await);
    sqlx::query("DELETE FROM uploads")
        .execute(&db)
        .await
        .unwrap();

    saved(&joel.save(id, Some(&first), &second).await);

    assert!(uploads(&db).await.contains(&storage::hash(&first)));
}

impl Joel {
    /// Deletes these for good, each draft among them only if it has the text named.
    async fn delete_forever(&self, messages: &[Uuid], drafts: Value) {
        let change = json!({ "type": "delete_forever", "message_ids": messages,
                             "drafts": drafts });
        saved(&self.act(change).await);
    }

    async fn has(&self, id: Uuid) -> bool {
        let messages = self.messages().await;
        messages.iter().any(|message| message["id"] == json!(id))
    }
}

/// Another Device's text is never destroyed, nor a draft that nobody said they saw as one.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_draft_is_deleted_for_good_only_with_the_text_the_person_saw(db: PgPool) {
    let joel = Joel::new(&db).await;
    let id = Uuid::now_v7();
    let (first, theirs) = (raw("One", "1"), raw("Two", "2"));
    saved(&joel.save(id, None, &first).await);
    let named = |raw: &[u8]| json!({ id.to_string(): hash(raw) });
    // It has the text, and is not in Trash.
    joel.delete_forever(&[id], named(&first)).await;
    assert!(joel.has(id).await);
    joel.delete(&[id], named(&first)).await;
    saved(&joel.save(id, Some(&first), &theirs).await);
    let before = version(&db, joel.mailbox).await;

    joel.delete_forever(&[id], named(&first)).await;
    joel.delete_forever(&[id], json!({})).await;

    assert!(joel.has(id).await);
    assert_eq!(version(&db, joel.mailbox).await, before);

    joel.delete_forever(&[id], named(&theirs)).await;

    assert!(!joel.has(id).await);
    assert!(uploads(&db).await.contains(&storage::hash(&theirs)));
    // What another Device had yet to save is kept, as a draft of its own.
    let late = joel.save(id, Some(&theirs), &raw("Three", "3")).await;
    let copy = saved_as(&late, "deleted");
    assert_eq!(joel.message(copy).await["labels"], json!([joel.drafts]));
}

/// A person who deletes a draft doesn't mean what was sent. As sent mail it can go, and its
/// Delivery stays, so that it is never sent again.
#[sqlx::test(migrator = "MIGRATOR")]
async fn sent_mail_is_deleted_for_good_only_as_sent_mail(db: PgPool) {
    let sender = Sender::allowed(&db).await;
    let mut joel = Joel::new(&db).await;
    member(&db, sender.workspace, joel.user).await;
    give_access(&db, sender.workspace, sender.mailbox, joel.user).await;
    joel.app = app_checked(db.clone(), &sender.stand_ins);
    joel.mailbox = sender.mailbox;
    joel.drafts = label(&db, sender.mailbox, "Drafts", Some("drafts")).await;
    joel.trash = label(&db, sender.mailbox, "Trash", Some("trash")).await;
    let (id, raw) = (Uuid::now_v7(), raw("Lunch", "Are we still on?"));
    saved(&joel.save(id, None, &raw).await);
    let text = String::from_utf8(raw.clone()).unwrap();
    sender.send(&text).await.unwrap();
    saved(&joel.delete(&[id], json!({})).await);
    // As a draft may be on a Device that hasn't heard, so that only its Delivery says it was sent.
    let file = |add: Uuid, remove: Uuid| json!({ "type": "change_labels", "message_ids": [id], "add": [add], "remove": [remove] });
    let sent = sqlx::query_scalar("SELECT id FROM labels WHERE role = 'sent'")
        .fetch_one(&db)
        .await
        .unwrap();
    saved(&joel.act(file(joel.drafts, sent)).await);
    assert!(joel.is_in_trash(id).await);

    joel.delete_forever(&[id], json!({ id.to_string(): hash(&raw) }))
        .await;
    assert!(joel.has(id).await);
    saved(&joel.act(file(sent, joel.drafts)).await);
    joel.delete_forever(&[id], json!({})).await;

    assert!(!joel.has(id).await);
    let deliveries: i64 =
        sqlx::query_scalar("SELECT count(*) FROM deliveries WHERE message_id = $1")
            .bind(id)
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(deliveries, 1);
    let later = joel
        .save(id, Some(&raw), &self::raw("Lunch", "Later"))
        .await;
    saved_as(&later, "sent");
}
