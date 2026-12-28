//! Uploads that go on from where they were cut off (docs/specs/sync-protocol.md, section 7,
//! docs/adr/0039).

mod common;

use axum::Router;
use axum::body::Body;
use axum::extract::connect_info::MockConnectInfo;
use axum::http::StatusCode;
use bytes::Bytes;
use common::checks::StandIns;
use common::device::{Device, hash, rejected};
use common::mail::*;
use common::sender::Sender;
use common::*;
use futures_util::StreamExt;
use futures_util::future::{BoxFuture, join_all};
use posthouse_protocol::MAX_RAW_BYTES;
use posthouse_server::cleanup;
use posthouse_server::db::MIGRATOR;
use posthouse_server::http::router;
use posthouse_server::state::{AppState, Settings};
use posthouse_server::storage::blobs::Memory;
use posthouse_server::storage::partials::{Limits, Partials};
use posthouse_server::storage::{self, BlobError, Blobs, sealed::CHUNK};
use posthouse_server::uploads::{Finishing, STALLED};
use serde_json::json;
use sqlx::PgPool;
use std::fs::{self, File, Permissions};
use std::io;
use std::net::SocketAddr;
use std::ops::Range;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Semaphore, mpsc, watch};
use tokio::task::JoinHandle;
use uuid::Uuid;

const C: usize = CHUNK as usize;
const DAY: Duration = Duration::from_secs(24 * 60 * 60);
const IN_USE: Duration = Duration::from_secs(120);

/// A folder of the test's own, gone when it is dropped.
struct Folder(PathBuf);

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Joel's Device, on a server whose unfinished uploads are in a folder of its own.
struct Joel {
    device: Device,
    sender: Sender,
    folder: Folder,
    limits: Limits,
    stop: watch::Sender<bool>,
}

/// A message of this many bytes, unlike any with another seed.
fn message(len: usize, seed: u8) -> Vec<u8> {
    let mut raw = format!("Subject: {seed}\r\n\r\n").into_bytes();
    let mut n = u32::from(seed) + 1;
    let letters = std::iter::repeat_with(|| {
        n = n.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        b'a' + (n >> 24) as u8 % 26
    });
    raw.extend(letters.take(len));
    raw.truncate(len);
    raw
}

impl Joel {
    async fn new(db: &PgPool) -> Joel {
        Self::with(db, Limits::default()).await
    }

    async fn with(db: &PgPool, limits: Limits) -> Joel {
        let sender = Sender::allowed(db).await;
        let folder = std::env::temp_dir().join(format!("posthouse-resuming-{}", Uuid::now_v7()));
        let mut joel = Joel {
            device: Device::new(&sender).await,
            sender,
            folder: Folder(folder),
            limits,
            stop: watch::channel(false).0,
        };
        joel.restart();
        joel
    }

    fn stand_ins(&self) -> &StandIns {
        &self.sender.stand_ins
    }

    fn state(&self) -> AppState {
        let mut state = AppState::new(self.device.db.clone(), Settings::default()).unwrap();
        state.checks = self.stand_ins().checks();
        state.storage = self.stand_ins().storage();
        state.partials = Partials::open(&self.folder.0, self.limits).unwrap();
        state.stopping = self.stop.subscribe();
        state
    }

    /// Another server, with what this one has on its disk.
    fn another_server(&self) -> Router {
        router(self.state()).layer(MockConnectInfo(SocketAddr::from(CALLER)))
    }

    fn restart(&mut self) {
        self.stop = watch::channel(false).0;
        self.device.app = self.another_server();
    }

    fn path(&self, mailbox: Uuid, hash: &str) -> String {
        format!("/v1/mailboxes/{mailbox}/raw/{hash}")
    }

    async fn ask(&self, method: &str, hash: &str, range: Option<String>, body: Body) -> Response {
        let path = self.path(self.device.mailbox, hash);
        ask(
            &self.device.app,
            &self.device.token,
            method,
            &path,
            range,
            body,
        )
        .await
    }

    /// Sends `raw[from..to]`.
    async fn put(&self, raw: &[u8], from: usize, to: usize) -> Response {
        let body = Body::from(raw[from..to].to_vec());
        self.ask("PUT", &hash(raw), range(from, to, raw.len()), body)
            .await
    }

    /// Where the server says to go on from, or nothing if it has the whole.
    async fn offset(&self, raw: &[u8]) -> Option<usize> {
        let answer = self.ask("HEAD", &hash(raw), None, Body::empty()).await;
        match answer.status {
            StatusCode::OK => None,
            StatusCode::NOT_FOUND => Some(upload_offset(&answer)),
            other => panic!("{other}"),
        }
    }

    /// Begins to send `raw[from..to]`, a piece at a time as it is told to.
    fn begin(&self, raw: &[u8], from: usize, to: usize) -> Slow {
        let (pieces, coming) = mpsc::unbounded_channel::<io::Result<Bytes>>();
        let body = Body::from_stream(futures_util::stream::unfold(coming, async |mut coming| {
            coming.recv().await.map(|piece| (piece, coming))
        }));
        let (app, token) = (self.device.app.clone(), self.device.token.clone());
        let path = self.path(self.device.mailbox, &hash(raw));
        let range = range(from, to, raw.len());
        Slow {
            pieces,
            answer: tokio::spawn(async move { ask(&app, &token, "PUT", &path, range, body).await }),
        }
    }

    async fn until_held(&self, raw: &[u8], offset: usize) {
        for _ in 0..1000 {
            if self.offset(raw).await == Some(offset) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("the server never held {offset} bytes");
    }

    fn files(&self) -> Vec<PathBuf> {
        let files = fs::read_dir(&self.folder.0).unwrap();
        files.map(|file| file.unwrap().path()).collect()
    }

    /// As if this long had passed since a byte last came for any.
    fn time_passes(&self, how_long: Duration) {
        for path in self.files() {
            let file = File::options().write(true).open(path).unwrap();
            let then = file.metadata().unwrap().modified().unwrap() - how_long;
            file.set_modified(then).unwrap();
        }
    }

    /// That the server has stored exactly this, and nothing is left of its upload.
    async fn assert_stored(&self, raw: &[u8]) {
        assert_eq!(self.offset(raw).await, None);
        let storage = self.stand_ins().storage();
        let mut conn = self.device.db.acquire().await.unwrap();
        let key = storage.key(&mut conn, self.sender.workspace).await;
        let key = key.unwrap().unwrap();
        let stored = storage.find(&key, &storage::hash(raw)).await;
        let stored = stored.unwrap().unwrap();
        let bytes = storage.read(&stored, 0..stored.len()).await.unwrap();
        assert!(bytes == raw, "what is stored isn't what was sent");
    }
}

/// An upload under way.
struct Slow {
    pieces: mpsc::UnboundedSender<io::Result<Bytes>>,
    answer: JoinHandle<Response>,
}

impl Slow {
    fn send(&self, bytes: &[u8]) {
        let _ = self.pieces.send(Ok(Bytes::copy_from_slice(bytes)));
    }

