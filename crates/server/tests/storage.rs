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
use http_body_util::BodyExt;
use posthouse_server::audit::Actor;
use posthouse_server::db::MIGRATOR;
use posthouse_server::jobs::{self, Ran};
use posthouse_server::storage::{self, Hash, WorkspaceKey};
use sqlx::PgPool;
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
        .store(&key, Bytes::copy_from_slice(raw))
        .await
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
    let raw = large_message(200_000);

    let hash = storage.store(&key, raw.clone().into()).await.unwrap();
    let again = storage.store(&key, raw.clone().into()).await.unwrap();

    assert_eq!(hash, again);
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
        storage
            .store(&key, Bytes::from_static(b"Subject: One\r\n\r\n"))
            .await
            .unwrap();
        storage
            .store(&key, Bytes::from_static(b"Subject: Two\r\n\r\n"))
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

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_workspace_whose_key_alone_was_deleted_keeps_its_objects(db: PgPool) {
    let stand_ins = StandIns::default();
    let storage = stand_ins.storage();
    let workspace = common::mail::workspace(&db, "Moss household").await;
    let key = storage
        .key_for_delivery(&db, &delivery(), workspace)
        .await
        .unwrap();
    storage
        .store(&key, Bytes::from_static(b"Subject: One\r\n\r\n"))
        .await
        .unwrap();
    sqlx::query("DELETE FROM workspace_keys")
        .execute(&mut setup(&db).await)
        .await
        .unwrap();

    let kinds = jobs::every_kind(&stand_ins.checks(), &storage);
    while jobs::run_next(&db, &kinds).await.unwrap().is_some() {}

    assert_eq!(stand_ins.blobs.objects().len(), 1);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_deleted_workspaces_objects_are_removed_a_batch_at_a_time(db: PgPool) {
    use posthouse_server::storage::Blobs;

    let stand_ins = StandIns::default();
    let storage = stand_ins.storage();
    let workspace = common::mail::workspace(&db, "Moss household").await;
    storage
        .key_for_delivery(&db, &delivery(), workspace)
        .await
        .unwrap();
    for i in 0..1201 {
        let name = format!("workspaces/{workspace}/raw/{i:064}");
        stand_ins.blobs.put(&name, Bytes::new()).await.unwrap();
    }
    let mut conn = setup(&db).await;
    sqlx::query("DELETE FROM workspace_keys")
        .execute(&mut conn)
        .await
        .unwrap();
    sqlx::query("DELETE FROM workspaces")
        .execute(&mut conn)
        .await
        .unwrap();

    let kinds = jobs::every_kind(&stand_ins.checks(), &storage);
    let mut runs = 0;
    while jobs::run_next(&db, &kinds).await.unwrap().is_some() {
        runs += 1;
    }

    assert_eq!(runs, 3);
    assert!(stand_ins.blobs.objects().is_empty());
}
