//! A signed-in Device on a Mailbox that can send, which saves drafts and sends them.

use super::mail::{give_access, history, label, member};
use super::sender::Sender;
use super::{
    ADDRESS, PASSWORD, Response, app_checked, get_signed_in, request, send, sign_in_with_password,
    user,
};
use axum::Router;
use axum::body::Body;
use axum::http::StatusCode;
use posthouse_server::storage;
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

/// Everything about mail that a send may write, to see that one wrote nothing.
const EVERYTHING: &str = "SELECT jsonb_build_object(
    'version', (SELECT jsonb_agg(version ORDER BY id) FROM mailboxes),
    'threads', (SELECT jsonb_agg(to_jsonb(t) ORDER BY id) FROM threads t),
    'messages', (SELECT jsonb_agg(to_jsonb(m) ORDER BY id) FROM messages m),
    'labels', (SELECT jsonb_agg(to_jsonb(l) ORDER BY message_id, label_id) FROM message_labels l),
    'deliveries', (SELECT jsonb_agg(to_jsonb(d) ORDER BY id) FROM deliveries d),
    'jobs', (SELECT jsonb_agg(to_jsonb(j) ORDER BY id) FROM jobs j))";

#[derive(Clone)]
pub struct Device {
    pub db: PgPool,
    pub app: Router,
    pub token: String,
    pub user: Uuid,
    pub mailbox: Uuid,
    pub drafts: Uuid,
    pub trash: Uuid,
}

pub fn hash(raw: &[u8]) -> String {
    storage::hex(&storage::hash(raw))
}

impl Device {
    pub async fn new(sender: &Sender) -> Self {
        let db = &sender.db;
        let user = user(db, ADDRESS, Some(PASSWORD)).await;
        member(db, sender.workspace, user).await;
        give_access(db, sender.workspace, sender.mailbox, user).await;
        let app = app_checked(db.clone(), &sender.stand_ins);
        let signed_in = sign_in_with_password(&app).await;
        Self {
            db: db.clone(),
            token: signed_in.body["access_token"].as_str().unwrap().to_owned(),
            app,
            user,
            mailbox: sender.mailbox,
            drafts: label(db, sender.mailbox, "Drafts", Some("drafts")).await,
            trash: label(db, sender.mailbox, "Trash", Some("trash")).await,
        }
    }

    pub async fn upload(&self, raw: &[u8]) {
        let path = format!("/v1/mailboxes/{}/raw/{}", self.mailbox, hash(raw));
        let request = request("PUT", &path)
            .header("authorization", format!("Bearer {}", self.token))
            .body(Body::from(raw.to_vec()))
            .unwrap();
        let answer = send(&self.app, request).await;
        assert_eq!(answer.status, StatusCode::NO_CONTENT, "{}", answer.body);
    }

    /// Posts one Action, from a Device that believes the server is in this history.
    pub async fn post(&self, history: Uuid, id: Uuid, mut change: Value) -> Response {
        change["id"] = json!(id);
        let batch = json!({ "history": history, "actions": [change] });
        let path = format!("/v1/mailboxes/{}/actions", self.mailbox);
        let request = request("POST", &path)
            .header("authorization", format!("Bearer {}", self.token))
            .header("content-type", "application/json")
            .body(Body::from(batch.to_string()))
            .unwrap();
        send(&self.app, request).await
    }

    /// Sends one Action under this ID, and returns its result.
    pub async fn act_as(&self, id: Uuid, change: Value) -> Value {
        let answer = self.post(history(&self.db).await, id, change).await;
        assert_eq!(answer.status, StatusCode::OK, "{}", answer.body);
        answer.body["results"][0].clone()
    }

    pub async fn act(&self, change: Value) -> Value {
        self.act_as(Uuid::now_v7(), change).await
    }

    /// Uploads and saves `raw` as this draft, and returns the result.
    pub async fn save(&self, id: Uuid, base: Option<&[u8]>, raw: &[u8]) -> Value {
        self.upload(raw).await;
        let base = base.map(hash);
        let save = json!({ "type": "save_draft", "message_id": id, "base_raw": base,
                           "raw": hash(raw) });
        self.act(save).await
    }

    /// A new draft with this text, saved.
    pub async fn draft(&self, raw: &[u8]) -> Uuid {
        let id = Uuid::now_v7();
        let saved = self.save(id, None, raw).await;
        assert_eq!(saved["status"], "applied", "{saved}");
        assert_eq!(saved.get("saved_as"), None, "{saved}");
        id
    }

    /// Sends the draft, for the first time and in the history the server is in.
    pub async fn send(&self, id: Uuid, raw: &[u8]) -> Value {
        let now = history(&self.db).await;
        self.act(send_draft(id, raw, now)).await
    }

    pub async fn messages(&self) -> Vec<Value> {
        let path = format!("/v1/mailboxes/{}/messages", self.mailbox);
        let page = get_signed_in(&self.app, &path, &self.token).await;
        page.body["messages"].as_array().unwrap().clone()
    }

    pub async fn message(&self, id: Uuid) -> Value {
        let messages = self.messages().await;
        let mut messages = messages.into_iter();
        messages.find(|m| m["id"] == json!(id)).unwrap()
    }

    /// Adds and takes off Labels, whatever the Message is.
    pub async fn file(&self, id: Uuid, add: &[Uuid], remove: &[Uuid]) {
        let change = json!({ "type": "change_labels", "message_ids": [id], "add": add,
                             "remove": remove });
        assert_eq!(self.act(change).await["status"], "applied");
    }

    pub async fn delete_forever(&self, id: Uuid) {
        self.file(id, &[self.trash], &[]).await;
        let delete = json!({ "type": "delete_forever", "message_ids": [id],
                             "drafts": { id.to_string(): self.message(id).await["raw"] } });
        let was_draft = self.act(delete).await;
        assert_eq!(was_draft["status"], "applied");
        let sent = json!({ "type": "delete_forever", "message_ids": [id] });
        assert_eq!(self.act(sent).await["status"], "applied");
        assert!(!self.messages().await.iter().any(|m| m["id"] == json!(id)));
    }

    pub async fn everything(&self) -> Value {
        sqlx::query_scalar(EVERYTHING)
            .fetch_one(&self.db)
            .await
            .unwrap()
    }
}

pub fn send_draft(id: Uuid, raw: &[u8], first_tried_in: Uuid) -> Value {
    json!({ "type": "send", "message_id": id, "raw": hash(raw), "answers": null,
            "first_tried_in": first_tried_in })
}

/// The name of the problem that an Action was rejected with.
pub fn rejected(result: &Value) -> &str {
    assert_eq!(result["status"], "rejected", "{result}");
    let kind = result["problem"]["type"].as_str().unwrap();
    kind.strip_prefix("https://posthouse.email/problems/")
        .unwrap()
}