    /// The answer, once nothing more is sent.
    async fn end(self) -> Response {
        drop(self.pieces);
        self.answer.await.unwrap()
    }

    /// As when the connection fails.
    async fn cut(self) {
        let _ = self.pieces.send(Err(io::Error::other("cut off")));
        self.answer.await.unwrap();
    }
}

fn range(from: usize, to: usize, of: usize) -> Option<String> {
    Some(format!("bytes {from}-{}/{of}", to - 1))
}

async fn ask(
    app: &Router,
    token: &str,
    method: &str,
    path: &str,
    range: Option<String>,
    body: Body,
) -> Response {
    let mut asked = request(method, path).header("authorization", format!("Bearer {token}"));
    if let Some(range) = range {
        asked = asked.header("content-range", range);
    }
    send(app, asked.body(body).unwrap()).await
}

fn upload_offset(answer: &Response) -> usize {
    let offset = answer.headers["upload-offset"].to_str().unwrap();
    offset.parse().unwrap()
}

/// The offset in a `202`.
fn goes_on(answer: &Response) -> usize {
    assert_eq!(answer.status, StatusCode::ACCEPTED, "{}", answer.body);
    upload_offset(answer)
}

#[track_caller]
fn stored(answer: &Response) {
    assert_eq!(answer.status, StatusCode::NO_CONTENT, "{}", answer.body);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_part_is_kept_in_whole_chunks_and_never_the_last(db: PgPool) {
    let joel = Joel::new(&db).await;
    let mut seed = 0;
    for total in [2 * C, 2 * C + 1, 3 * C - 1, 3 * C] {
        let edges = [1, C - 1, C, C + 1, 2 * C - 1, 2 * C, 2 * C + 1, total - 1];
        for cut in edges.into_iter().filter(|cut| *cut < total) {
            seed += 1;
            let raw = message(total, seed);
            let kept = cut / C * C;
            let part = joel.put(&raw, 0, cut).await;
            assert_eq!(goes_on(&part), kept, "{cut} of {total}");
            assert_eq!(joel.offset(&raw).await, Some(kept), "{cut} of {total}");
            stored(&joel.put(&raw, kept, total).await);
            joel.assert_stored(&raw).await;
            assert!(joel.files().is_empty());
        }
    }
    // One that fits in a chunk needs no file.
    let raw = message(C, 200);
    assert_eq!(goes_on(&joel.put(&raw, 0, C - 1).await), 0);
    assert!(joel.files().is_empty());
    stored(&joel.put(&raw, 0, C).await);
    joel.assert_stored(&raw).await;
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn an_upload_cut_off_goes_on_from_there_even_on_a_new_server(db: PgPool) {
    let mut joel = Joel::new(&db).await;
    let raw = message(5 * C + 77, 1);
    let upload = joel.begin(&raw, 0, raw.len());
    // In pieces that don't end where a chunk does.
    for piece in raw[..2 * C + 100].chunks(C / 3) {
        upload.send(piece);
    }
    // What has come so far is told of while the rest is on its way.
    joel.until_held(&raw, 2 * C).await;
    upload.cut().await;
    assert_eq!(joel.offset(&raw).await, Some(2 * C));

    joel.restart();
    assert_eq!(joel.offset(&raw).await, Some(2 * C));
    assert_eq!(goes_on(&joel.put(&raw, 2 * C, 4 * C + 1).await), 4 * C);
    joel.restart();
    stored(&joel.put(&raw, 4 * C, raw.len()).await);
    joel.assert_stored(&raw).await;
    assert!(joel.files().is_empty());
}

/// Over a real connection, which the Device's end just closes.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_connection_that_drops_leaves_what_it_brought(db: PgPool) {
    let joel = Joel::new(&db).await;
    let raw = message(4 * C, 1);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let served = joel.another_server();
    let server = tokio::spawn(async move { axum::serve(listener, served).await });
    let ask = |method: &str, range: &str, len: usize| {
        format!(
            "{method} {} HTTP/1.1\r\nhost: localhost\r\nposthouse-app: {APP_VERSION}\r\n\
             authorization: Bearer {}\r\ncontent-length: {len}\r\nconnection: close\r\n{range}\r\n",
            joel.path(joel.device.mailbox, &hash(&raw)),
            joel.device.token
        )
    };
    let part = |from: usize| {
        let range = range(from, raw.len(), raw.len()).unwrap();
        ask(
            "PUT",
            &format!("content-range: {range}\r\n"),
            raw.len() - from,
        )
    };
    let mut dropped = TcpStream::connect(address).await.unwrap();
    dropped.write_all(part(0).as_bytes()).await.unwrap();
    dropped.write_all(&raw[..2 * C + 9]).await.unwrap();
    joel.until_held(&raw, 2 * C).await;
    drop(dropped);

    let mut again = TcpStream::connect(address).await.unwrap();
    again.write_all(part(2 * C).as_bytes()).await.unwrap();
    again.write_all(&raw[2 * C..]).await.unwrap();
    let mut answer = String::new();
    again.read_to_string(&mut answer).await.unwrap();
    assert!(answer.starts_with("HTTP/1.1 204"), "{answer}");
    joel.assert_stored(&raw).await;
    server.abort();
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_part_from_anywhere_else_changes_nothing(db: PgPool) {
    let joel = Joel::new(&db).await;
    let raw = message(4 * C, 1);
    assert_eq!(goes_on(&joel.put(&raw, C, 2 * C).await), 0);
    assert!(joel.files().is_empty());
    assert_eq!(goes_on(&joel.put(&raw, 0, 2 * C).await), 2 * C);
    let before = fs::read(&joel.files()[0]).unwrap();
    for (from, to) in [
        (0, 4 * C - 1),
        (1, 4 * C),
        (C, 4 * C),
        (2 * C - 1, 4 * C),
        (2 * C + 1, 4 * C),
        (3 * C, 4 * C),
        (4 * C - 1, 4 * C),
    ] {
        let other = joel.put(&raw, from, to).await;
        assert_eq!(goes_on(&other), 2 * C, "from {from}");
    }
    assert!(fs::read(&joel.files()[0]).unwrap() == before);
    stored(&joel.put(&raw, 2 * C, raw.len()).await);
    joel.assert_stored(&raw).await;
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn another_total_drops_what_was_held(db: PgPool) {
    let joel = Joel::new(&db).await;
    let raw = message(4 * C, 1);
    let hash = hash(&raw);
    joel.put(&raw, 0, 2 * C).await;
    let wrong = raw[2 * C..3 * C].to_vec();
    let wrong = joel.ask("PUT", &hash, range(2 * C, 3 * C, 5 * C), Body::from(wrong));
    assert_eq!(goes_on(&wrong.await), 0);
    assert_eq!(joel.offset(&raw).await, Some(0));

    let wrong = raw[..2 * C].to_vec();
    let wrong = joel.ask("PUT", &hash, range(0, 2 * C, 5 * C), Body::from(wrong));
    assert_eq!(goes_on(&wrong.await), 2 * C);
    // From the start, it takes the other's place at once.
    assert_eq!(goes_on(&joel.put(&raw, 0, 3 * C).await), 3 * C);
    stored(&joel.put(&raw, 3 * C, raw.len()).await);
    joel.assert_stored(&raw).await;
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn bytes_that_dont_match_the_hash_are_dropped(db: PgPool) {
    let joel = Joel::new(&db).await;
    let raw = message(3 * C, 1);
    let mut wrong = raw.clone();
    wrong[10] ^= 1;
    let begun = Body::from(wrong[..2 * C].to_vec());
    let hash = hash(&raw);
    let begun = joel.ask("PUT", &hash, range(0, 2 * C, 3 * C), begun);
    assert_eq!(goes_on(&begun.await), 2 * C);
    let ended = joel.put(&raw, 2 * C, raw.len()).await;
    assert_eq!(ended.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(ended.problem(), "hash-mismatch");
    assert_eq!(joel.offset(&raw).await, Some(0));
    assert!(joel.files().is_empty());
    assert!(joel.stand_ins().blobs.objects().is_empty());

    stored(&joel.put(&raw, 0, raw.len()).await);
    joel.assert_stored(&raw).await;
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn one_that_stalls_neither_holds_up_nor_spoils_another(db: PgPool) {
    let joel = Joel::new(&db).await;
    let raw = message(4 * C, 1);
    let stalled = joel.begin(&raw, 0, raw.len());
    stalled.send(&raw[..C + 5]);
    joel.until_held(&raw, C).await;
    assert_eq!(goes_on(&joel.put(&raw, C, 3 * C).await), 3 * C);
    // It wakes, and hears where the other has got to.
    stalled.send(&raw[C + 5..2 * C]);
    assert_eq!(goes_on(&stalled.end().await), 3 * C);

    let stalled = joel.begin(&raw, 3 * C, raw.len());
    stalled.send(&raw[3 * C..4 * C - 1]);
    stored(&joel.put(&raw, 3 * C, raw.len()).await);
    // And this one, that there is nothing left to do.
    stalled.send(&raw[4 * C - 1..]);
    stored(&stalled.end().await);
    joel.assert_stored(&raw).await;
    stored(&joel.put(&raw, C, 2 * C).await);
    assert!(joel.files().is_empty());
}

impl Joel {
    /// Sends all of it with no `Content-Range`.
    async fn put_all(&self, hash: &str, raw: &[u8]) -> Response {
        self.ask("PUT", hash, None, Body::from(raw.to_vec())).await
    }

    async fn until_files(&self, count: usize) {
        for _ in 0..1000 {
            if self.files().len() == count {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("{} files, not {count}", self.files().len());
    }
}

/// An app from before parts always sends the whole, and takes a `202` for a bug.
#[sqlx::test(migrator = "MIGRATOR")]
async fn the_whole_message_is_taken_whatever_is_held(db: PgPool) {
    let joel = Joel::new(&db).await;
    for (seed, held, ranged) in [(1, C, true), (2, 2 * C, true), (3, C, false), (4, 0, false)] {
        let raw = message(3 * C, seed);
        // Even if what is held isn't what the message says.
        let begun = Body::from(vec![b'!'; held.max(1)]);
        let name = hash(&raw);
        let begun = joel.ask("PUT", &name, range(0, held.max(1), 3 * C), begun);
        assert_eq!(goes_on(&begun.await), held);
        let answer = match ranged {
            true => joel.put(&raw, 0, raw.len()).await,
            false => joel.put_all(&hash(&raw), &raw).await,
        };
        stored(&answer);
        joel.assert_stored(&raw).await;
        joel.until_files(0).await;
    }
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_whole_message_that_is_cut_or_wrong_leaves_what_is_held(db: PgPool) {
    let joel = Joel::new(&db).await;
    let raw = message(5 * C, 1);
    joel.put(&raw, 0, 2 * C).await;
    let whole = joel.begin(&raw, 0, raw.len());
    whole.send(&raw[..4 * C]);
    joel.until_files(2).await;
    assert_eq!(joel.offset(&raw).await, Some(2 * C));
    whole.cut().await;
    joel.until_files(1).await;
    assert_eq!(joel.offset(&raw).await, Some(2 * C));

    let mut wrong = raw.clone();
    wrong[10] ^= 1;
    // One of another length says nothing of what is held either.
    for wrong in [&wrong[..], &wrong[..3 * C]] {
        let answer = joel.put_all(&hash(&raw), wrong).await;
        assert_eq!(answer.problem(), "hash-mismatch");
        joel.until_files(1).await;
        assert_eq!(joel.offset(&raw).await, Some(2 * C));
    }
    stored(&joel.put(&raw, 2 * C, raw.len()).await);
    joel.assert_stored(&raw).await;
}

/// The first of two that begin together has the place that can be gone on with. Both finish.
#[sqlx::test(migrator = "MIGRATOR")]
async fn whole_messages_that_begin_at_once_all_finish(db: PgPool) {
    let joel = Joel::new(&db).await;
    let raw = message(3 * C, 1);
    let both = [
        joel.begin(&raw, 0, raw.len()),
        joel.begin(&raw, 0, raw.len()),
    ];
    for upload in &both {
        upload.send(&raw[..1]);
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
    for upload in &both {
        upload.send(&raw[1..C + 1]);
    }
    joel.until_files(2).await;
    for upload in both {
        upload.send(&raw[C + 1..]);
        stored(&upload.end().await);
    }
    joel.assert_stored(&raw).await;
    joel.until_files(0).await;
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_whole_message_must_say_its_length(db: PgPool) {
    let joel = Joel::new(&db).await;
    let body = Body::from_stream(futures_util::stream::iter([io::Result::Ok("no length")]));
    let answer = joel.ask("PUT", &hash(b"no length"), None, body).await;
    assert_eq!(answer.problem(), "bad-request");
}

/// Large messages take turns to be in memory, whether they are stored or read, and small ones
/// don't wait for them.
#[sqlx::test(migrator = "MIGRATOR")]
async fn large_messages_take_turns(db: PgPool) {
    let mut joel = Joel::new(&db).await;
    let raw = message(17 * C, 1);
    let mut state = joel.state();
    state.finishing = Finishing::new(1, 1, Duration::from_millis(300));
    joel.device.app = router(state.clone()).layer(MockConnectInfo(SocketAddr::from(CALLER)));

    let turn = state
        .finishing
        .turn(Uuid::now_v7(), MAX_RAW_BYTES as u64)
        .await
        .unwrap();
    let busy = joel.put(&raw, 0, raw.len()).await;
    assert_eq!(busy.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(busy.problem(), "unavailable");
    assert!(!busy.headers.contains_key("retry-after"));
    assert_eq!(joel.offset(&raw).await, Some(16 * C));
    let small = message(16 * C, 2);
    stored(&joel.put(&small, 0, small.len()).await);
    // What waits goes as soon as there is room.
    let (rest, ()) = tokio::join!(joel.put(&raw, 16 * C, raw.len()), async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        drop(turn);
    });
    stored(&rest);

    let turn = state
        .finishing
        .turn(Uuid::now_v7(), MAX_RAW_BYTES as u64)
        .await
        .unwrap();
    let id = Uuid::now_v7();
    let save = json!({ "type": "save_draft", "message_id": id, "base_raw": null,
                       "raw": hash(&raw) });
    let now = history(&db).await;
    let busy = joel.device.post(now, Uuid::now_v7(), save.clone()).await;
    assert_eq!(busy.problem(), "unavailable");
    drop(turn);
    assert_eq!(joel.device.act(save).await["status"], "applied");
}

#[tokio::test]
async fn one_user_waits_in_one_place() {
    let finishing = Finishing::new(2, 2, Duration::from_millis(300));
    let large = MAX_RAW_BYTES as u64;
    let (greedy, other) = (Uuid::now_v7(), Uuid::now_v7());
    let turn = finishing.turn(greedy, large).await.unwrap();
    let waiting = join_all((0..50).map(|_| finishing.turn(greedy, large)));
    let (waited, theirs) = tokio::join!(waiting, async {
        tokio::time::sleep(Duration::from_millis(50)).await;
        let asked = Instant::now();
        let turn = finishing.turn(other, large).await;
        turn.map(|_| asked.elapsed())
    });
    assert!(waited.iter().all(Result::is_err), "it had a second turn");
    assert!(theirs.unwrap() < Duration::from_millis(100));
    drop(turn);
    assert!(finishing.turn(greedy, large).await.is_ok());
}

/// Its message isn't read again, so it needs no turn, nor for the message to be there still.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_duplicate_is_answered_without_its_message(db: PgPool) {
    let mut joel = Joel::new(&db).await;
    let raw = message(17 * C, 1);
    let mut state = joel.state();
    state.finishing = Finishing::new(1, 1, Duration::from_millis(100));
    joel.device.app = router(state.clone()).layer(MockConnectInfo(SocketAddr::from(CALLER)));
    stored(&joel.put(&raw, 0, raw.len()).await);
    let id = Uuid::now_v7();
    let save = json!({ "type": "save_draft", "message_id": Uuid::now_v7(), "base_raw": null,
                       "raw": hash(&raw) });
    let first = joel.device.act_as(id, save.clone()).await;
    assert_eq!(first["status"], "applied");
    let user = joel.device.user;
    let _turn = state.finishing.turn(user, raw.len() as u64).await.unwrap();
    let again = joel.device.act_as(id, save.clone()).await;
    assert_eq!(again["status"], "duplicate", "{again}");
    assert_eq!(again["original"], first);
    // Another history is still refused first.
    let elsewhere = joel.device.post(Uuid::now_v7(), id, save).await;
    assert_eq!(elsewhere.problem(), "changes-expired");
}

/// Object storage that answers each put and read only once it is let.
struct Held {
    memory: Arc<Memory>,
    asked: Semaphore,
    let_go: Semaphore,
}

impl Held {
    async fn pass(&self) {
        self.asked.add_permits(1);
        self.let_go.acquire().await.unwrap().forget();
    }

    async fn asked(&self) {
        self.asked.acquire().await.unwrap().forget();
    }
}

impl Blobs for Held {
    fn size<'a>(&'a self, name: &'a str) -> BoxFuture<'a, Result<Option<u64>, BlobError>> {
        self.memory.size(name)
    }

    fn put<'a>(&'a self, name: &'a str, bytes: Bytes) -> BoxFuture<'a, Result<(), BlobError>> {
        Box::pin(async move {
            self.pass().await;
            self.memory.put(name, bytes).await
        })
    }

    fn read<'a>(
        &'a self,
        name: &'a str,
        range: Range<u64>,
    ) -> BoxFuture<'a, Result<Bytes, BlobError>> {
        Box::pin(async move {
            self.pass().await;
            self.memory.read(name, range).await
        })
    }

    fn list<'a>(
        &'a self,
        prefix: &'a str,
        limit: usize,
    ) -> BoxFuture<'a, Result<Vec<String>, BlobError>> {
        self.memory.list(prefix, limit)
    }

    fn delete<'a>(&'a self, name: &'a str) -> BoxFuture<'a, Result<(), BlobError>> {
        self.memory.delete(name)
    }

    fn delete_once<'a>(&'a self, name: &'a str) -> BoxFuture<'a, Result<(), BlobError>> {
        self.memory.delete_once(name)
    }
}

/// The turn lasts as long as the message is in memory, whoever has gone, and a server that stops
/// waits for the work.
#[sqlx::test(migrator = "MIGRATOR")]
async fn what_has_all_come_is_finished_though_the_device_has_gone(db: PgPool) {
    let mut joel = Joel::new(&db).await;
    let raw = message(17 * C, 1);
    let blobs = Arc::new(Held {
        memory: joel.stand_ins().blobs.clone(),
        asked: Semaphore::new(0),
        let_go: Semaphore::new(0),
    });
    let mut state = joel.state();
    state.storage.blobs = blobs.clone();
    state.finishing = Finishing::new(1, 1, Duration::from_millis(100));
    joel.device.app = router(state.clone()).layer(MockConnectInfo(SocketAddr::from(CALLER)));
    let is_taken = async || {
        let turn = state.finishing.turn(Uuid::now_v7(), raw.len() as u64);
        turn.await.is_err()
    };

    let upload = joel.begin(&raw, 0, raw.len());
    upload.send(&raw);
    drop(upload.pieces);
    blobs.asked().await;
    upload.answer.abort();
    assert!(upload.answer.await.is_err());
    assert!(is_taken().await, "its turn was given back as it was stored");
    blobs.let_go.add_permits(1);
    while is_taken().await {}
    joel.until_files(0).await;
    assert_eq!(joel.offset(&raw).await, None);

    let save = json!({ "type": "save_draft", "message_id": Uuid::now_v7(), "base_raw": null,
                       "raw": hash(&raw) });
    let device = joel.device.clone();
    let action = tokio::spawn(async move { device.act(save).await });
    blobs.asked().await;
    action.abort();
    assert!(action.await.unwrap_err().is_cancelled());
    assert!(is_taken().await, "its turn was given back as it was read");
    let finished = state.finishing.finished();
    tokio::pin!(finished);
    let early = tokio::time::timeout(Duration::from_millis(100), &mut finished).await;
    assert!(early.is_err(), "the server didn't wait");
    blobs.let_go.add_permits(1);
    finished.await;
    assert!(!is_taken().await);
}

/// As two Devices do, or one whose old connection the server still has, on an old server and a new
/// one at once.
#[sqlx::test(migrator = "MIGRATOR")]
async fn any_number_at_once_end_with_the_message(db: PgPool) {
    let joel = Joel::new(&db).await;
    let raw = message(9 * C + 1, 1);
    let path = joel.path(joel.device.mailbox, &hash(&raw));
    let servers = [joel.device.app.clone(), joel.another_server()];
    let uploads = (0..6).map(|n| {
        let (app, raw, path) = (&servers[n % 2], &raw, &path);
        let token = &joel.device.token;
        async move {
            let mut from = 0;
            for _ in 0..100 {
                let to = raw.len().min(from + (n + 1) * C);
                let body = Body::from(raw[from..to].to_vec());
                let range = range(from, to, raw.len());
                let answer = ask(app, token, "PUT", path, range, body).await;
                if answer.status == StatusCode::NO_CONTENT {
                    return;
                }
                from = goes_on(&answer);
            }
            panic!("an upload never ended");
        }
    });
    join_all(uploads).await;
    joel.assert_stored(&raw).await;
}

/// A server killed, or a disk that filled up, can leave a file that ends anywhere.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_chunk_only_partly_written_counts_for_nothing(db: PgPool) {
    let joel = Joel::new(&db).await;
    let raw = message(4 * C, 1);
    joel.put(&raw, 0, 2 * C).await;
    let path = joel.files().remove(0);
    let whole = fs::read(&path).unwrap();
    let one = whole.len() - (whole.len() - 9) / 2;
    for (len, held) in [
        (0, 0),
        (1, 0),
        (9, 0),
        (10, 0),
        (one - 1, 0),
        (one, C),
        (one + 1, C),
        (whole.len() - 1, C),
        (whole.len(), 2 * C),
    ] {
        fs::write(&path, &whole[..len]).unwrap();
        assert_eq!(joel.offset(&raw).await, Some(held), "{len} bytes");
        let next = joel.put(&raw, held, held + C).await;
        assert_eq!(goes_on(&next), held + C, "{len} bytes");
    }
    stored(&joel.put(&raw, 3 * C, raw.len()).await);
    joel.assert_stored(&raw).await;
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_file_that_was_altered_is_dropped_and_sent_again(db: PgPool) {
    let joel = Joel::new(&db).await;
    let raw = message(3 * C, 1);
    joel.put(&raw, 0, 2 * C).await;
    let path = joel.files().remove(0);
    let mut bytes = fs::read(&path).unwrap();
    bytes[C] ^= 1;
    fs::write(&path, bytes).unwrap();
    assert_eq!(goes_on(&joel.put(&raw, 2 * C, raw.len()).await), 0);
    stored(&joel.put(&raw, 0, raw.len()).await);
    joel.assert_stored(&raw).await;
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn the_hourly_clean_up_drops_what_no_byte_came_for_in_24_hours(db: PgPool) {
    let joel = Joel::new(&db).await;
    let (old, newer) = (message(3 * C, 1), message(3 * C, 2));
    joel.put(&old, 0, C).await;
    joel.time_passes(Duration::from_secs(60));
    joel.put(&newer, 0, C).await;
    joel.time_passes(DAY - Duration::from_secs(30));
    // Not one of ours, whatever it is doing there.
    let other = joel.folder.0.join("other");
    fs::write(&other, "").unwrap();
    let long_ago = SystemTime::now() - 2 * DAY;
    File::options()
        .write(true)
        .open(&other)
        .unwrap()
        .set_modified(long_ago)
        .unwrap();

    let hourly = tokio::spawn(cleanup::every_hour(joel.state()));
    joel.until_held(&old, 0).await;
    let beats = "SELECT count(*) FROM heartbeats WHERE name = 'clean-up'";
    while sqlx::query_scalar::<_, i64>(beats)
        .fetch_one(&db)
        .await
        .unwrap()
        == 0
    {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    hourly.abort();
    assert_eq!(joel.offset(&newer).await, Some(C));
    assert_eq!(joel.files().len(), 2);
    assert!(other.exists());
    stored(&joel.put(&old, 0, old.len()).await);
    stored(&joel.put(&newer, C, newer.len()).await);
}

/// The clean-up, or another upload that needs the room, takes it as its bytes still come.
#[sqlx::test(migrator = "MIGRATOR")]
async fn an_upload_whose_first_bytes_are_dropped_begins_again(db: PgPool) {
    let joel = Joel::new(&db).await;
    let raw = message(4 * C, 1);
    for ends_it in [false, true] {
        let from = if ends_it { 3 * C } else { C };
        joel.put(&raw, 0, from).await;
        let upload = joel.begin(&raw, from, raw.len());
        upload.send(&raw[from..from + 1]);
        joel.time_passes(DAY);
        assert_eq!(joel.state().partials.remove_old().unwrap(), 1);
        upload.send(&raw[from + 1..]);
        assert_eq!(goes_on(&upload.end().await), 0);
        assert!(joel.files().is_empty());
    }
    stored(&joel.put(&raw, 0, raw.len()).await);
    joel.assert_stored(&raw).await;
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_mailbox_has_so_many_and_drops_what_waited_longest(db: PgPool) {
    let limits = Limits {
        per_mailbox: 2,
        ..Limits::default()
    };
    let joel = Joel::with(&db, limits).await;
    let raws: Vec<_> = (0..4).map(|n| message(3 * C, n)).collect();
    joel.put(&raws[0], 0, C).await;
    joel.time_passes(Duration::from_secs(1));
    joel.put(&raws[1], 0, C).await;

    // All in use, so there is no room. What fits in one chunk needs none, nor do those begun.
    let full = joel.put(&raws[2], 0, 2 * C).await;
    assert_eq!(full.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(full.problem(), "unavailable");
    assert!(!full.headers.contains_key("retry-after"));
    stored(&joel.put(&message(C, 9), 0, C).await);
    assert_eq!(goes_on(&joel.put(&raws[1], C, 2 * C).await), 2 * C);

    joel.time_passes(IN_USE);
    assert_eq!(goes_on(&joel.put(&raws[2], 0, C).await), C);
    assert_eq!(joel.offset(&raws[0]).await, Some(0));
    assert_eq!(joel.offset(&raws[1]).await, Some(2 * C));
    assert_eq!(joel.files().len(), 2);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_server_has_so_many_and_drops_what_waited_longest(db: PgPool) {
    let limits = Limits {
        per_mailbox: 2,
        total: 3,
        ..Limits::default()
    };
    let mut joel = Joel::with(&db, limits).await;
    let raws: Vec<_> = (0..5).map(|n| message(3 * C, n)).collect();
    joel.put(&raws[0], 0, C).await;
    joel.time_passes(Duration::from_secs(1));
    joel.put(&raws[1], 0, C).await;
    let (first, workspace) = (joel.device.mailbox, joel.sender.workspace);
    let second = mailbox(&db, workspace).await;
    give_access(&db, workspace, second, joel.device.user).await;
    joel.device.mailbox = second;
    joel.put(&raws[2], 0, C).await;
    let full = joel.put(&raws[3], 0, C).await;
    assert_eq!(full.problem(), "unavailable");
    joel.time_passes(IN_USE);
    assert_eq!(goes_on(&joel.put(&raws[3], 0, C).await), C);
    assert_eq!(joel.files().len(), 3);
    joel.device.mailbox = first;
    assert_eq!(joel.offset(&raws[0]).await, Some(0));
    assert_eq!(joel.offset(&raws[1]).await, Some(C));
}

/// Someone could keep every place with a byte now and then, from as many Mailboxes as they like.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_workspace_with_the_most_makes_room_for_another(db: PgPool) {
    let limits = Limits {
        total: 4,
        ..Limits::default()
    };
    let mut joel = Joel::with(&db, limits).await;
    let mut raws = (0..).map(|n| message(2 * C, n));
    let mine = joel.device.mailbox;
    let other = workspace(&db, "Many Mailboxes").await;
    member(&db, other, joel.device.user).await;
    let mut theirs = Vec::new();
    for _ in 0..2 {
        joel.device.mailbox = mailbox(&db, other).await;
        give_access(&db, other, joel.device.mailbox, joel.device.user).await;
        for _ in 0..2 {
            let raw = raws.next().unwrap();
            assert_eq!(goes_on(&joel.put(&raw, 0, C).await), C);
            joel.time_passes(Duration::from_secs(1));
            theirs.push((joel.device.mailbox, raw));
        }
    }
    // Every place is in use. This Workspace has none, and then one.
    joel.device.mailbox = mine;
    for left in [3, 2] {
        assert_eq!(goes_on(&joel.put(&raws.next().unwrap(), 0, C).await), C);
        assert_eq!(joel.files().len(), 4);
        let mut held = Vec::new();
        for (mailbox, raw) in &theirs {
            joel.device.mailbox = *mailbox;
            held.push(joel.offset(raw).await.unwrap());
        }
        joel.device.mailbox = mine;
        // Those that waited longest went.
        let gone = theirs.len() - left;
        assert_eq!(held, [vec![0; gone], vec![C; left]].concat());
    }
    // Each has two now, so neither takes one from the other.
    for mailbox in [mine, theirs[0].0] {
        joel.device.mailbox = mailbox;
        let full = joel.put(&raws.next().unwrap(), 0, C).await;
        assert_eq!(full.problem(), "unavailable");
    }
    // One who has none has a place even then.
    let third = workspace(&db, "Another").await;
    member(&db, third, joel.device.user).await;
    joel.device.mailbox = mailbox(&db, third).await;
    give_access(&db, third, joel.device.mailbox, joel.device.user).await;
    assert_eq!(goes_on(&joel.put(&raws.next().unwrap(), 0, C).await), C);
    assert_eq!(joel.files().len(), 4);
}

/// Many made at once can't pass the limit together.
#[sqlx::test(migrator = "MIGRATOR")]
async fn uploads_begun_at_once_stay_within_the_limit(db: PgPool) {
    let joel = Joel::new(&db).await;
    let raws: Vec<_> = (0..20).map(|n| message(2 * C, n)).collect();
    let begun = join_all(raws.iter().map(|raw| joel.put(raw, 0, C))).await;
    let taken = begun.iter().filter(|a| a.status == StatusCode::ACCEPTED);
    assert_eq!(taken.count(), joel.limits.per_mailbox);
    assert_eq!(joel.files().len(), joel.limits.per_mailbox);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn endless_tiny_parts_take_up_nothing(db: PgPool) {
    let joel = Joel::new(&db).await;
    let raw = message(2 * C, 1);
    for from in 0..50 {
        assert_eq!(goes_on(&joel.put(&raw, from, from + 1).await), 0);
    }
    assert!(joel.files().is_empty());
    joel.put(&raw, 0, C).await;
    let len = fs::metadata(&joel.files()[0]).unwrap().len();
    for _ in 0..50 {
        assert_eq!(goes_on(&joel.put(&raw, C, C + 1).await), C);
    }
    assert_eq!(fs::metadata(&joel.files()[0]).unwrap().len(), len);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn an_unfinished_upload_is_its_mailboxs_alone_and_hidden(db: PgPool) {
    let mut joel = Joel::new(&db).await;
    let raw = message(3 * C, 1);
    joel.put(&raw, 0, 2 * C).await;
    let path = &joel.files()[0];
    let name = path.file_name().unwrap().to_str().unwrap();
    assert!(!name.contains(&hash(&raw)));
    let kept = fs::read(path).unwrap();
    assert!(!kept.windows(32).any(|bytes| bytes == &raw[..32]));
    let mode = |path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!((mode(path), mode(&joel.folder.0)), (0o600, 0o700));

    let workspace = joel.sender.workspace;
    let first = joel.device.mailbox;
    joel.device.mailbox = mailbox(&db, workspace).await;
    give_access(&db, workspace, joel.device.mailbox, joel.device.user).await;
    assert_eq!(joel.offset(&raw).await, Some(0));
    assert_eq!(goes_on(&joel.put(&raw, 2 * C, raw.len()).await), 0);
    stored(&joel.put(&raw, 0, raw.len()).await);
    // Nor does either hear that the other has it by now.
    joel.device.mailbox = first;
    assert_eq!(joel.offset(&raw).await, Some(2 * C));
}

async fn sql(db: &PgPool, sql: &'static str, id: Uuid) {
    let mut conn = setup(db).await;
    let done = sqlx::query(sql).bind(id).execute(&mut conn);
    done.await.unwrap();
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn an_upload_to_a_mailbox_lost_meanwhile_is_not_stored(db: PgPool) {
    let joel = Joel::new(&db).await;
    let raw = message(3 * C, 1);
    let upload = joel.begin(&raw, 0, raw.len());
    upload.send(&raw[..C]);
    joel.until_held(&raw, C).await;
    let lose = "DELETE FROM mailbox_access WHERE mailbox_id = $1";
    sql(&db, lose, joel.device.mailbox).await;
    upload.send(&raw[C..]);
    assert_eq!(upload.end().await.problem(), "not-found");
    let asked = joel.ask("HEAD", &hash(&raw), None, Body::empty()).await;
    assert_eq!(asked.status, StatusCode::NOT_FOUND);
    assert!(!asked.headers.contains_key("upload-offset"));
    assert!(joel.stand_ins().blobs.objects().is_empty());
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn an_upload_to_a_workspace_deleted_meanwhile_is_not_stored(db: PgPool) {
    let joel = Joel::new(&db).await;
    let raw = message(3 * C, 1);
    let upload = joel.begin(&raw, 0, raw.len());
    upload.send(&raw[..C]);
    joel.until_held(&raw, C).await;
    for delete in [
        "DELETE FROM workspace_keys WHERE workspace_id = $1",
        "DELETE FROM addresses WHERE workspace_id = $1",
        "DELETE FROM mailboxes WHERE workspace_id = $1",
        "DELETE FROM domains WHERE workspace_id = $1",
        "DELETE FROM workspace_members WHERE workspace_id = $1",
        "DELETE FROM workspaces WHERE id = $1",
    ] {
        sql(&db, delete, joel.sender.workspace).await;
    }
    upload.send(&raw[C..]);
    assert_eq!(upload.end().await.problem(), "not-found");
    assert!(joel.stand_ins().blobs.objects().is_empty());
}

/// What was kept can't be read without the key it was kept under, so it counts for nothing.
#[sqlx::test(migrator = "MIGRATOR")]
async fn an_upload_kept_under_a_key_that_has_gone_begins_again(db: PgPool) {
    let joel = Joel::new(&db).await;
    let raw = message(3 * C, 1);
    joel.put(&raw, 0, 2 * C).await;
    let delete = "DELETE FROM workspace_keys WHERE workspace_id = $1";
    sql(&db, delete, joel.sender.workspace).await;
    assert_eq!(joel.offset(&raw).await, Some(0));
    assert_eq!(goes_on(&joel.put(&raw, 2 * C, raw.len()).await), 0);
    stored(&joel.put(&raw, 0, raw.len()).await);
    joel.assert_stored(&raw).await;
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn an_upload_that_cant_be_stored_is_kept_to_be_ended_again(db: PgPool) {
    let joel = Joel::new(&db).await;
    let raw = message(3 * C, 1);
    joel.stand_ins().blobs.refuse_puts(true);
    let failed = joel.put(&raw, 0, raw.len()).await;
    assert_eq!(failed.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(joel.offset(&raw).await, Some(2 * C));
    joel.stand_ins().blobs.refuse_puts(false);
    stored(&joel.put(&raw, 2 * C, raw.len()).await);
    joel.assert_stored(&raw).await;
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_disk_that_takes_nothing_loses_nothing_and_holds_up_no_small_one(db: PgPool) {
    let joel = Joel::new(&db).await;
    let raw = message(3 * C, 1);
    let mode = |mode| fs::set_permissions(&joel.folder.0, Permissions::from_mode(mode)).unwrap();
    mode(0o500);
    let failed = joel.put(&raw, 0, raw.len()).await;
    assert_eq!(failed.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(joel.offset(&raw).await, Some(0));
    stored(&joel.put(&message(100, 2), 0, 100).await);
    mode(0o700);
    stored(&joel.put(&raw, 0, raw.len()).await);
    joel.assert_stored(&raw).await;
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_server_that_stops_ends_the_uploads_under_way(db: PgPool) {
    let mut joel = Joel::new(&db).await;
    let raw = message(4 * C, 1);
    let upload = joel.begin(&raw, 0, raw.len());
    upload.send(&raw[..2 * C + 1]);
    joel.until_held(&raw, 2 * C).await;
    joel.stop.send(true).unwrap();
    let answer = tokio::time::timeout(Duration::from_secs(5), upload.answer).await;
    assert_eq!(goes_on(&answer.unwrap().unwrap()), 2 * C);
    joel.restart();
    stored(&joel.put(&raw, 2 * C, raw.len()).await);
    joel.assert_stored(&raw).await;
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn an_upload_that_goes_quiet_is_ended(db: PgPool) {
    let joel = Joel::new(&db).await;
    let raw = message(3 * C, 1);
    let mut upload = joel.begin(&raw, 0, raw.len());
    upload.send(&raw[..C]);
    joel.until_held(&raw, C).await;
    tokio::time::pause();
    tokio::time::advance(STALLED - Duration::from_secs(1)).await;
    tokio::time::resume();
    let early = tokio::time::timeout(Duration::from_millis(100), &mut upload.answer).await;
    assert!(early.is_err(), "ended too soon");
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(2)).await;
    tokio::time::resume();
    assert_eq!(goes_on(&upload.answer.await.unwrap()), C);
}

/// A body that isn't as long as its range is a bug in the app. What came before that is kept.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_body_that_isnt_its_range_is_refused(db: PgPool) {
    let joel = Joel::new(&db).await;
    for (seed, sent) in [(1, 2 * C - 1), (2, 2 * C + 1)] {
        let raw = message(3 * C, seed);
        // The body's length says so before any of it is read, if it has one.
        let body = Body::from(raw[..sent].to_vec());
        let hash = hash(&raw);
        let said = joel.ask("PUT", &hash, range(0, 2 * C, 3 * C), body);
        assert_eq!(said.await.problem(), "bad-request");
        assert_eq!(joel.offset(&raw).await, Some(0));

        let upload = joel.begin(&raw, 0, 2 * C);
        for piece in raw[..sent].chunks(C / 2) {
            upload.send(piece);
        }
        assert_eq!(upload.end().await.problem(), "bad-request");
        let from = joel.offset(&raw).await.unwrap();
        assert_eq!(from, sent / C * C);
        stored(&joel.put(&raw, from, raw.len()).await);
        joel.assert_stored(&raw).await;
    }
}

/// The largest message there may be, with files in it, from its upload in parts to its delivery.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_draft_with_large_files_is_saved_read_and_sent(db: PgPool) {
    let joel = Joel::new(&db).await;
    let small = b"%PDF-1.4 agenda".to_vec();
    let head = "From: Joel <joel@example.com>\r\nTo: ada@example.org\r\nSubject: Files\r\n\
                Message-ID: <files@example.com>\r\nDate: Mon, 28 Dec 2026 10:00:00 +0000\r\n\
                MIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=\"b\"\r\n\r\n\
                --b\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nSee attached.\r\n\
                --b\r\nContent-Type: application/pdf\r\nContent-Transfer-Encoding: base64\r\n\
                Content-Disposition: attachment; filename*=utf-8''r%C3%A9sum%C3%A9.pdf\r\n\r\n\
                JVBERi0xLjQgYWdlbmRh\r\n\
                --b\r\nContent-Type: image/png\r\nContent-Transfer-Encoding: base64\r\n\
                Content-Disposition: attachment; filename=\"big.png\"\r\n\r\n";
    let tail = "--b--\r\n";
    let line = format!("{}\r\n", "QUJD".repeat(19));
    let room = MAX_RAW_BYTES - head.len() - tail.len();
    let mut raw = head.as_bytes().to_vec();
    raw.extend(line.as_bytes().repeat(room / line.len()));
    raw.extend(tail.as_bytes());
    let spare = MAX_RAW_BYTES - raw.len();
    raw.extend(vec![b'x'; spare]);
    assert_eq!(raw.len(), MAX_RAW_BYTES);
    let big = b"ABC".repeat(19 * (room / line.len()));

    let mut from = 0;
    let piece = 1024 * 1024;
    while from + piece < raw.len() {
        from = goes_on(&joel.put(&raw, from, from + piece).await);
    }
    stored(&joel.put(&raw, from, raw.len()).await);
    assert!(joel.files().is_empty());

    let id = Uuid::now_v7();
    let save = json!({ "type": "save_draft", "message_id": id, "base_raw": null,
                       "raw": hash(&raw) });
    let saved = joel.device.act(save).await;
    assert_eq!(saved["status"], "applied", "{saved}");
    let draft = joel.device.message(id).await;
    let files = draft["attachments"].as_array().unwrap();
    assert_eq!(files.len(), 2, "{draft}");
    for (file, name, kind, bytes) in [
        (&files[0], "résumé.pdf", "application/pdf", &small),
        (&files[1], "big.png", "image/png", &big),
    ] {
        assert_eq!(
            (&file["filename"], &file["type"]),
            (&json!(name), &json!(kind))
        );
        let part = file["part"].as_str().unwrap();
        let path = format!(
            "{}/parts/{part}",
            joel.path(joel.device.mailbox, &hash(&raw))
        );
        let asked = request("GET", &path)
            .header("authorization", format!("Bearer {}", joel.device.token))
            .body(Body::empty())
            .unwrap();
        let answer = tower::ServiceExt::oneshot(joel.device.app.clone(), asked).await;
        let answer = answer.unwrap();
        assert_eq!(answer.status(), StatusCode::OK);
        assert_eq!(answer.headers()["content-type"], kind);
        let mut body = answer.into_body().into_data_stream();
        let mut got = Vec::new();
        while let Some(bytes) = body.next().await {
            got.extend(bytes.unwrap());
        }
        assert!(&got == bytes, "{name} isn't as it was sent");
    }
    let sent = joel.device.send(id, &raw).await;
    assert_eq!(sent["status"], "applied", "{sent}");
    let sent = joel.device.message(id).await;
    assert_eq!(sent["attachments"], draft["attachments"]);
}

/// An Action never goes by what is only partly there.
#[sqlx::test(migrator = "MIGRATOR")]
async fn an_action_that_names_an_unfinished_upload_is_rejected(db: PgPool) {
    let joel = Joel::new(&db).await;
    let raw = message(3 * C, 1);
    joel.put(&raw, 0, 2 * C).await;
    let save = json!({ "type": "save_draft", "message_id": Uuid::now_v7(), "base_raw": null,
                       "raw": hash(&raw) });
    let saved = joel.device.act(save).await;
    assert_eq!(rejected(&saved), "raw-not-uploaded");
    assert_eq!(joel.offset(&raw).await, Some(2 * C));
}
