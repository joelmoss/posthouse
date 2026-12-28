//! Stored mail (docs/adr/0018): Workspace keys, encrypted objects under
//! hidden names, deleting a Workspace's mail, and downloading raw messages
//! and their parts (docs/specs/sync-protocol.md, section 7).

mod common;

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, StatusCode};
use bytes::Bytes;
use common::checks::StandIns;
use common::mail::*;
use common::*;
use futures_util::future::BoxFuture;
use http_body_util::BodyExt;
use posthouse_server::audit::Actor;
use posthouse_server::db::MIGRATOR;
use posthouse_server::jobs::{self, Ran};
use posthouse_server::storage::blobs::Memory;
use posthouse_server::storage::{self, BlobError, Blobs, Hash, Storage, WorkspaceKey};
use sqlx::PgPool;
use std::ops::Range;
use std::sync::Arc;
use tokio::sync::Barrier;
use tower::ServiceExt;
use uuid::Uuid;

fn delivery() -> Actor {
    Actor::Operator("test delivery".into())
}

/// A User signed in to an app whose stored mail is in `stand_ins.blobs`,
/// with a Mailbox of their own: the app, the Mailbox, its Workspace and the
/// access token.
async fn signed_in(db: &PgPool, stand_ins: &StandIns) -> (Router, Uuid, Uuid, String) {
    let joel = user(db, ADDRESS, Some(PASSWORD)).await;
    let app = app_checked(db.clone(), stand_ins);
    let response = sign_in_with_password(&app).await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.body);
    let token = response.body["access_token"].as_str().unwrap().to_owned();
    let mailbox = own_mailbox(db, joel).await;
    let workspace = sqlx::query_scalar("SELECT workspace_id FROM mailboxes WHERE id = $1")
        .bind(mailbox)
        .fetch_one(db)
        .await
        .unwrap();
    (app, mailbox, workspace, token)
}

/// Stores a raw message as a delivery to the Workspace would, and gives the
/// Mailbox a Message holding it. Returns its hash.
async fn deliver(
    db: &PgPool,
    stand_ins: &StandIns,
    workspace: Uuid,
    mailbox: Uuid,
    raw: &[u8],
) -> Hash {
    let storage = stand_ins.storage();
    let key = storage
        .key_for_delivery(db, &delivery(), workspace)
        .await
        .unwrap();
    let hash = storage
        .store(db, &key, mailbox, Bytes::copy_from_slice(raw))
        .await
        .unwrap()
        .unwrap();
    let id = message(db, mailbox, "Stored", "2026-12-04T09:00:00Z", &[]).await;
    sqlx::query("UPDATE messages SET raw_hash = $2 WHERE id = $1")
        .bind(id)
        .bind(&hash[..])
        .execute(&mut setup(db).await)
        .await
        .unwrap();
    hash
}

struct Download {
    status: StatusCode,
    headers: HeaderMap,
    body: Vec<u8>,
}

async fn download(app: &Router, path: &str, token: &str, headers: &[(&str, &str)]) -> Download {
    let mut request = request("GET", path).header("authorization", format!("Bearer {token}"));
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let response = app
        .clone()
        .oneshot(request.body(Body::empty()).unwrap())
        .await
        .unwrap();
    Download {
        status: response.status(),
        headers: response.headers().clone(),
        body: response
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    }
}

fn raw_path(mailbox: Uuid, hash: &Hash) -> String {
    format!("/v1/mailboxes/{mailbox}/raw/{}", storage::hex(hash))
}

/// A message of about `len` bytes, its lines numbered so any range differs.
fn large_message(len: usize) -> Vec<u8> {
    let mut raw = b"From: ada@example.org\r\nSubject: Large\r\n\r\n".to_vec();
    let mut line = 0;
    while raw.len() < len {
        raw.extend_from_slice(format!("line {line:08}\r\n").as_bytes());
        line += 1;
    }
    raw
}

async fn key_count(db: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM workspace_keys")
        .fetch_one(db)
        .await
        .unwrap()
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn concurrent_first_deliveries_end_with_one_key(db: PgPool) {
    let stand_ins = StandIns::default();
    let workspace = workspace(&db, "Moss household").await;
    let hash = storage::hash(b"a message");

    let deliveries = (0..8).map(|_| {
        let (db, storage) = (db.clone(), stand_ins.storage());
        tokio::spawn(async move {
            let key = storage
                .key_for_delivery(&db, &delivery(), workspace)
                .await
                .unwrap();
            key.object_name(&hash)
        })
    });
    let mut names = Vec::new();
    for delivery in deliveries {
        names.push(delivery.await.unwrap());
    }

    assert_eq!(key_count(&db).await, 1);
    names.dedup();
    assert_eq!(names.len(), 1, "every delivery has the stored key");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn an_object_round_trips_without_showing_its_message_or_hash(db: PgPool) {
    let stand_ins = StandIns::default();
    let storage = stand_ins.storage();
    let workspace = workspace(&db, "Moss household").await;
    let key = storage
        .key_for_delivery(&db, &delivery(), workspace)
        .await
        .unwrap();
    let mailbox = mailbox(&db, workspace).await;
    let raw = large_message(200_000);

    let store = || storage.store(&db, &key, mailbox, raw.clone().into());
    let hash = store().await.unwrap().unwrap();
    let again = store().await.unwrap();

    assert_eq!(Some(hash), again);
    assert_eq!(
        stand_ins.blobs.puts(),
        1,
        "a stored message isn't written again"
    );
    let objects = stand_ins.blobs.objects();
    let (name, bytes) = objects.first_key_value().unwrap();
    assert!(name.starts_with(&format!("workspaces/{workspace}/raw/")));
    assert!(!name.contains(&storage::hex(&hash)));
    let shown = |needle: &[u8]| bytes.windows(needle.len()).any(|window| window == needle);
    assert!(!shown(b"Subject: Large"));
    assert!(!shown(b"line 00001000"));
    assert!(!shown(&hash));

    let stored = storage.find(&key, &hash).await.unwrap().unwrap();
    let read = storage.read(&stored, 0..stored.len()).await.unwrap();
    assert_eq!(read, raw);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_raw_message_downloads_whole_and_uncompressed(db: PgPool) {
    let stand_ins = StandIns::default();
    let (app, mailbox, workspace, token) = signed_in(&db, &stand_ins).await;
    let raw = large_message(300_000);
    let hash = deliver(&db, &stand_ins, workspace, mailbox, &raw).await;

    let got = download(
        &app,
        &raw_path(mailbox, &hash),
        &token,
        &[("accept-encoding", "gzip")],
    )
    .await;

    assert_eq!(got.status, StatusCode::OK);
    assert_eq!(got.body, raw);
    assert_eq!(got.headers["content-type"], "message/rfc822");
    assert_eq!(got.headers["accept-ranges"], "bytes");
    assert_eq!(got.headers["etag"], format!("\"{}\"", storage::hex(&hash)));
    assert!(got.headers.get("content-encoding").is_none());
    assert!(
        got.headers["cache-control"]
            .to_str()
            .unwrap()
            .contains("immutable")
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_range_of_a_large_message_reads_only_its_chunks(db: PgPool) {
    let stand_ins = StandIns::default();
    let (app, mailbox, workspace, token) = signed_in(&db, &stand_ins).await;
    let raw = large_message(5_000_000);
    let hash = deliver(&db, &stand_ins, workspace, mailbox, &raw).await;
    let before = stand_ins.blobs.bytes_read();

    let got = download(
        &app,
        &raw_path(mailbox, &hash),
        &token,
        &[("range", "bytes=3000000-3000099")],
    )
    .await;

    assert_eq!(got.status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(got.body, &raw[3_000_000..3_000_100]);
    assert_eq!(
        got.headers["content-range"],
        format!("bytes 3000000-3000099/{}", raw.len())
    );
    let read = stand_ins.blobs.bytes_read() - before;
    assert!(read <= 2 * (64 * 1024 + 16), "read {read} bytes");

    let tail = download(
        &app,
        &raw_path(mailbox, &hash),
        &token,
        &[("range", "bytes=4000000-")],
    )
    .await;
    assert_eq!(tail.status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(tail.body, &raw[4_000_000..]);

    let past = download(
        &app,
        &raw_path(mailbox, &hash),
        &token,
        &[("range", "bytes=9000000-")],
    )
    .await;
    assert_eq!(past.status, StatusCode::RANGE_NOT_SATISFIABLE);
    assert_eq!(
        past.headers["content-range"],
        format!("bytes */{}", raw.len())
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_hash_not_held_in_the_mailbox_is_not_found_even_if_held_in_another(db: PgPool) {
    let stand_ins = StandIns::default();
    let (app, mailbox, workspace, token) = signed_in(&db, &stand_ins).await;
    // Another Mailbox of the same Workspace, which Joel can't open, holds
    // a message; so does another Workspace's.
    let other_mailbox = common::mail::mailbox(&db, workspace).await;
    let theirs = deliver(
        &db,
        &stand_ins,
        workspace,
        other_mailbox,
        b"Subject: Theirs\r\n\r\nHi",
    )
    .await;
    let elsewhere = common::mail::workspace(&db, "Elsewhere").await;
    let elsewhere_mailbox = common::mail::mailbox(&db, elsewhere).await;
    let far = deliver(
        &db,
        &stand_ins,
        elsewhere,
        elsewhere_mailbox,
        b"Subject: Far\r\n\r\nHi",
    )
    .await;
    let mine = deliver(
        &db,
        &stand_ins,
        workspace,
        mailbox,
        b"Subject: Mine\r\n\r\nHi",
    )
    .await;

    for hash in [theirs, far, storage::hash(b"never stored")] {
        let got = download(&app, &raw_path(mailbox, &hash), &token, &[]).await;
        assert_eq!(got.status, StatusCode::NOT_FOUND);
        let got = download(
            &app,
            &format!("{}/parts/1", raw_path(mailbox, &hash)),
            &token,
            &[],
        )
        .await;
        assert_eq!(got.status, StatusCode::NOT_FOUND);
        let body = format!("{}/body", raw_path(mailbox, &hash));
        let got = download(&app, &body, &token, &[]).await;
        assert_eq!(got.status, StatusCode::NOT_FOUND);
    }
    let got = download(&app, &raw_path(other_mailbox, &theirs), &token, &[]).await;
    assert_eq!(
        got.status,
        StatusCode::NOT_FOUND,
        "a Mailbox Joel can't open"
    );
    let upper = format!(
        "/v1/mailboxes/{mailbox}/raw/{}",
        storage::hex(&mine).to_uppercase()
    );
    assert_eq!(
        download(&app, &upper, &token, &[]).await.status,
        StatusCode::NOT_FOUND
    );

    let got = download(&app, &raw_path(mailbox, &mine), &token, &[]).await;
    assert_eq!(got.status, StatusCode::OK);
    assert_eq!(got.body, b"Subject: Mine\r\n\r\nHi");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_part_downloads_decoded_with_its_own_type(db: PgPool) {
    let stand_ins = StandIns::default();
    let (app, mailbox, workspace, token) = signed_in(&db, &stand_ins).await;
    let raw = b"From: ada@example.org\r\n\
Subject: Agenda\r\n\
MIME-Version: 1.0\r\n\
Content-Type: multipart/mixed; boundary=\"b\"\r\n\
\r\n\
--b\r\n\
Content-Type: text/plain\r\n\
\r\n\
See attached.\r\n\
--b\r\n\
Content-Type: application/pdf; name=\"agenda.pdf\"\r\n\
Content-Disposition: attachment; filename=\"agenda.pdf\"\r\n\
Content-Transfer-Encoding: base64\r\n\
\r\n\
JVBERi0xLjQgYWdlbmRh\r\n\
--b--\r\n";
    let hash = deliver(&db, &stand_ins, workspace, mailbox, raw).await;
    let path = format!("{}/parts/2", raw_path(mailbox, &hash));

    let got = download(&app, &path, &token, &[]).await;
    assert_eq!(got.status, StatusCode::OK);
    assert_eq!(got.headers["content-type"], "application/pdf");
    assert_eq!(got.headers["x-content-type-options"], "nosniff");
    assert_eq!(got.body, b"%PDF-1.4 agenda");

    let got = download(&app, &path, &token, &[("range", "bytes=5-")]).await;
    assert_eq!(got.status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(got.body, b"1.4 agenda");

    let missing = format!("{}/parts/9", raw_path(mailbox, &hash));
    assert_eq!(
        download(&app, &missing, &token, &[]).await.status,
        StatusCode::NOT_FOUND
    );
}

/// Delivers a raw message through the ingest worker, as Postfix would, to an
/// Address of the Mailbox, so its Message has the spans ingest records.
/// Returns its hash.
async fn ingested(
    db: &PgPool,
    stand_ins: &StandIns,
    workspace: Uuid,
    mailbox: Uuid,
    raw: &[u8],
) -> Hash {
    use posthouse_server::ingest::{Ingest, Outcome};

    primary_address(db, workspace, mailbox, "joel@example.com").await;
    sqlx::query("UPDATE domains SET stage = 'verified', dbl_clean_at = now() WHERE name = $1")
        .bind("example.com")
        .execute(&mut setup(db).await)
        .await
        .unwrap();
    label(db, mailbox, "Inbox", Some("inbox")).await;
    label(db, mailbox, "Junk", Some("junk")).await;
    let outcomes = Ingest::new(db.clone(), stand_ins.storage())
        .deliver(Bytes::copy_from_slice(raw), &["joel@example.com".into()])
        .await;
    assert_eq!(outcomes, [Outcome::Delivered]);
    storage::hash(raw)
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_part_reads_only_the_chunks_it_is_in(db: PgPool) {
    use base64::Engine;

    const CHUNK: u64 = 64 * 1024;
    let stand_ins = StandIns::default();
    let (app, mailbox, workspace, token) = signed_in(&db, &stand_ins).await;
    // A spreadsheet of about 300 KB, after 3 MB of text, so it lies in a
    // few chunks of many.
    let csv: Vec<u8> = (0..20_000)
        .flat_map(|row| format!("row {row:05};caf\u{e9}\n").into_bytes())
        .collect();
    let encoded = base64::engine::general_purpose::STANDARD.encode(&csv);
    let mut raw = b"From: ada@example.org\r\n\
To: joel@example.com\r\n\
Subject: Figures\r\n\
MIME-Version: 1.0\r\n\
Content-Type: multipart/mixed; boundary=\"b\"\r\n\
\r\n\
--b\r\n\
Content-Type: text/plain\r\n\
\r\n"
        .to_vec();
    let mut line = 0;
    while raw.len() < 3_000_000 {
        raw.extend_from_slice(format!("line {line:08}\r\n").as_bytes());
        line += 1;
    }
    raw.extend_from_slice(
        b"--b\r\n\
Content-Type: text/csv; charset=utf-8; name=\"figures.csv\"\r\n\
Content-Disposition: attachment; filename=\"figures.csv\"\r\n\
Content-Transfer-Encoding: base64\r\n\
\r\n",
    );
    for line in encoded.as_bytes().chunks(76) {
        raw.extend_from_slice(line);
        raw.extend_from_slice(b"\r\n");
    }
    raw.extend_from_slice(b"--b--\r\n");
    let hash = ingested(&db, &stand_ins, workspace, mailbox, &raw).await;
    let span: serde_json::Value =
        sqlx::query_scalar("SELECT attachment_spans -> '2' FROM messages WHERE raw_hash = $1")
            .bind(&hash[..])
            .fetch_one(&db)
            .await
            .unwrap();
    let (start, end) = (
        span["start"].as_u64().unwrap(),
        span["end"].as_u64().unwrap(),
    );
    // The sealed bytes of the chunks the part is in: each holds 64 KiB, or
    // less if it is the message's last, and a 16-byte tag.
    let chunks: u64 = (start / CHUNK..=(end - 1) / CHUNK)
        .map(|index| ((index + 1) * CHUNK).min(raw.len() as u64) - index * CHUNK + 16)
        .sum();
    assert!(chunks < raw.len() as u64 / 4);
    let path = format!("{}/parts/2", raw_path(mailbox, &hash));

    let before = stand_ins.blobs.bytes_read();
    let got = download(&app, &path, &token, &[]).await;
    let read = stand_ins.blobs.bytes_read() - before;

    assert_eq!(got.status, StatusCode::OK);
    assert_eq!(got.body, csv);
    // The type comes from the span too.
    assert_eq!(got.headers["content-type"], "text/csv; charset=utf-8");
    assert_eq!(read, chunks, "only the part's chunks");

    let before = stand_ins.blobs.bytes_read();
    let got = download(&app, &path, &token, &[("range", "bytes=1000-1999")]).await;
    let read = stand_ins.blobs.bytes_read() - before;

    assert_eq!(got.body, &csv[1000..2000]);
    assert_eq!(read, chunks, "only the part's chunks");
}

/// A Device opens a message with a large attachment so, and asks for that by itself.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_message_downloads_without_what_its_attachments_hold(db: PgPool) {
    let stand_ins = StandIns::default();
    let (app, mailbox, workspace, token) = signed_in(&db, &stand_ins).await;
    let around = |held: &str| {
        format!(
            "From: ada@example.org\r\nTo: joel@example.com\r\nSubject: Agenda\r\n\
             MIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=\"b\"\r\n\r\n\
             --b\r\nContent-Type: text/plain\r\n\r\nSee attached.\r\n\
             --b\r\nContent-Type: application/pdf; name=\"agenda.pdf\"\r\n\
             Content-Transfer-Encoding: base64\r\n\r\n{held}\r\n--b--\r\n"
        )
    };
    let raw = around(&"JVBERi0xLjQgYWdlbmRh\r\n".repeat(50_000));
    let hash = ingested(&db, &stand_ins, workspace, mailbox, raw.as_bytes()).await;
    let path = format!("{}/body", raw_path(mailbox, &hash));

    let before = stand_ins.blobs.bytes_read();
    let got = download(&app, &path, &token, &[]).await;
    let read = stand_ins.blobs.bytes_read() - before;

    assert_eq!(got.status, StatusCode::OK);
    assert_eq!(got.headers["content-type"], "message/rfc822");
    assert_eq!(String::from_utf8(got.body.clone()).unwrap(), around(""));
    assert!(read < raw.len() as u64 / 4, "read {read}");
    let tag = got.headers["etag"].to_str().unwrap();
    let resumed = [("range", "bytes=100-"), ("if-range", tag)];
    let rest = download(&app, &path, &token, &resumed).await;
    assert_eq!(rest.status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(rest.body, &got.body[100..]);

    // One from before spans were recorded is parsed.
    sqlx::query("UPDATE messages SET attachment_spans = jsonb_set(attachment_spans, '{2}', '{}')")
        .execute(&db)
        .await
        .unwrap();
    let parsed = download(&app, &path, &token, &[]).await;
    assert_eq!(parsed.body, got.body);
    // So is one with none recorded, or a sender could have it all sent.
    sqlx::query("UPDATE messages SET attachment_spans = '{}'")
        .execute(&db)
        .await
        .unwrap();
    let parsed = download(&app, &path, &token, &[]).await;
    assert_eq!(parsed.body, got.body);
}

/// Anyone can send one, and every Device asks for it by itself.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_message_of_very_many_small_attachments_takes_few_reads(db: PgPool) {
    let stand_ins = StandIns::default();
    let (app, mailbox, workspace, token) = signed_in(&db, &stand_ins).await;
    let around = |held: &str| {
        let mut raw = "From: ada@example.org\r\nTo: joel@example.com\r\nSubject: Many\r\n\
             MIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=\"b\"\r\n\r\n"
            .to_owned();
        for _ in 0..9_000 {
            raw.push_str("--b\r\nContent-Type: application/x; name=a\r\n\r\n");
            raw.push_str(held);
            raw.push_str("\r\n");
        }
        raw + "--b--\r\n"
    };
    let raw = around(&"x".repeat(250));
    let hash = ingested(&db, &stand_ins, workspace, mailbox, raw.as_bytes()).await;
    let len = raw.len() as u64;
    assert!(len > 2 * 1024 * 1024);

    let (reads, bytes) = (stand_ins.blobs.reads(), stand_ins.blobs.bytes_read());
    let path = format!("{}/body", raw_path(mailbox, &hash));
    let got = download(&app, &path, &token, &[]).await;
    let reads = stand_ins.blobs.reads() - reads;
    let bytes = stand_ins.blobs.bytes_read() - bytes;

    assert_eq!(got.status, StatusCode::OK);
    assert!(got.body == around("").as_bytes());
    assert!(reads < 10, "{reads} reads");
    assert!(bytes < len * 3 / 2, "{bytes} bytes read of {len}");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn deleting_a_workspace_deletes_its_key_at_once_then_its_objects(db: PgPool) {
    use posthouse_server::sign_up::UNVERIFIED_DAYS;

    let stand_ins = StandIns::default();
    // A sign-up whose Domain was never verified, with stored mail made by
    // hand, and another Workspace's, which stays.
    let app = app_checked(db.clone(), &stand_ins);
    common::web::sign_up(&app, "joel@example.com", PASSWORD).await;
    let gone: Uuid = sqlx::query_scalar("SELECT id FROM workspaces")
        .fetch_one(&db)
        .await
        .unwrap();
    let kept = common::mail::workspace(&db, "Kept").await;
    let storage = stand_ins.storage();
    let mut keys: Vec<WorkspaceKey> = Vec::new();
    for workspace in [gone, kept] {
        let key = storage
            .key_for_delivery(&db, &delivery(), workspace)
            .await
            .unwrap();
        let mailbox = mailbox(&db, workspace).await;
        storage
            .store(
                &db,
                &key,
                mailbox,
                Bytes::from_static(b"Subject: One\r\n\r\n"),
            )
            .await
            .unwrap();
        storage
            .store(
                &db,
                &key,
                mailbox,
                Bytes::from_static(b"Subject: Two\r\n\r\n"),
            )
            .await
            .unwrap();
        keys.push(key);
    }
    sqlx::query(
        "UPDATE workspaces SET created_at = now() - make_interval(days => $1 + 1) WHERE id = $2",
    )
    .bind(UNVERIFIED_DAYS)
    .bind(gone)
    .execute(&mut setup(&db).await)
    .await
    .unwrap();

    posthouse_server::cleanup::run(&db).await.unwrap();

    let mut conn = db.acquire().await.unwrap();
    assert!(
        storage.key(&mut conn, gone).await.unwrap().is_none(),
        "the key is gone at once"
    );
    assert!(storage.key(&mut conn, kept).await.unwrap().is_some());
    let queued: Vec<serde_json::Value> =
        sqlx::query_scalar("SELECT payload FROM jobs WHERE kind = 'raw-delete'")
            .fetch_all(&db)
            .await
            .unwrap();
    assert_eq!(queued, [serde_json::json!({ "workspace_id": gone })]);
    assert_eq!(
        stand_ins.blobs.objects().len(),
        4,
        "objects wait for the job"
    );

    let kinds = jobs::every_kind(&stand_ins.checks(), &storage);
    while let Some(ran) = jobs::run_next(&db, &kinds).await.unwrap() {
        assert!(matches!(ran, Ran::Finished(_)), "{ran:?}");
    }

    let left: Vec<String> = stand_ins.blobs.objects().into_keys().collect();
    assert_eq!(left.len(), 2);
    assert!(
        left.iter()
            .all(|name| name.starts_with(&format!("workspaces/{kept}/")))
    );
}

/// Stores two messages for a new Workspace: its ID, its Mailbox's, and its key.
async fn workspace_with_mail(db: &PgPool, stand_ins: &StandIns) -> (Uuid, Uuid, WorkspaceKey) {
    let storage = stand_ins.storage();
    let workspace = common::mail::workspace(db, "Moss household").await;
    let key = storage
        .key_for_delivery(db, &delivery(), workspace)
        .await
        .unwrap();
    let mailbox = mailbox(db, workspace).await;
    for raw in [&b"Subject: One\r\n\r\n"[..], b"Subject: Two\r\n\r\n"] {
        storage
            .store(db, &key, mailbox, Bytes::from_static(raw))
            .await
            .unwrap();
    }
    (workspace, mailbox, key)
}

/// Deletes the Workspace by hand, key first, as `delete_workspace` does.
async fn delete_by_hand(db: &PgPool, workspace: Uuid) {
    let mut conn = setup(db).await;
    sqlx::query("DELETE FROM workspace_keys WHERE workspace_id = $1")
        .bind(workspace)
        .execute(&mut conn)
        .await
        .unwrap();
    sqlx::query("DELETE FROM mailboxes WHERE workspace_id = $1")
        .bind(workspace)
        .execute(&mut conn)
        .await
        .unwrap();
    sqlx::query("DELETE FROM workspaces WHERE id = $1")
        .bind(workspace)
        .execute(&mut conn)
        .await
        .unwrap();
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_workspace_whose_key_was_deleted_earlier_still_has_its_objects_removed(db: PgPool) {
    let stand_ins = StandIns::default();
    let (workspace, _, _) = workspace_with_mail(&db, &stand_ins).await;
    sqlx::query("DELETE FROM workspace_keys")
        .execute(&mut setup(&db).await)
        .await
        .unwrap();
    let kinds = jobs::every_kind(&stand_ins.checks(), &stand_ins.storage());
    while jobs::run_next(&db, &kinds).await.unwrap().is_some() {}
    assert_eq!(
        stand_ins.blobs.objects().len(),
        2,
        "kept while the Workspace is"
    );

    delete_by_hand(&db, workspace).await;
    while jobs::run_next(&db, &kinds).await.unwrap().is_some() {}

    assert!(stand_ins.blobs.objects().is_empty());
}

/// Object storage whose puts wait twice at the barrier before they land.
struct SlowPuts {
    blobs: Arc<Memory>,
    barrier: Barrier,
}

impl Blobs for SlowPuts {
    fn size<'a>(&'a self, name: &'a str) -> BoxFuture<'a, Result<Option<u64>, BlobError>> {
        self.blobs.size(name)
    }

    fn put<'a>(&'a self, name: &'a str, bytes: Bytes) -> BoxFuture<'a, Result<(), BlobError>> {
        Box::pin(async move {
            self.barrier.wait().await;
            self.barrier.wait().await;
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
        self.blobs.delete_once(name)
    }
}

/// Stores a message whose Workspace is deleted, and its objects removed, just before it is written.
/// Then `deleted` runs.
async fn store_late(
    db: &PgPool,
    stand_ins: &StandIns,
    (workspace, mailbox, key): (Uuid, Uuid, WorkspaceKey),
    deleted: impl FnOnce(),
) -> Result<Option<Hash>, jobs::Error> {
    let slow = Arc::new(SlowPuts {
        blobs: stand_ins.blobs.clone(),
        barrier: Barrier::new(2),
    });
    let storage = Storage {
        blobs: slow.clone(),
        ..stand_ins.storage()
    };
    let raw = Bytes::from_static(b"Subject: Late\r\n\r\n");
    let (late, ()) = tokio::join!(storage.store(db, &key, mailbox, raw), async {
        slow.barrier.wait().await;
        delete_by_hand(db, workspace).await;
        let kinds = jobs::every_kind(&stand_ins.checks(), &stand_ins.storage());
        while jobs::run_next(db, &kinds).await.unwrap().is_some() {}
        deleted();
        slow.barrier.wait().await;
    });
    late
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn mail_stored_after_its_workspace_is_deleted_is_removed_at_once(db: PgPool) {
    let stand_ins = StandIns::default();
    let there = workspace_with_mail(&db, &stand_ins).await;

    let late = store_late(&db, &stand_ins, there, || {}).await;

    assert!(late.is_err());
    assert!(stand_ins.blobs.objects().is_empty());
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn mail_stored_late_that_cant_be_deleted_at_once_is_deleted_by_a_job(db: PgPool) {
    let stand_ins = StandIns::default();
    let there = workspace_with_mail(&db, &stand_ins).await;

    let late = store_late(&db, &stand_ins, there, || {
        stand_ins.blobs.refuse_deletes(true)
    })
    .await;
    assert!(late.is_err());
    assert_eq!(stand_ins.blobs.objects().len(), 1);

    stand_ins.blobs.refuse_deletes(false);
    let kinds = jobs::every_kind(&stand_ins.checks(), &stand_ins.storage());
    while jobs::run_next(&db, &kinds).await.unwrap().is_some() {}
    assert!(stand_ins.blobs.objects().is_empty());
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_dead_delete_job_tries_again_a_day_later(db: PgPool) {
    let stand_ins = StandIns::default();
    let (workspace, _, _) = workspace_with_mail(&db, &stand_ins).await;
    delete_by_hand(&db, workspace).await;
    stand_ins.blobs.refuse_deletes(true);
    sqlx::query("UPDATE jobs SET attempts = $1 - 1")
        .bind(jobs::MAX_ATTEMPTS)
        .execute(&db)
        .await
        .unwrap();

    let kinds = jobs::every_kind(&stand_ins.checks(), &stand_ins.storage());
    let ran = jobs::run_next(&db, &kinds).await.unwrap().unwrap();

    assert!(matches!(ran, Ran::Failed { dead: true, .. }), "{ran:?}");
    let waiting: Vec<bool> = sqlx::query_scalar(
        "SELECT run_at > now() + interval '23 hours' FROM jobs
         WHERE kind = 'raw-delete' AND dead_at IS NULL",
    )
    .fetch_all(&db)
    .await
    .unwrap();
    assert_eq!(waiting, [true]);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_deleted_workspaces_objects_are_removed_a_batch_at_a_time(db: PgPool) {
    let stand_ins = StandIns::default();
    let workspace = common::mail::workspace(&db, "Moss household").await;
    for i in 0..201 {
        let name = format!("workspaces/{workspace}/raw/{i:064}");
        stand_ins.blobs.put(&name, Bytes::new()).await.unwrap();
    }
    delete_by_hand(&db, workspace).await;

    let kinds = jobs::every_kind(&stand_ins.checks(), &stand_ins.storage());
    let mut runs = 0;
    while jobs::run_next(&db, &kinds).await.unwrap().is_some() {
        runs += 1;
    }

    assert_eq!(runs, 3);
    assert!(stand_ins.blobs.objects().is_empty());
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_message_that_wont_decrypt_answers_500_before_sending_any_of_it(db: PgPool) {
    let stand_ins = StandIns::default();
    let (app, mailbox, workspace, token) = signed_in(&db, &stand_ins).await;
    let hash = deliver(&db, &stand_ins, workspace, mailbox, &large_message(100_000)).await;
    let (name, bytes) = stand_ins.blobs.objects().pop_first().unwrap();
    let mut broken = bytes.to_vec();
    broken[10] ^= 1;
    stand_ins.blobs.put(&name, broken.into()).await.unwrap();

    let got = download(&app, &raw_path(mailbox, &hash), &token, &[]).await;

    assert_eq!(got.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(got.headers.get("cache-control").is_none());
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn only_the_stored_messages_a_message_names_and_storage_lacks_are_missing(db: PgPool) {
    let stand_ins = StandIns::default();
    let storage = stand_ins.storage();
    let mut lost = Vec::new();
    for name in ["Moss household", "Another"] {
        let workspace = workspace(&db, name).await;
        // Two Mailboxes hold the message that goes, which is stored once.
        let mailboxes = [mailbox(&db, workspace).await, mailbox(&db, workspace).await];
        let gone = deliver(&db, &stand_ins, workspace, mailboxes[0], b"One").await;
        deliver(&db, &stand_ins, workspace, mailboxes[1], b"One").await;
        deliver(&db, &stand_ins, workspace, mailboxes[0], b"Two").await;
        let mut conn = db.acquire().await.unwrap();
        let key = storage.key(&mut conn, workspace).await.unwrap().unwrap();
        // Stored, but named by no Message.
        storage
            .store(&db, &key, mailboxes[0], Bytes::from_static(b"Three"))
            .await
            .unwrap();
        lost.push(key.object_name(&gone));
    }
    assert!(storage.missing(&db).await.unwrap().is_empty());

    for name in &lost {
        stand_ins.blobs.delete(name).await.unwrap();
    }

    let mut missing = storage.missing(&db).await.unwrap();
    missing.sort();
    lost.sort();
    assert_eq!(missing, lost);
}
