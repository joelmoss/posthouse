//! The engine against the real server: mail delivered to a local Address
//! reaches the engine's store through a Nudge on the live connection.
//!
//! The server runs in-process on a loopback port, against the local
//! Postgres, as the server's own tests run it (crates/server/tests/common).

use std::collections::{BTreeSet, HashMap, HashSet};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::to_bytes;
use axum::extract::{Request, State};
use axum::http::{Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use posthouse_engine::auth::{Auth, KeptStore};
use posthouse_engine::engine::{
    AttachmentId, Engine, EngineConfig, EngineError, Observer, SignedOutReason, SyncStatus,
    TokenSaveError, TokenStore,
};
use posthouse_engine::log::{LogLevel, Logger};
use posthouse_engine::store::{
    AttachedFile, DraftContent, DraftPlace, DropReason, FileRefusal, FileSource, LabelChange,
    OpenDraft, ReplyTo, SendRefusal, Store, Unwanted, View,
};
use posthouse_engine::sync::AppVersion;
use posthouse_protocol::{
    Change, Flag, LabelRole, MAX_RAW_BYTES, Message, NewDevice, Platform, TokenPair, label_name_key,
};
use posthouse_server::auth::password;
use posthouse_server::db::MIGRATOR;
use posthouse_server::deliver::{self, Edge};
use posthouse_server::delivery_report::Reports;
use posthouse_server::dkim::{self, Dkim};
use posthouse_server::http::router;
use posthouse_server::ingest::{Ingest, Outcome};
use posthouse_server::jobs::{self, Kinds, Ran};
use posthouse_server::live::{self, Live};
use posthouse_server::lmtp::Lmtp;
use posthouse_server::master_key::MasterKey;
use posthouse_server::outbound::Outbound;
use posthouse_server::rspamd::Rspamd;
use posthouse_server::sending;
use posthouse_server::state::{AppState, Settings};
use posthouse_server::storage::Storage;
use posthouse_server::storage::blobs::Memory;
use sqlx::postgres::PgPoolOptions;
use sqlx::{Connection, PgConnection, PgPool};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, Semaphore, SemaphorePermit, watch};
use uuid::Uuid;

const SIGN_IN_ADDRESS: &str = "joel@example.net";
const PASSWORD: &str = "correct horse battery staple";
const ADDRESS: &str = "joel@example.com";

/// How often the server pings: far more often than the real 30 seconds, so
/// an engine that didn't answer pings would lose its connection during the
/// test. The server drops a socket after three pings unanswered, so a
/// second leaves room for a busy machine.
const PING: Duration = Duration::from_secs(1);

/// How long the test waits for something that should happen. Unoptimised, a message at the 25 MB
/// limit takes over 10 seconds to upload, and longer on a busy machine.
const PATIENCE: Duration = Duration::from_secs(60);

/// How many servers run at once. Each has up to [`CONNECTIONS`] to Postgres, which takes 100.
static SERVERS: Semaphore = Semaphore::const_new(4);
const CONNECTIONS: u32 = 5;

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_message_sent_to_a_local_address_reaches_the_store_through_a_nudge(db: PgPool) {
    let mailbox = mailbox_at(&db, ADDRESS).await;
    let server = serve(&db).await;
    let app = app();
    let auth = Auth::new(&server.url, app.clone()).unwrap();
    let tokens = auth
        .sign_in_password(SIGN_IN_ADDRESS.into(), PASSWORD.into(), device())
        .await
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let recorder = Arc::new(Recorder::default());
    let config = EngineConfig {
        data_dir: dir.path().join("engine"),
        server_url: server.url.clone(),
        app,
        signed_in: None,
    };
    let engine = Engine::open(
        config,
        tokens,
        recorder.clone(),
        recorder.clone(),
        recorder.clone(),
    )
    .unwrap();
    engine.start();
    recorder.wait_for(|| recorder.idle()).await;
    let store = engine.store().unwrap();

    // The first arrives through a Nudge, or through the catch-up as the live
    // connection opens. Either way, the connection is open once it is in.
    server.deliver("Lunch on Friday?").await;
    recorder
        .wait_for(|| subjects(&store, mailbox).contains(&"Lunch on Friday?".to_owned()))
        .await;
    // The loop is woken, not polled, and the connection is open, so only a
    // Nudge can bring the second.
    server.deliver("Dinner on Saturday?").await;
    recorder
        .wait_for(|| subjects(&store, mailbox).contains(&"Dinner on Saturday?".to_owned()))
        .await;
    // Five of the server's pings. Unanswered, the server would drop the
    // connection after three, and the engine would warn.
    tokio::time::sleep(PING * 5).await;

    engine.stop().await;
    let warnings = recorder.warnings.lock().unwrap().clone();
    assert!(warnings.is_empty(), "{warnings:#?}");
}

/// The User's second Workspace is made while the app runs, and its Mailbox is taken away again.
/// Nothing done in one Mailbox reaches the other, though both have the same message.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_second_workspaces_mailbox_comes_and_goes_beside_the_first(db: PgPool) {
    const OFFICE: &str = "joel@office.example";
    let home = mailbox_at(&db, ADDRESS).await;
    let server = serve(&db).await;
    let dir = tempfile::tempdir().unwrap();
    let (engine, recorder) = signed_in_at(&server.url, dir.path().join("mac")).await;
    let store = engine.store().unwrap();
    let conn = &mut setup(&db).await;
    let user: Uuid = sqlx::query_scalar("SELECT id FROM users")
        .fetch_one(&mut *conn)
        .await
        .unwrap();

    // Only a Nudge can tell the engine, as nothing asks it to sync.
    let office = mailbox_for(conn, user, "Office", OFFICE).await;
    let listed = || -> Vec<(Uuid, Option<String>)> {
        let mailboxes = store.mailboxes().unwrap().into_iter();
        mailboxes.map(|m| (m.id, m.primary_address)).collect()
    };
    let both = [
        (home, Some(ADDRESS.to_owned())),
        (office, Some(OFFICE.to_owned())),
    ];
    recorder.wait_for(|| listed() == both).await;

    server
        .deliver_to(&[ADDRESS, OFFICE], "To us both", None)
        .await;
    for mailbox in [home, office] {
        recorder
            .wait_for(|| subjects(&store, mailbox) == ["To us both"])
            .await;
    }
    let label = |mailbox, role| {
        let labels = store.labels(mailbox).unwrap().into_iter();
        labels
            .into_iter()
            .find(|l| l.role == Some(role))
            .unwrap()
            .id
    };
    let messages = |mailbox, role| -> Vec<Message> {
        let view = View {
            mailbox_id: mailbox,
            label_id: label(mailbox, role),
        };
        let rows = store.rows(view, 0, 10).unwrap().into_iter();
        rows.flat_map(|row| store.thread(mailbox, row.thread_id).unwrap())
            .collect()
    };

    let mine = messages(office, LabelRole::Inbox).remove(0).id;
    let delete = LabelChange {
        message_ids: vec![mine],
        add: vec![label(office, LabelRole::Trash)],
        remove: vec![],
    };
    engine
        .change_labels(office, vec![delete], None)
        .await
        .unwrap();
    // Each draft is from its own Mailbox.
    for (mailbox, text) in [(home, "from home"), (office, "from the office")] {
        let draft = Uuid::now_v7();
        engine
            .write_draft(mailbox, draft, letter(text))
            .await
            .unwrap();
        engine.save_draft(mailbox, draft).await.unwrap();
    }
    recorder
        .wait_for(|| recorder.idle() && store.mailboxes_waiting().unwrap().is_empty())
        .await;
    assert_eq!(subjects(&store, home), ["To us both"]);
    assert_eq!(messages(home, LabelRole::Trash), []);
    assert_eq!(messages(office, LabelRole::Trash)[0].id, mine);
    for (mailbox, address) in [(home, ADDRESS), (office, OFFICE)] {
        let drafts = messages(mailbox, LabelRole::Drafts);
        let from: Vec<&str> = drafts.iter().map(|m| m.from[0].address.as_str()).collect();
        assert_eq!(from, [address]);
    }

    sqlx::query("DELETE FROM mailbox_access WHERE mailbox_id = $1")
        .bind(office)
        .execute(&mut *conn)
        .await
        .unwrap();
    recorder.wait_for(|| listed() == both[..1]).await;
    assert_eq!(subjects(&store, home), ["To us both"]);
    server.deliver("Still here").await;
    recorder
        .wait_for(|| subjects(&store, home).contains(&"Still here".to_owned()))
        .await;

    engine.stop().await;
    let warnings = recorder.warnings.lock().unwrap().clone();
    assert!(warnings.is_empty(), "{warnings:#?}");
}

/// A restore from a backup made before the Device signed in: the engine keeps
/// its store, and the same User's next sign-in opens it and resyncs.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_restore_that_lost_the_tokens_keeps_the_store_for_the_next_sign_in(db: PgPool) {
    let mailbox = mailbox_at(&db, ADDRESS).await;
    let server = serve(&db).await;
    let auth = Auth::new(&server.url, app()).unwrap();
    let sign_in = || auth.sign_in_password(SIGN_IN_ADDRESS.into(), PASSWORD.into(), device());
    let dir = tempfile::tempdir().unwrap();
    let data_dir = dir.path().join("engine");
    let open = |tokens, signed_in| {
        let recorder = Arc::new(Recorder::default());
        let config = EngineConfig {
            data_dir: data_dir.clone(),
            server_url: server.url.clone(),
            app: app(),
            signed_in,
        };
        let (saves, observes, logs) = (recorder.clone(), recorder.clone(), recorder.clone());
        let engine = Engine::open(config, tokens, saves, observes, logs).unwrap();
        (engine, recorder)
    };
    server.deliver("Lunch on Friday?").await;
    let (engine, recorder) = open(sign_in().await.unwrap(), None);
    engine.start();
    recorder.wait_for(|| recorder.idle()).await;

    // What the restored database lacks: the Device, and its history.
    let conn = &mut setup(&db).await;
    // At once, as a restore is: losing the Device closes its live connection, and a refresh before
    // the new History would be told the Device was revoked.
    let mut restore = conn.begin().await.unwrap();
    for change in [
        "DELETE FROM devices",
        "UPDATE histories SET timeline = timeline - 1",
    ] {
        sqlx::query(change).execute(&mut *restore).await.unwrap();
    }
    restore.commit().await.unwrap();
    engine.sync_now();
    let told = || {
        let warnings = recorder.warnings.lock().unwrap();
        warnings.contains(&"signed out: SignInAgain".to_owned())
    };
    recorder.wait_for(told).await;

    let tokens = sign_in().await.unwrap();
    let kept = auth.kept_store(&data_dir, &tokens).await;
    let Ok(KeptStore::Usable { signed_in }) = kept else {
        panic!("{kept:?}")
    };
    let (again, recorder) = open(tokens, Some(signed_in));
    let store = again.store().unwrap();
    assert_eq!(subjects(&store, mailbox), ["Lunch on Friday?"]);
    let before = store.synced_history(mailbox).unwrap();
    again.start();
    recorder.wait_for(|| recorder.idle()).await;
    assert_ne!(store.synced_history(mailbox).unwrap(), before);
    assert_eq!(subjects(&store, mailbox), ["Lunch on Friday?"]);
    again.stop().await;
}

/// Each Device changes the Message, and hears of the other's change through a Nudge.
#[sqlx::test(migrator = "MIGRATOR")]
async fn what_two_devices_do_to_a_message_reaches_both(db: PgPool) {
    let mailbox = mailbox_at(&db, ADDRESS).await;
    let server = serve(&db).await;
    let auth = Auth::new(&server.url, app()).unwrap();
    server.deliver("Lunch on Friday?").await;
    let dir = tempfile::tempdir().unwrap();
    let mut devices = Vec::new();
    for name in ["mac", "phone"] {
        let tokens = auth
            .sign_in_password(SIGN_IN_ADDRESS.into(), PASSWORD.into(), device())
            .await
            .unwrap();
        let recorder = Arc::new(Recorder::default());
        let config = EngineConfig {
            data_dir: dir.path().join(name),
            server_url: server.url.clone(),
            app: app(),
            signed_in: None,
        };
        let (saves, observes, logs) = (recorder.clone(), recorder.clone(), recorder.clone());
        let engine = Engine::open(config, tokens, saves, observes, logs).unwrap();
        engine.start();
        recorder.wait_for(|| recorder.idle()).await;
        devices.push((engine, recorder));
    }
    let message: Uuid = sqlx::query_scalar("SELECT id FROM messages")
        .fetch_one(&db)
        .await
        .unwrap();
    let thread: Uuid = sqlx::query_scalar("SELECT thread_id FROM messages")
        .fetch_one(&db)
        .await
        .unwrap();

    for ((engine, _), flag) in devices.iter().zip([Flag::Starred, Flag::Read]) {
        let changed = engine
            .set_flag(mailbox, vec![message], flag, true, None)
            .await;
        assert_eq!(changed.unwrap().message_ids, [message]);
    }

    for (engine, recorder) in &devices {
        let store = engine.store().unwrap();
        let settled = || {
            let shown = store.thread(mailbox, thread).unwrap().remove(0).flags;
            shown == [Flag::Read, Flag::Starred] && store.mailboxes_waiting().unwrap().is_empty()
        };
        recorder.wait_for(settled).await;
    }

    // One deletes it for good, and writes a draft that it empties. The other ends with neither, nor
    // with the body it had.
    let [(mac, heard), (phone, _)] = &devices[..] else {
        unreachable!("two were made")
    };
    phone.body(mailbox, message, false).await.unwrap();
    let bodies = dir.path().join("phone/bodies");
    let kept = || std::fs::read_dir(&bodies).unwrap().count();
    assert_eq!(kept(), 1);
    let store = mac.store().unwrap();
    let labels = store.labels(mailbox).unwrap();
    let trash = labels.iter().find(|l| l.role == Some(LabelRole::Trash));
    let delete = LabelChange {
        message_ids: vec![message],
        add: vec![trash.unwrap().id],
        remove: vec![],
    };
    let moved = mac.change_labels(mailbox, vec![delete], None).await;
    assert_eq!(moved.unwrap().changes.len(), 1);
    let mail = Unwanted {
        message_id: message,
        draft: None,
    };
    let deleted = mac.delete_forever(mailbox, vec![mail], vec![]).await;
    assert_eq!(deleted.unwrap(), [message]);
    let is_settled = || store.mailboxes_waiting().unwrap().is_empty();
    let draft = Uuid::new_v4();
    let content = DraftContent {
        text: "never mind".into(),
        ..DraftContent::default()
    };
    mac.write_draft(mailbox, draft, content).await.unwrap();
    mac.save_draft(mailbox, draft).await.unwrap();
    heard.wait_for(is_settled).await;
    mac.delete_emptied_draft(mailbox, draft).await.unwrap();
    heard.wait_for(is_settled).await;
    let phone_store = phone.store().unwrap();
    let is_gone = || phone_store.thread_of(mailbox, message).unwrap().is_none() && kept() == 0;
    // A body of the draft's that comes late goes too, and the app isn't told of that.
    tokio::time::timeout(PATIENCE, async {
        while !is_gone() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the phone kept something of what was deleted");
    let counts: (i64, i64) =
        sqlx::query_as("SELECT (SELECT count(*) FROM messages), (SELECT count(*) FROM uploads)")
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(
        counts,
        (0, 2),
        "the clean-up job hears of both raw messages"
    );
    for (engine, recorder) in &devices {
        engine.stop().await;
        assert!(recorder.warnings.lock().unwrap().is_empty());
    }
}

/// One Device writes a draft, and the other opens it, Bcc and all, and saves it over. The first
/// then saves what it had meanwhile, and both are kept.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_draft_is_written_on_one_device_and_opened_on_another(db: PgPool) {
    let mailbox = mailbox_at(&db, ADDRESS).await;
    let server = serve(&db).await;
    let auth = Auth::new(&server.url, app()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let mut devices = Vec::new();
    for name in ["mac", "other mac"] {
        let tokens = auth
            .sign_in_password(SIGN_IN_ADDRESS.into(), PASSWORD.into(), device())
            .await
            .unwrap();
        let recorder = Arc::new(Recorder::default());
        let config = EngineConfig {
            data_dir: dir.path().join(name),
            server_url: server.url.clone(),
            app: app(),
            signed_in: None,
        };
        let (saves, observes, logs) = (recorder.clone(), recorder.clone(), recorder.clone());
        let engine = Engine::open(config, tokens, saves, observes, logs).unwrap();
        engine.start();
        recorder.wait_for(|| recorder.idle()).await;
        devices.push((engine, recorder));
    }
    let [(mac, heard), (other, other_heard)] = &devices[..] else {
        unreachable!("two were made")
    };
    let (store, other_store) = (mac.store().unwrap(), other.store().unwrap());
    let content = |text: &str| DraftContent {
        to: "Zoë <zoe@example.org>, somebody".into(),
        bcc: "secret@example.org".into(),
        subject: "昼食".into(),
        text: text.into(),
        ..DraftContent::default()
    };
    let snippets = |store: &Store| {
        let labels = store.labels(mailbox).unwrap();
        let drafts = labels.iter().find(|l| l.role == Some(LabelRole::Drafts));
        let view = View {
            mailbox_id: mailbox,
            label_id: drafts.unwrap().id,
        };
        let rows = store.rows(view, 0, 10).unwrap().into_iter();
        rows.map(|row| row.snippet).collect::<BTreeSet<_>>()
    };
    let settled = |store: &Store, texts: &[&str]| {
        let texts = texts.iter().map(|text| (*text).to_owned()).collect();
        store.mailboxes_waiting().unwrap().is_empty() && snippets(store) == texts
    };

    let draft = Uuid::new_v4();
    mac.write_draft(mailbox, draft, content("まだ途中"))
        .await
        .unwrap();
    mac.save_draft(mailbox, draft).await.unwrap();
    heard.wait_for(|| settled(&store, &["まだ途中"])).await;
    other_heard
        .wait_for(|| settled(&other_store, &["まだ途中"]))
        .await;
    let state = store.draft_state(mailbox, draft).unwrap().unwrap();
    assert_eq!(state.place, DraftPlace::Server);
    let there = other.open_draft(mailbox, state.message_id).await.unwrap();
    assert_eq!(there.content, content("まだ途中"));

    mac.write_draft(mailbox, draft, content("mine"))
        .await
        .unwrap();
    other
        .write_draft(mailbox, there.id, content("theirs"))
        .await
        .unwrap();
    other.save_draft(mailbox, there.id).await.unwrap();
    heard.wait_for(|| settled(&store, &["theirs"])).await;
    mac.save_draft(mailbox, draft).await.unwrap();
    for (engine, recorder) in &devices {
        let store = engine.store().unwrap();
        recorder
            .wait_for(|| settled(&store, &["mine", "theirs"]))
            .await;
    }
    mac.stop().await;
    other.stop().await;
    for (_, recorder) in &devices {
        assert!(recorder.warnings.lock().unwrap().is_empty());
    }
}

/// One Device marks a reply as Junk, then the other takes it out again.
#[sqlx::test(migrator = "MIGRATOR")]
async fn junk_changes_threads_on_both_devices(db: PgPool) {
    let mailbox = mailbox_at(&db, ADDRESS).await;
    let server = serve(&db).await;
    let auth = Auth::new(&server.url, app()).unwrap();
    server.deliver("Lunch on Friday?").await;
    let (first, thread, message_id): (Uuid, Uuid, String) =
        sqlx::query_as("SELECT id, thread_id, message_id_header FROM messages")
            .fetch_one(&db)
            .await
            .unwrap();
    server
        .deliver_reply("Re: Lunch on Friday?", Some(&message_id))
        .await;
    let reply: Uuid = sqlx::query_scalar("SELECT id FROM messages WHERE id <> $1")
        .bind(first)
        .fetch_one(&db)
        .await
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let mut devices = Vec::new();
    for name in ["mac", "phone"] {
        let tokens = auth
            .sign_in_password(SIGN_IN_ADDRESS.into(), PASSWORD.into(), device())
            .await
            .unwrap();
        let recorder = Arc::new(Recorder::default());
        let config = EngineConfig {
            data_dir: dir.path().join(name),
            server_url: server.url.clone(),
            app: app(),
            signed_in: None,
        };
        let (saves, observes, logs) = (recorder.clone(), recorder.clone(), recorder.clone());
        let engine = Engine::open(config, tokens, saves, observes, logs).unwrap();
        engine.start();
        recorder.wait_for(|| recorder.idle()).await;
        devices.push((engine, recorder));
    }
    let labels = devices[0].0.store().unwrap().labels(mailbox).unwrap();
    let label = |role| labels.iter().find(|l| l.role == Some(role)).unwrap().id;
    let (inbox, junk) = (label(LabelRole::Inbox), label(LabelRole::Junk));
    // The Threads each View lists, with their Messages.
    let listed = |store: &Store, label_id| {
        let view = View {
            mailbox_id: mailbox,
            label_id,
        };
        let messages = |thread| {
            let thread = store.thread(mailbox, thread).unwrap();
            thread.into_iter().map(|m| m.id).collect::<Vec<_>>()
        };
        let rows = store.rows(view, 0, 10).unwrap().into_iter();
        rows.map(|row| (row.thread_id, messages(row.thread_id)))
            .collect::<Vec<_>>()
    };
    let settled = |store: &Store| store.mailboxes_waiting().unwrap().is_empty();

    let change = LabelChange {
        message_ids: vec![reply],
        add: vec![junk],
        remove: vec![inbox],
    };
    let marked = devices[0]
        .0
        .change_labels(mailbox, vec![change], None)
        .await;
    assert_eq!(marked.unwrap().changes.len(), 1);
    let mut own = Vec::new();
    for (engine, recorder) in &devices {
        let store = engine.store().unwrap();
        recorder
            .wait_for(|| settled(&store) && listed(&store, inbox) == [(thread, vec![first])])
            .await;
        let junk = listed(&store, junk);
        assert_eq!(junk.len(), 1);
        assert_ne!(junk[0].0, thread);
        assert_eq!(junk[0].1, [reply]);
        own.push(junk[0].0);
    }
    assert_eq!(own[0], own[1]);

    let change = LabelChange {
        message_ids: vec![reply],
        add: vec![inbox],
        remove: vec![junk],
    };
    let marked = devices[1]
        .0
        .change_labels(mailbox, vec![change], None)
        .await;
    assert_eq!(marked.unwrap().changes.len(), 1);
    for (engine, recorder) in &devices {
        let store = engine.store().unwrap();
        recorder
            .wait_for(|| settled(&store) && listed(&store, inbox) == [(thread, vec![first, reply])])
            .await;
        assert_eq!(listed(&store, junk), []);
        assert_eq!(store.thread(mailbox, own[0]).unwrap(), []);
        engine.stop().await;
        assert!(recorder.warnings.lock().unwrap().is_empty());
    }
}

/// The server threads the reply with the archived Message and files it in Inbox.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_reply_to_an_archived_thread_shows_it_in_inbox_and_archive(db: PgPool) {
    a_reply_after(db, LabelRole::Archive).await;
}

/// The Message deleted keeps Inbox, and the server threads the reply with it all the same.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_reply_to_a_deleted_thread_shows_alone_in_inbox(db: PgPool) {
    a_reply_after(db, LabelRole::Trash).await;
}

/// A Message comes, is archived or deleted, and is answered.
async fn a_reply_after(db: PgPool, moved_to: LabelRole) {
    let mailbox = mailbox_at(&db, ADDRESS).await;
    let server = serve(&db).await;
    let auth = Auth::new(&server.url, app()).unwrap();
    server.deliver("Lunch on Friday?").await;
    let dir = tempfile::tempdir().unwrap();
    let tokens = auth
        .sign_in_password(SIGN_IN_ADDRESS.into(), PASSWORD.into(), device())
        .await
        .unwrap();
    let recorder = Arc::new(Recorder::default());
    let config = EngineConfig {
        data_dir: dir.path().join("engine"),
        server_url: server.url.clone(),
        app: app(),
        signed_in: None,
    };
    let (saves, observes, logs) = (recorder.clone(), recorder.clone(), recorder.clone());
    let engine = Engine::open(config, tokens, saves, observes, logs).unwrap();
    engine.start();
    recorder.wait_for(|| recorder.idle()).await;
    let store = engine.store().unwrap();
    let label = |role| {
        let mut labels = store.labels(mailbox).unwrap().into_iter();
        labels.find(|label| label.role == Some(role)).unwrap().id
    };
    let (inbox, moved_to_id) = (label(LabelRole::Inbox), label(moved_to));
    let deleted = moved_to == LabelRole::Trash;
    let (thread, message_id): (Uuid, String) =
        sqlx::query_as("SELECT thread_id, message_id_header FROM messages")
            .fetch_one(&db)
            .await
            .unwrap();
    let labels = || {
        let thread = store.thread(mailbox, thread).unwrap();
        thread.into_iter().map(|m| m.labels).collect::<Vec<_>>()
    };
    let settled = || store.mailboxes_waiting().unwrap().is_empty();
    let change = LabelChange {
        message_ids: vec![store.thread(mailbox, thread).unwrap()[0].id],
        add: vec![moved_to_id],
        remove: if deleted { vec![] } else { vec![inbox] },
    };
    let mut moved = vec![moved_to_id];
    if deleted {
        moved.push(inbox);
        moved.sort_unstable();
    }

    engine
        .change_labels(mailbox, vec![change], None)
        .await
        .unwrap();
    recorder.wait_for(settled).await;
    assert_eq!(labels(), [moved.clone()]);
    server
        .deliver_reply("Re: Lunch on Friday?", Some(&message_id))
        .await;

    recorder.wait_for(|| labels().len() == 2).await;
    assert_eq!(labels(), [moved, vec![inbox]]);
    // Each View's row counts the reply alone if the first Message is in Trash.
    for label_id in [inbox, moved_to_id] {
        let view = View {
            mailbox_id: mailbox,
            label_id,
        };
        let rows = store.rows(view, 0, 10).unwrap();
        let counts: Vec<_> = rows.iter().map(|row| row.message_count).collect();
        assert_eq!(counts, [if deleted { 1 } else { 2 }]);
    }
    engine.stop().await;
    assert!(recorder.warnings.lock().unwrap().is_empty());
}

/// A Device of Joel's, synced.
async fn signed_in(server: &Server, data_dir: PathBuf) -> (Engine, Arc<Recorder>) {
    signed_in_at(&server.url, data_dir).await
}

/// As [`signed_in`], with the server at this URL.
async fn signed_in_at(url: &str, data_dir: PathBuf) -> (Engine, Arc<Recorder>) {
    signed_in_as(SIGN_IN_ADDRESS, url, data_dir).await
}

/// As [`signed_in_at`], for whoever signs in so.
async fn signed_in_as(who: &str, url: &str, data_dir: PathBuf) -> (Engine, Arc<Recorder>) {
    let tokens = Auth::new(url, app())
        .unwrap()
        .sign_in_password(who.into(), PASSWORD.into(), device())
        .await
        .unwrap();
    let (engine, recorder) = started(url, data_dir, tokens);
    recorder.wait_for(|| recorder.idle()).await;
    (engine, recorder)
}

/// Opens the engine as an app does at launch, with the tokens it had.
fn started(url: &str, data_dir: PathBuf, tokens: TokenPair) -> (Engine, Arc<Recorder>) {
    let recorder = Arc::new(Recorder::default());
    recorder.save(tokens.clone()).unwrap();
    let config = EngineConfig {
        data_dir,
        server_url: url.to_owned(),
        app: app(),
        signed_in: None,
    };
    let (saves, observes, logs) = (recorder.clone(), recorder.clone(), recorder.clone());
    let engine = Engine::open(config, tokens, saves, observes, logs).unwrap();
    engine.start();
    (engine, recorder)
}

/// Starts the engine again, and waits until the server has all that was done meanwhile.
async fn go_online((engine, recorder): &(Engine, Arc<Recorder>)) {
    let store = engine.store().unwrap();
    engine.start();
    recorder
        .wait_for(|| store.mailboxes_waiting().unwrap().is_empty())
        .await;
}

/// The Mailbox's Labels, and those of each Message, as the Device shows them.
fn labelled(engine: &Engine, mailbox: Uuid, messages: &[Uuid]) -> Labelled {
    let store = engine.store().unwrap();
    let labels = store.labels(mailbox).unwrap().into_iter();
    let of = |message: &Uuid| {
        // A sync can move it to another Thread between the two reads, as one that has gained Junk.
        let mut labels = loop {
            let thread = store.thread_of(mailbox, *message).unwrap().unwrap();
            let mut thread = store.thread(mailbox, thread).unwrap().into_iter();
            if let Some(message) = thread.find(|m| m.id == *message) {
                break message.labels;
            }
        };
        labels.sort_unstable();
        labels
    };
    (
        labels.map(|label| (label.id, label.name)).collect(),
        messages.iter().map(of).collect(),
    )
}

type Labelled = (Vec<(Uuid, String)>, Vec<Vec<Uuid>>);

/// Whatever is done offline, in whatever order: what shows before the Device syncs is what the
/// server makes of it.
#[sqlx::test(migrator = "MIGRATOR")]
async fn labels_changed_offline_show_as_the_server_will_leave_them(db: PgPool) {
    let mailbox = mailbox_at(&db, ADDRESS).await;
    let server = serve(&db).await;
    for n in 0..4 {
        server.deliver(&format!("Message {n}")).await;
    }
    let messages: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM messages")
        .fetch_all(&db)
        .await
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let device = signed_in(&server, dir.path().join("mac")).await;
    let engine = &device.0;
    let store = engine.store().unwrap();
    let mut random = fastrand::Rng::with_seed(75);

    for round in 0..40 {
        engine.stop().await;
        change_labels_at_random(engine, mailbox, &messages, &mut random).await;
        let shown = labelled(engine, mailbox, &messages);
        assert!(shown.1.iter().all(|labels| !labels.is_empty()));

        go_online(&device).await;

        assert_eq!(labelled(engine, mailbox, &messages), shown, "round {round}");
        assert!(store.dropped_actions().unwrap().is_empty());
    }
    engine.stop().await;
}

/// Each time, another Device has made, renamed and deleted some Labels meanwhile. Any that it didn't
/// touch ends with the name that the Mac showed, on the mail that the Mac showed it on, unless the
/// person is told of a rename that says otherwise. Any that it made keeps the name it gave.
#[sqlx::test(migrator = "MIGRATOR")]
async fn labels_changed_offline_keep_their_names_and_mail_though_others_are_taken(db: PgPool) {
    let mailbox = mailbox_at(&db, ADDRESS).await;
    let server = serve(&db).await;
    for n in 0..4 {
        server.deliver(&format!("Message {n}")).await;
    }
    let messages: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM messages")
        .fetch_all(&db)
        .await
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let mac = signed_in(&server, dir.path().join("mac")).await;
    let phone = signed_in(&server, dir.path().join("phone")).await;
    let mut random = fastrand::Rng::with_seed(137);
    // Some clashes are told of, and some come to nothing.
    let mut told = 0;
    let store = mac.0.store().unwrap();
    let show = |engine: &Engine| {
        let (labels, on_messages) = labelled(engine, mailbox, &messages);
        (labels.into_iter().collect::<HashMap<_, _>>(), on_messages)
    };
    let agree = async || {
        // Either may be the last to hear, and neither says so to the other.
        let agreed = async {
            while labelled(&mac.0, mailbox, &messages) != labelled(&phone.0, mailbox, &messages) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        tokio::time::timeout(PATIENCE, agreed).await.unwrap();
    };

    for round in 0..80 {
        mac.0.stop().await;
        let (before, _) = show(&mac.0);
        change_labels_at_random(&mac.0, mailbox, &messages, &mut random).await;
        let (shown, shown_on) = show(&mac.0);
        let deletes = random.u8(..3) == 0;
        for _ in 0..random.usize(1..6) {
            change_one_label(&phone.0, mailbox, deletes, &mut random).await;
        }
        go_online(&phone).await;
        let (theirs, _) = show(&phone.0);

        go_online(&mac).await;
        agree().await;

        let (after, after_on) = show(&mac.0);
        let dropped = store.dropped_actions().unwrap();
        let mut gave_way = HashMap::new();
        let mut refused = HashSet::new();
        for dropped in &dropped {
            match &dropped.change {
                Change::CreateLabel { label_id, .. } => {
                    let name = label_name_key(&shown[label_id]);
                    // Only to one that the Mac had yet to hear of.
                    let mut new = after
                        .iter()
                        .filter(|(id, _)| !before.contains_key(id) && !shown.contains_key(id));
                    let other = new.find(|(_, other)| label_name_key(other) == name);
                    gave_way.insert(*label_id, *other.unwrap().0);
                }
                Change::RenameLabel {
                    label_id, nested, ..
                } => refused.extend(nested.iter().map(|new| new.label_id).chain([*label_id])),
                other => panic!("round {round}: {other:?} was dropped"),
            }
        }
        let touched = |id: &Uuid| {
            before
                .get(id)
                .is_some_and(|name| theirs.get(id) != Some(name))
        };
        for (id, name) in &shown {
            if !touched(id) && !refused.contains(id) && !gave_way.contains_key(id) {
                assert_eq!(after.get(id), Some(name), "round {round}");
            }
        }
        for (id, name) in &after {
            let made = !before.contains_key(id) && theirs.contains_key(id);
            assert!(!made || theirs[id] == *name, "round {round}: {name}");
            let known = made || shown.contains_key(id) || touched(id);
            assert!(known, "round {round}: {name} came from nowhere");
            if touched(id) && !refused.contains(id) {
                let names = [theirs.get(id), shown.get(id)];
                assert!(names.contains(&Some(name)), "round {round}: {name}");
            }
        }
        assert!(after_on.iter().all(|labels| !labels.is_empty()));
        if !deletes {
            let now = |id: &Uuid| *gave_way.get(id).unwrap_or(id);
            for (shown, after) in shown_on.iter().zip(&after_on) {
                let shown: BTreeSet<_> = shown.iter().map(now).collect();
                assert_eq!(shown, after.iter().copied().collect(), "round {round}");
            }
        }
        // Names must be free for both to take them.
        for id in after.keys() {
            if random.u8(..3) > 0 {
                drop(phone.0.delete_label(mailbox, *id).await);
            }
        }
        go_online(&phone).await;
        // Or the Mac would go offline with Labels that are gone.
        agree().await;
        told += dropped.len();
        if let Some(last) = dropped.last() {
            mac.0.forget_dropped_actions(last.position).await.unwrap();
        }
    }
    let refused: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM action_results WHERE result ->> 'status' = 'rejected'",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert!(told > 0 && refused > told as i64, "{told} {refused}");
    mac.0.stop().await;
    phone.0.stop().await;
}

/// Some are what a Label is made under when another is taken, or nested under that.
const NAMES: [&str; 12] = [
    "A", "a/b", "A/B/c", "A 2", "a 2/p", "D", "d/a", "D 2/q", "D 3/r", "E", " e ", "É",
];

/// Makes, renames and deletes Labels, and puts them on mail, a few times.
async fn change_labels_at_random(
    engine: &Engine,
    mailbox: Uuid,
    messages: &[Uuid],
    random: &mut fastrand::Rng,
) {
    let store = engine.store().unwrap();
    for _ in 0..random.usize(1..14) {
        if random.bool() {
            change_one_label(engine, mailbox, true, random).await;
            continue;
        }
        let labels = store.labels(mailbox).unwrap();
        let mut one = || labels[random.usize(..labels.len())].id;
        let (add, remove) = (one(), vec![one(), one()]);
        let two = random.choose_multiple(messages, 2);
        let change = LabelChange {
            message_ids: two.into_iter().copied().collect(),
            add: if random.bool() { vec![add] } else { vec![] },
            remove,
        };
        engine
            .change_labels(mailbox, vec![change], None)
            .await
            .unwrap();
    }
}

/// Makes, renames or deletes a Label. Some are refused, as when a name is taken, and change nothing.
async fn change_one_label(
    engine: &Engine,
    mailbox: Uuid,
    deletes: bool,
    random: &mut fastrand::Rng,
) {
    let labels = engine.store().unwrap().labels(mailbox).unwrap();
    let own: Vec<_> = labels.iter().filter(|label| label.role.is_none()).collect();
    let label = random.choice(&own).map(|label| label.id);
    let name = NAMES[random.usize(..NAMES.len())].to_owned();
    match (random.u8(..7), label) {
        (0 | 1, Some(label)) => drop(engine.rename_label(mailbox, label, name).await),
        (2, Some(label)) if deletes => drop(engine.delete_label(mailbox, label).await),
        _ => {
            let made = engine.create_label(mailbox, name).await;
            // It is often renamed at once, so the name was only its for a while.
            if let Ok(label) = made
                && random.u8(..3) == 0
            {
                let name = NAMES[random.usize(..NAMES.len())].to_owned();
                drop(engine.rename_label(mailbox, label, name).await);
            }
        }
    }
}

/// Each Device is offline while it makes a Label of the same name, puts it on the same Message and
/// takes the Message's last other Label off. The second to come back hears that the name has gone.
#[sqlx::test(migrator = "MIGRATOR")]
async fn two_devices_that_change_labels_offline_agree_once_both_are_back(db: PgPool) {
    let mailbox = mailbox_at(&db, ADDRESS).await;
    let server = serve(&db).await;
    server.deliver("Lunch on Friday?").await;
    let message: Uuid = sqlx::query_scalar("SELECT id FROM messages")
        .fetch_one(&db)
        .await
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let devices = [
        signed_in(&server, dir.path().join("mac")).await,
        signed_in(&server, dir.path().join("phone")).await,
    ];
    let change = |add: Vec<Uuid>, remove: Vec<Uuid>| {
        vec![LabelChange {
            message_ids: vec![message],
            add,
            remove,
        }]
    };
    let mut made = Vec::new();
    for ((engine, _), name) in devices.iter().zip(["Trips", "TRIPS"]) {
        engine.stop().await;
        let label = engine.create_label(mailbox, name.into()).await.unwrap();
        let added = change(vec![label], vec![]);
        engine.change_labels(mailbox, added, None).await.unwrap();
        made.push(label);
    }

    for device in &devices {
        go_online(device).await;
    }

    let (engine, recorder) = &devices[1];
    let inbox = {
        let labels = engine.store().unwrap().labels(mailbox).unwrap();
        let mut labels = labels.iter();
        labels
            .find(|l| l.role == Some(LabelRole::Inbox))
            .unwrap()
            .id
    };
    let mut both = vec![inbox, made[0]];
    both.sort_unstable();
    for (engine, _) in &devices {
        let (labels, on_message) = labelled(engine, mailbox, &[message]);
        assert!(labels.contains(&(made[0], "Trips".into())));
        assert!(!labels.iter().any(|(id, _)| *id == made[1]));
        assert_eq!(on_message, [both.clone()]);
    }
    let dropped = engine.store().unwrap().dropped_actions().unwrap();
    assert_eq!(dropped.len(), 1);
    let DropReason::Rejected(why) = &dropped[0].reason else {
        panic!("{dropped:?}")
    };
    assert_eq!(why.label_id, Some(made[0]));
    assert!(recorder.warnings.lock().unwrap().len() == 1, "it is logged");

    // Now each takes one off, not knowing of the other.
    for ((engine, _), label) in devices.iter().zip([inbox, made[0]]) {
        engine.stop().await;
        let taken_off = change(vec![], vec![label]);
        engine
            .change_labels(mailbox, taken_off, None)
            .await
            .unwrap();
    }
    for device in &devices {
        go_online(device).await;
    }
    for (engine, recorder) in &devices {
        let in_inbox = || labelled(engine, mailbox, &[message]).1 == [vec![inbox]];
        recorder.wait_for(in_inbox).await;
        engine.stop().await;
    }
}

/// It goes from Drafts to Sent on the Device that sent it and on another, and Postfix is given one
/// copy, for everyone it names and without its Bcc.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_draft_that_is_sent_is_under_sent_on_both_devices_and_goes_once(db: PgPool) {
    let office = Office::open(&db).await;
    let (mac, phone) = (office.device("mac").await, office.device("phone").await);

    let draft = mac.write("hello").await;
    mac.send(draft).await;

    for device in [&mac, &phone] {
        device.until_it_shows(&[], &["hello"]).await;
        assert_eq!(device.store.dropped_actions().unwrap(), []);
    }
    let sent = mac.messages(LabelRole::Sent).remove(0).id;
    assert_eq!(office.deliveries().await, [(sent, "waiting".into())]);
    office.hand_over().await;
    let handed = office.handed();
    assert_eq!(handed.len(), 1);
    assert_eq!(
        handed[0].recipients,
        ["ada@example.org", "secret@example.org"]
    );
    assert!(handed[0].message.contains("\r\n\r\nhello"));
    assert!(!handed[0].message.contains("secret@example.org"));
    assert_eq!(office.deliveries().await, [(sent, "handed_over".into())]);
    for device in [&mac, &phone] {
        device.engine.stop().await;
        let warnings = device.recorder.warnings.lock().unwrap();
        assert!(warnings.is_empty(), "{warnings:#?}");
    }
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_draft_sent_offline_goes_once_the_device_is_back(db: PgPool) {
    let office = Office::open(&db).await;
    let (mac, phone) = (office.device("mac").await, office.device("phone").await);
    mac.line.cut();

    let draft = mac.write("hello").await;
    mac.send(draft).await;

    assert_eq!(mac.store.sending(mac.mailbox).unwrap().len(), 1);
    assert_eq!(mac.shows(), texts(&["hello"], &[]));
    assert_eq!(office.deliveries().await, []);
    mac.come_back();
    for device in [&mac, &phone] {
        device.until_it_shows(&[], &["hello"]).await;
    }
    office.assert_went_once("hello").await;
}

/// The Device can't tell whether the server has it, so it asks again.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_send_whose_answer_is_lost_makes_one_delivery(db: PgPool) {
    let office = Office::open(&db).await;
    let (mac, phone) = (office.device("mac").await, office.device("phone").await);
    office.server.lose_next_send(Lost::Answer, &mac.line);

    let draft = mac.write("hello").await;
    mac.send(draft).await;
    mac.line.until_cut().await;

    phone.until_it_shows(&[], &["hello"]).await;
    assert_eq!(office.deliveries().await.len(), 1);
    assert_eq!(mac.store.sending(mac.mailbox).unwrap().len(), 1);
    assert_eq!(mac.shows(), texts(&["hello"], &[]));
    mac.come_back();
    mac.until_it_shows(&[], &["hello"]).await;
    assert_eq!(office.server.sends_heard(), 2);
    assert_eq!(mac.store.dropped_actions().unwrap(), []);
    office.assert_went_once("hello").await;
}

/// More was typed here, so the last save finds the other's text, and what is sent is a copy.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_draft_saved_elsewhere_before_its_last_save_is_sent_as_typed_here(db: PgPool) {
    let office = Office::open(&db).await;
    let (mac, phone, draft) = office.saved_draft("mine").await;
    let there = phone.open(mac.message_of(draft)).await;
    mac.line.cut();
    phone.type_and_save(there, "theirs").await;
    phone.until_it_shows(&["theirs"], &[]).await;

    mac.type_in(draft, "mine, and more").await;
    mac.send(draft).await;
    mac.come_back();

    for device in [&mac, &phone] {
        device
            .until_it_shows(&["theirs"], &["mine, and more"])
            .await;
    }
    assert_eq!(mac.store.dropped_actions().unwrap(), []);
    office.assert_went_once("mine, and more").await;
}

/// Nothing more was typed here, so there is no save to find it out.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_draft_saved_elsewhere_after_its_last_save_isnt_sent_until_asked_again(db: PgPool) {
    let office = Office::open(&db).await;
    let (mac, phone, draft) = office.saved_draft("mine").await;
    let there = phone.open(mac.message_of(draft)).await;
    mac.line.cut();
    phone.type_and_save(there, "theirs").await;
    phone.until_it_shows(&["theirs"], &[]).await;

    mac.send(draft).await;
    mac.come_back();

    let kept = mac.told("draft-changed", "mine").await;
    for device in [&mac, &phone] {
        device.until_it_shows(&["mine", "theirs"], &[]).await;
    }
    assert_eq!(office.deliveries().await, []);
    mac.send(kept).await;
    for device in [&mac, &phone] {
        device.until_it_shows(&["theirs"], &["mine"]).await;
    }
    assert_eq!(mac.store.dropped_actions().unwrap(), []);
    office.assert_went_once("mine").await;
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_draft_sent_elsewhere_first_goes_once_and_is_kept_here(db: PgPool) {
    let office = Office::open(&db).await;
    let (mac, phone, draft) = office.saved_draft("hello").await;
    let there = phone.open(mac.message_of(draft)).await;
    mac.line.cut();
    phone.send(there).await;
    phone.until_it_shows(&[], &["hello"]).await;

    mac.send(draft).await;
    mac.come_back();

    mac.told("already-sent", "hello").await;
    for device in [&mac, &phone] {
        device.until_it_shows(&["hello"], &["hello"]).await;
    }
    office.assert_went_once("hello").await;
}

/// The last save says that it was sent, so the send is never asked for.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_draft_sent_elsewhere_before_its_last_save_isnt_sent_again(db: PgPool) {
    let office = Office::open(&db).await;
    let (mac, phone, draft) = office.saved_draft("hello").await;
    let there = phone.open(mac.message_of(draft)).await;
    mac.line.cut();
    phone.send(there).await;
    phone.until_it_shows(&[], &["hello"]).await;

    mac.type_in(draft, "hello again").await;
    mac.send(draft).await;
    mac.come_back();

    for device in [&mac, &phone] {
        device.until_it_shows(&["hello again"], &["hello"]).await;
    }
    let dropped = mac.store.dropped_actions().unwrap();
    assert_eq!(dropped.len(), 1, "{dropped:?}");
    assert_eq!(dropped[0].reason, DropReason::SentElsewhere);
    let kept = dropped[0].draft.as_ref().unwrap();
    assert_eq!(kept.content, letter("hello again"));
    // The server would take the copy, so this Device asks first.
    let again = mac.engine.send_draft(mac.mailbox, draft).await;
    assert!(
        matches!(
            again,
            Err(EngineError::SendRefused(SendRefusal::AlreadySent))
        ),
        "{again:?}"
    );
    assert_eq!(office.server.sends_heard(), 1);
    office.assert_went_once("hello").await;
}

/// The text of a Mac whose draft another sent is a draft of its own, on each of these Devices.
/// Returns them, and that draft.
async fn kept_beside_what_went(office: &Office) -> ([OnLine; 3], Uuid) {
    let (mac, phone, draft) = office.saved_draft("hello").await;
    let third = office.device("third").await;
    let there = phone.open(mac.message_of(draft)).await;
    mac.line.cut();
    phone.send(there).await;
    phone.until_it_shows(&[], &["hello"]).await;
    mac.type_and_save(draft, "mine").await;
    mac.come_back();
    for device in [&mac, &phone, &third] {
        device.until_it_shows(&["mine"], &["hello"]).await;
        device.until_marked(true).await;
    }
    let copy = mac.message_of(draft);
    assert_eq!(phone.messages(LabelRole::Drafts)[0].id, copy);
    ([mac, phone, third], copy)
}

/// It was only the first that the server told. The second asks however it comes to send it, and
/// once somebody there says yes it goes once.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_message_that_went_already_goes_again_only_after_a_yes_on_any_device(db: PgPool) {
    let office = Office::open(&db).await;
    let ([mac, phone, third], copy) = kept_beside_what_went(&office).await;
    let there = phone.open(copy).await;
    phone.assert_asks(there).await;
    phone.type_and_save(there, "mine, edited").await;
    for device in [&phone, &third] {
        device.until_it_shows(&["mine, edited"], &["hello"]).await;
    }
    phone.assert_asks(there).await;
    phone.line.cut();
    let phone = office.relaunched("phone", phone).await;
    let there = phone.open(copy).await;
    phone.assert_asks(there).await;
    assert_eq!(office.server.sends_heard(), 1);

    phone.say_yes(there).await;
    phone.come_back();

    for device in [&mac, &phone, &third] {
        let sent = ["hello", "mine, edited"];
        device.until_it_shows(&[], &sent).await;
        assert_eq!(device.store.dropped_actions().unwrap(), []);
    }
    office.hand_over().await;
    assert_eq!(office.handed().len(), 2);
    assert_eq!(office.server.sends_heard(), 2);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn no_device_asks_again_once_somebody_said_yes_though_that_send_was_refused(db: PgPool) {
    let office = Office::open(&db).await;
    let ([_mac, phone, third], copy) = kept_beside_what_went(&office).await;
    let waiting = third.open(copy).await;
    third.assert_asks(waiting).await;
    let there = phone.open(copy).await;
    let paused = sending::pause(&db, office.workspace, "looks like spam").await;
    assert!(paused.unwrap());

    phone.say_yes(there).await;

    assert_eq!(phone.told("sending-not-allowed", "mine").await, there);
    for device in [&phone, &third] {
        device.until_marked(false).await;
    }
    assert_eq!(office.deliveries().await.len(), 1);
    office.allow().await;
    third.send(waiting).await;
    for device in [&phone, &third] {
        device.until_it_shows(&[], &["hello", "mine"]).await;
    }
    assert_eq!(office.deliveries().await.len(), 2);
}

/// The backup has the draft, and the third Device first hears of it as it syncs the Mailbox again.
/// Or it hasn't, and the second Device, which was told only by a sync, brings it back.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_device_that_syncs_again_after_a_restore_asks_too(db: PgPool) {
    let office = Office::open(&db).await;
    let ([mac, phone, third], copy) = kept_beside_what_went(&office).await;
    let there = phone.open(copy).await;
    mac.engine.stop().await;
    third.engine.stop().await;
    let new = office.device("new").await;
    new.until_marked(true).await;
    new.line.cut();
    sqlx::query("UPDATE histories SET timeline = timeline - 1")
        .execute(&mut setup(&db).await)
        .await
        .unwrap();
    let before = new.store.synced_history(new.mailbox).unwrap();
    new.come_back();
    let resynced = || new.store.synced_history(new.mailbox).unwrap() != before;
    new.recorder.wait_for(resynced).await;
    new.assert_asks(new.open(copy).await).await;
    new.engine.stop().await;

    phone.line.cut();
    office.restore(false).await;
    phone.come_back();
    phone.until_it_shows(&["mine"], &[]).await;
    phone.assert_asks(there).await;
    let last = office.device("last").await;
    last.until_marked(true).await;
    let there = last.open(last.messages(LabelRole::Drafts)[0].id).await;
    last.assert_asks(there).await;
}

/// What the phone has done, offline, to a draft that the server then marks.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Queued {
    Send,
    /// A save goes first, and is taken.
    SaveTaken,
    /// Or the draft has another text by then.
    SaveChanged,
    /// Or it has been deleted for good.
    SaveDeleted,
}

/// The phone couldn't know as it sent this that its message had gone. The server refuses it, and
/// then the phone asks. Once somebody says yes it goes once, and nobody is asked again.
async fn a_send_queued_before_the_mark(db: PgPool, queued: Queued) {
    let office = Office::open(&db).await;
    let (mac, phone, draft) = office.saved_draft("hello").await;
    let message = mac.message_of(draft);
    let there = phone.open(message).await;
    phone.line.cut();
    let mut text = "hello";
    if queued != Queued::Send {
        text = "more";
        phone.type_in(there, text).await;
    }
    phone.send(there).await;
    office.mark(message).await;
    mac.engine.sync_now();
    mac.until_marked(true).await;
    if queued == Queued::SaveChanged {
        mac.type_and_save(draft, "theirs").await;
        mac.until_it_shows(&["theirs"], &[]).await;
    }
    if queued == Queued::SaveDeleted {
        let trash = mac.label(LabelRole::Trash);
        mac.change_labels(message, &[trash], &[]).await;
        let raw = mac.messages(LabelRole::Trash)[0].raw.clone();
        let unwanted = Unwanted {
            message_id: message,
            draft: Some(raw),
        };
        let deleting = mac
            .engine
            .delete_forever(mac.mailbox, vec![unwanted], vec![]);
        assert_eq!(deleting.await.unwrap(), [message]);
        mac.until_it_shows(&[], &[]).await;
    }
    phone.come_back();

    if queued == Queued::SaveDeleted {
        phone.until_it_shows(&[text], &[]).await;
        let dropped = phone.store.dropped_actions().unwrap();
        assert_eq!(dropped[0].reason, DropReason::DeletedElsewhere);
        // Until a sync says so, only the server knows of the copy too. Then this asks by itself.
        phone.until_marked(true).await;
    } else {
        assert_eq!(phone.told("repeat-not-agreed", text).await, there);
    }
    assert_eq!(office.deliveries().await, []);
    phone.assert_asks(there).await;
    let others: &[&str] = match queued {
        Queued::SaveChanged => &["theirs"],
        _ => &[],
    };
    phone.say_yes(there).await;
    for device in [&mac, &phone] {
        device.until_it_shows(others, &[text]).await;
    }
    assert_eq!(phone.store.dropped_actions().unwrap(), []);
    office.assert_went_once(text).await;
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_send_queued_before_the_server_said_that_it_went_asks(db: PgPool) {
    a_send_queued_before_the_mark(db, Queued::Send).await;
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_save_and_a_send_queued_before_the_server_said_that_it_went_ask(db: PgPool) {
    a_send_queued_before_the_mark(db, Queued::SaveTaken).await;
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_send_of_a_copy_of_a_draft_whose_message_went_asks(db: PgPool) {
    a_send_queued_before_the_mark(db, Queued::SaveChanged).await;
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_send_of_a_draft_deleted_since_its_message_went_asks(db: PgPool) {
    a_send_queued_before_the_mark(db, Queued::SaveDeleted).await;
}

/// The refusal reaches the phone only as it asks again, or the yes was there before the mark.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_refusal_whose_answer_was_lost_is_heard_again_and_an_early_yes_holds(db: PgPool) {
    let office = Office::open(&db).await;
    let (mac, phone, draft) = office.saved_draft("hello").await;
    let message = mac.message_of(draft);
    let there = phone.open(message).await;
    phone.line.cut();
    phone.send(there).await;
    office.mark(message).await;
    office.server.lose_next_send(Lost::Answer, &phone.line);
    phone.come_back();
    // Heard twice, once it is back.
    let heard = async {
        while office.server.sends_heard() == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::time::timeout(PATIENCE, heard).await.unwrap();
    phone.line.until_cut().await;
    phone.come_back();
    assert_eq!(phone.told("repeat-not-agreed", "hello").await, there);
    assert_eq!(office.server.sends_heard(), 2);
    assert_eq!(office.deliveries().await, []);
    phone.assert_asks(there).await;

    phone.line.cut();
    phone.say_yes(there).await;
    // Marked again before the phone is back.
    office.mark(message).await;
    phone.come_back();
    for device in [&mac, &phone] {
        device.until_it_shows(&[], &["hello"]).await;
    }
    office.assert_went_once("hello").await;
}

/// A Device from before this sends such a draft without a question, and the server takes it. To the
/// Mac that the server told, a server from before this has said all it needs.
#[sqlx::test(migrator = "MIGRATOR")]
async fn an_older_app_and_an_older_server_go_on_as_they_did(db: PgPool) {
    let office = Office::open(&db).await;
    let mac = office.older_device("mac").await;
    let (phone, new) = (
        office.older_device("phone").await,
        office.device("new").await,
    );
    let draft = Uuid::now_v7();
    mac.type_and_save(draft, "hello").await;
    phone.until_it_shows(&["hello"], &[]).await;
    let there = phone.open(mac.message_of(draft)).await;
    mac.line.cut();
    phone.send(there).await;
    phone.until_it_shows(&[], &["hello"]).await;
    mac.type_and_save(draft, "mine").await;
    mac.come_back();
    for device in [&mac, &phone, &new] {
        device.until_it_shows(&["mine"], &["hello"]).await;
    }

    let copy = mac.message_of(draft);
    assert_eq!(mac.messages(LabelRole::Drafts)[0].was_sent, None);
    mac.assert_asks(draft).await;
    new.until_marked(true).await;
    new.assert_asks(new.open(copy).await).await;
    // The server has the yes from neither, and takes it from both.
    let paused = sending::pause(&db, office.workspace, "looks like spam").await;
    assert!(paused.unwrap());
    mac.say_yes(draft).await;
    mac.told("sending-not-allowed", "mine").await;
    office.allow().await;
    let there = phone.open(copy).await;
    phone.send(there).await;

    for device in [&mac, &phone, &new] {
        device.until_it_shows(&[], &["hello", "mine"]).await;
    }
    assert_eq!(office.deliveries().await.len(), 2);
}

/// The name of [`Office::name`] in the tests: one that needs quotes, escapes and encoding.
const ZOE: &str = "Zoë \"Zed\" O'Neil, Ltd";

/// Only a Nudge can tell the Macs of it, as nothing asks them to sync. A new message, a reply and a
/// forward each have it as whoever gets them reads it.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_name_set_on_the_website_reaches_every_mac_and_all_it_sends(db: PgPool) {
    let office = Office::open(&db).await;
    let (mac, phone) = (office.device("mac").await, office.device("phone").await);
    let original = office.asked_to_lunch(&[&mac, &phone]).await;
    let session = office.website_session().await;

    for (round, name) in [ZOE, "山田 太郎"].into_iter().enumerate() {
        office.name(&session, name).await;
        for device in [&mac, &phone] {
            device.until_named(name).await;
        }

        let [draft, reply, forward] = [(); 3].map(|()| Uuid::now_v7());
        mac.type_in(draft, "hello").await;
        mac.send(draft).await;
        let content = mac.reply(reply, &original).await;
        mac.type_content(reply, content).await;
        mac.send(reply).await;
        let begun = mac.forward(forward, &original).await;
        let content = DraftContent {
            to: EVE.into(),
            ..begun.content
        };
        mac.type_content(forward, content).await;
        mac.send(forward).await;

        office.until_deliveries(3 * (round + 1)).await;
        office.hand_over().await;
        let handed = office.handed();
        assert_eq!(handed.len(), 3 * (round + 1));
        for handed in &handed[3 * round..] {
            assert_eq!(
                sender_of(&handed.message),
                (Some(name.into()), ADDRESS.into())
            );
        }
    }
    // A reply to everyone still leaves the Mailbox's own Addresses out.
    let content = phone.reply(Uuid::now_v7(), &original).await;
    assert_eq!(
        content.to,
        "Ada Lovelace <ada@example.org>, bob@example.org"
    );
}

/// The name changes neither of the drafts by itself. One goes as it was, and the other gets the
/// name on the Device that types in it, which the one that began it takes for no conflict.
#[sqlx::test(migrator = "MIGRATOR")]
async fn drafts_from_before_a_name_are_sent_as_they_are_or_named_once_typed_in(db: PgPool) {
    let office = Office::open(&db).await;
    let (mac, phone) = (office.device("mac").await, office.device("phone").await);
    let (sent, typed_in) = (Uuid::now_v7(), Uuid::now_v7());
    mac.type_and_save(sent, "as it was").await;
    mac.type_and_save(typed_in, "one").await;
    for device in [&mac, &phone] {
        device.until_it_shows(&["as it was", "one"], &[]).await;
    }
    let raws = || {
        let drafts = mac.messages(LabelRole::Drafts).into_iter();
        drafts.map(|draft| draft.raw).collect::<BTreeSet<String>>()
    };
    let before = raws();
    let session = office.website_session().await;

    office.name(&session, ZOE).await;
    for device in [&mac, &phone] {
        device.until_named(ZOE).await;
    }
    let there = phone.open(mac.message_of(typed_in)).await;
    for (device, draft) in [(&mac, sent), (&mac, typed_in), (&phone, there)] {
        // Nothing was typed, so there is nothing to save.
        device
            .engine
            .save_draft(device.mailbox, draft)
            .await
            .unwrap();
        let state = device.store.draft_state(device.mailbox, draft).unwrap();
        assert_eq!(state.unwrap().place, DraftPlace::Server);
    }
    assert_eq!(raws(), before);

    mac.send(sent).await;
    office.until_deliveries(1).await;
    office.hand_over().await;
    assert_eq!(
        sender_of(&office.handed()[0].message),
        (None, ADDRESS.into())
    );

    phone.type_and_save(there, "two").await;
    for device in [&mac, &phone] {
        device.until_it_shows(&["two"], &["as it was"]).await;
    }
    let there = mac.open(mac.messages(LabelRole::Drafts)[0].id).await;
    mac.type_and_save(there, "three").await;
    for device in [&mac, &phone] {
        device.until_it_shows(&["three"], &["as it was"]).await;
    }
    mac.send(there).await;
    office.until_deliveries(2).await;
    office.hand_over().await;
    assert_eq!(
        sender_of(&office.handed()[1].message),
        (Some(ZOE.into()), ADDRESS.into())
    );
}

/// A server from before names says nothing of one, and what this app sends through it is from the
/// address alone.
#[sqlx::test(migrator = "MIGRATOR")]
async fn with_a_server_from_before_names_mail_goes_with_the_address_alone(db: PgPool) {
    let office = Office::open(&db).await;
    let session = office.website_session().await;
    office.name(&session, ZOE).await;
    let mac = office.older_device("mac").await;
    assert_eq!(mac.store.mailboxes().unwrap()[0].name, None);

    let draft = mac.write("hello").await;
    mac.send(draft).await;

    office.until_deliveries(1).await;
    office.hand_over().await;
    let line = format!("\r\nFrom: {ADDRESS}\r\n");
    let handed = office.handed();
    assert!(handed[0].message.contains(&line), "{}", handed[0].message);
}

/// The other Device sent it and then deleted the sent Message for good. This one hears only that it
/// has gone, and its window is still open on it.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_draft_sent_elsewhere_and_deleted_for_good_isnt_sent_again(db: PgPool) {
    let office = Office::open(&db).await;
    let (mac, phone, draft) = office.saved_draft("hello").await;
    let message = mac.message_of(draft);
    let there = phone.open(message).await;
    phone.send(there).await;
    phone.until_it_shows(&[], &["hello"]).await;
    phone
        .change_labels(message, &[phone.label(LabelRole::Trash)], &[])
        .await;
    let one = Unwanted {
        message_id: message,
        draft: None,
    };
    let deleting = phone
        .engine
        .delete_forever(phone.mailbox, vec![one], vec![]);
    assert_eq!(deleting.await.unwrap(), [message]);
    let is_gone = || mac.store.thread_of(mac.mailbox, message).unwrap().is_none();
    let hearing = async {
        while !is_gone() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    let heard = tokio::time::timeout(PATIENCE, hearing).await;
    heard.expect("the deletion was never heard of");

    mac.send(draft).await;

    for device in [&mac, &phone] {
        device.until_it_shows(&["hello"], &[]).await;
    }
    let dropped = mac.store.dropped_actions().unwrap();
    assert_eq!(dropped.len(), 1, "{dropped:?}");
    assert_eq!(dropped[0].reason, DropReason::SentElsewhere);
    let kept = dropped[0].draft.as_ref().unwrap();
    assert_eq!((kept.id, &kept.content), (draft, &letter("hello")));
    assert_eq!(office.server.sends_heard(), 1);
    office.assert_went_once("hello").await;
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_draft_refused_since_the_workspace_may_not_send_goes_once_it_may(db: PgPool) {
    let office = Office::open(&db).await;
    let paused = sending::pause(&db, office.workspace, "looks like spam").await;
    assert!(paused.unwrap());
    let (mac, phone, draft) = office.refused("sending-not-allowed").await;

    office.allow().await;

    mac.send(draft).await;
    for device in [&mac, &phone] {
        device.until_it_shows(&[], &["hello"]).await;
    }
    assert_eq!(mac.store.dropped_actions().unwrap(), []);
    office.assert_went_once("hello").await;
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_draft_refused_since_its_domain_isnt_ready_goes_once_it_is(db: PgPool) {
    let office = Office::open(&db).await;
    office.stage("verified").await;
    let (mac, phone, draft) = office.refused("domain-not-ready").await;

    office.stage("sending_ready").await;

    mac.send(draft).await;
    for device in [&mac, &phone] {
        device.until_it_shows(&[], &["hello"]).await;
    }
    assert_eq!(mac.store.dropped_actions().unwrap(), []);
    office.assert_went_once("hello").await;
}

/// The whole way: the first message goes, Postfix reports that one of its recipients doesn't exist,
/// and a forward to them with a file is refused, kept whole, corrected and sent.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_draft_to_an_address_that_doesnt_exist_is_kept_whole_until_it_is_corrected(db: PgPool) {
    let office = Office::open(&db).await;
    let (mac, phone) = (office.device("mac").await, office.device("phone").await);
    let original = office.sent_plans(b"plans", &[&mac, &phone]).await;
    let first = mac.write("hello").await;
    mac.send(first).await;
    mac.until_it_shows(&[], &["hello"]).await;
    office.hand_over().await;
    assert_eq!(office.handed().len(), 1);
    office.report_unknown("ada@example.org").await;

    let draft = Uuid::now_v7();
    let begun = mac.forward(draft, &original).await;
    let content = DraftContent {
        to: "bob@example.org".into(),
        bcc: "Ada <Ada@Example.org>".into(),
        text: "What do you think?".into(),
        ..begun.content
    };
    mac.type_content(draft, content.clone()).await;
    let files = mac.files(draft);
    assert_eq!(files.len(), 2);
    mac.send(draft).await;

    let is_told = || !mac.store.dropped_actions().unwrap().is_empty();
    let telling = async {
        while !is_told() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    let told = tokio::time::timeout(PATIENCE, telling).await;
    told.expect("nobody was told");
    let dropped = mac.store.dropped_actions().unwrap().remove(0);
    let DropReason::Rejected(problem) = &dropped.reason else {
        panic!("{dropped:?}")
    };
    assert_eq!(problem.name(), Some("suppressed-address"));
    assert_eq!(problem.addresses.0, ["Ada@Example.org"]);
    let kept = dropped.draft.unwrap();
    assert_eq!((kept.id, &kept.content), (draft, &content));
    assert_eq!(kept.quote, begun.quote);
    assert_eq!(mac.files(draft), files);
    for device in [&mac, &phone] {
        device
            .until_it_shows(&["What do you think?"], &["hello"])
            .await;
    }
    office.hand_over().await;
    assert_eq!(office.handed().len(), 1, "Bob isn't sent it either");

    let bcc = "ada@example.net".to_owned();
    mac.type_content(draft, DraftContent { bcc, ..content })
        .await;
    mac.send(draft).await;
    for device in [&mac, &phone] {
        device
            .until_it_shows(&[], &["What do you think?", "hello"])
            .await;
    }
    assert_eq!(mac.store.dropped_actions().unwrap(), []);
    office.hand_over().await;
    let handed = office.handed();
    assert_eq!(handed.len(), 2);
    assert_eq!(handed[1].recipients, ["bob@example.org", "ada@example.net"]);
    for said in ["plans.pdf", "notes.txt", "Forwarded message"] {
        assert!(handed[1].message.contains(said), "{said}");
    }
    for device in [&mac, &phone] {
        device.engine.stop().await;
        let warnings = device.recorder.warnings.lock().unwrap();
        assert!(!warnings.concat().contains("xample.org"), "{warnings:#?}");
    }
}

/// The other Device deleted it while this one was offline, so only the server knows.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_draft_deleted_elsewhere_isnt_sent_until_it_is_out_of_trash(db: PgPool) {
    let office = Office::open(&db).await;
    let (mac, phone, draft) = office.saved_draft("hello").await;
    let message = mac.message_of(draft);
    mac.line.cut();
    let trash = [mac.label(LabelRole::Trash)];
    phone.change_labels(message, &trash, &[]).await;
    phone.until_it_shows(&[], &[]).await;

    mac.send(draft).await;
    mac.come_back();

    assert_eq!(mac.told("draft-in-trash", "hello").await, draft);
    for device in [&mac, &phone] {
        device.until_it_shows(&[], &[]).await;
        let deleted = device.messages(LabelRole::Trash);
        assert_eq!(deleted.len(), 1);
        assert_eq!((deleted[0].id, &*deleted[0].snippet), (message, "hello"));
    }
    let again = mac.engine.send_draft(mac.mailbox, draft).await;
    assert!(
        matches!(again, Err(EngineError::SendRefused(SendRefusal::InTrash))),
        "{again:?}"
    );
    assert_eq!(office.deliveries().await, []);

    mac.change_labels(message, &[], &trash).await;
    mac.until_it_shows(&["hello"], &[]).await;
    assert_eq!(mac.open(message).await, draft);
    mac.send(draft).await;
    for device in [&mac, &phone] {
        device.until_it_shows(&[], &["hello"]).await;
    }
    assert_eq!(mac.store.dropped_actions().unwrap(), []);
    office.assert_went_once("hello").await;
}

/// It went, and the server was then restored from a backup that has the draft.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_send_that_a_restore_forgot_is_uncertain_and_never_goes_again(db: PgPool) {
    a_send_tried_before_a_restore(db, Lost::Answer, true).await;
}

/// The backup is from before the draft was saved.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_send_that_a_restore_forgot_with_its_draft_is_uncertain(db: PgPool) {
    a_send_tried_before_a_restore(db, Lost::Answer, false).await;
}

/// It never reached the server, and nobody can tell.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_send_lost_on_its_way_before_a_restore_is_uncertain_and_never_goes(db: PgPool) {
    a_send_tried_before_a_restore(db, Lost::Request, true).await;
}

/// A send waits for its answer as the server is restored. Sending is on again when the Device comes
/// back, so only the Delivery's being uncertain stops it.
async fn a_send_tried_before_a_restore(db: PgPool, lost: Lost, has_draft: bool) {
    let office = Office::open(&db).await;
    let (mac, phone) = (office.device("mac").await, office.device("phone").await);
    let before = mac.store.synced_history(mac.mailbox).unwrap();
    office.server.lose_next_send(lost, &mac.line);
    let draft = mac.write("hello").await;
    mac.send(draft).await;
    mac.line.until_cut().await;
    office.hand_over().await;
    let went = office.handed().len();
    let made = office.deliveries().await.len();
    assert_eq!(
        (went, made),
        if lost == Lost::Answer { (1, 1) } else { (0, 0) }
    );

    office.restore(has_draft).await;
    sending::turn_on(&db, "tests").await.unwrap();
    mac.come_back();

    mac.until_it_shows(&[], &["hello"]).await;
    // The other's live connection outlasted the restore, and may have nothing to tell it yet.
    phone.engine.sync_now();
    phone.until_it_shows(&[], &["hello"]).await;
    let sent = mac.messages(LabelRole::Sent).remove(0).id;
    assert_eq!(office.deliveries().await, [(sent, "uncertain".into())]);
    let first_tried_in: Option<Uuid> = sqlx::query_scalar("SELECT first_tried_in FROM deliveries")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(first_tried_in, before);
    assert_ne!(mac.store.synced_history(mac.mailbox).unwrap(), before);
    assert_eq!(mac.store.dropped_actions().unwrap(), []);
    office.hand_over().await;
    assert_eq!(office.handed().len(), went, "nothing more goes");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_draft_sent_offline_as_the_server_is_restored_makes_one_delivery(db: PgPool) {
    a_send_not_tried_before_a_restore(db, true).await;
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_draft_sent_offline_as_a_restore_loses_it_makes_one_delivery(db: PgPool) {
    a_send_not_tried_before_a_restore(db, false).await;
}

/// The Device is offline from before the send until after the restore. It either hears of the
/// restore first, or tries the send in the old History. The server refuses that, which is no try.
/// Either way the message can't have gone before, so it goes now, once, whether the backup has the
/// draft or not.
async fn a_send_not_tried_before_a_restore(db: PgPool, has_draft: bool) {
    let office = Office::open(&db).await;
    let (mac, phone, draft) = office.saved_draft("hello").await;
    mac.line.cut();
    mac.send(draft).await;
    office.restore(has_draft).await;
    sending::turn_on(&db, "tests").await.unwrap();

    mac.come_back();

    mac.until_it_shows(&[], &["hello"]).await;
    phone.engine.sync_now();
    phone.until_it_shows(&[], &["hello"]).await;
    assert_eq!(mac.store.dropped_actions().unwrap(), []);
    office.assert_went_once("hello").await;
}

/// Bytes that don't get smaller, always the same.
fn random_bytes(len: usize) -> Vec<u8> {
    let mut bytes = vec![0; len];
    fastrand::Rng::with_seed(len as u64).fill(&mut bytes);
    bytes
}

/// Written on one Device, opened and sent on another, and received as mail.
#[sqlx::test(migrator = "MIGRATOR")]
async fn files_reach_another_device_and_whoever_they_are_sent_to(db: PgPool) {
    let office = Office::open(&db).await;
    let (mac, phone) = (office.device("mac").await, office.device("phone").await);
    let word = "application/vnd.openxmlformats-officedocument.wordprocessingml.document";
    let report = random_bytes(3_000_000);
    let files: [(&str, &str, &[u8]); 3] = [
        ("Report 2026.docx", word, &report),
        (
            "Café 日本語.csv",
            "text/csv; charset=windows-1252",
            b"caf\xe9;1\r\n",
        ),
        ("empty", "application/octet-stream", b""),
    ];
    let as_had = files.map(|(name, kind, holds)| (name.to_owned(), kind.to_owned(), holds.into()));
    let draft = mac.write("hello").await;
    for file in files {
        mac.attach(draft, file).await.unwrap();
    }
    mac.engine.save_draft(mac.mailbox, draft).await.unwrap();
    mac.until_it_shows(&["hello"], &[]).await;
    phone.until_it_shows(&["hello"], &[]).await;

    let there = phone.open(mac.message_of(draft)).await;
    assert!(phone.files(there) == as_had, "the same on the phone");
    phone.type_in(there, "hello again").await;
    phone.send(there).await;
    for device in [&mac, &phone] {
        device.until_it_shows(&[], &["hello again"]).await;
    }
    office.hand_over().await;
    let handed = office.handed();
    assert_eq!(handed.len(), 1);

    let raw = format!(
        "X-Rspamd-Action: no action\r\nX-Spamd-Result: default: False [0.40 / 15.00];\r\n{}",
        handed[0].message
    );
    let ingest = Ingest::new(office.server.db.clone(), office.server.storage.clone());
    let outcomes = ingest.deliver(raw.into(), &[ADDRESS.to_owned()]).await;
    assert_eq!(outcomes, [Outcome::Delivered]);
    let waits = || !mac.messages(LabelRole::Inbox).is_empty();
    mac.recorder.wait_for(waits).await;
    let received = mac.messages(LabelRole::Inbox).remove(0);
    let as_sent = as_had.map(|(name, kind, holds)| {
        let kind = kind.split(';').next().unwrap().to_owned();
        (name, kind, holds)
    });
    // Opening it leaves the large one out.
    let opened = mac.engine.body(mac.mailbox, received.id, false).await;
    assert!(opened.unwrap().html.contains("hello again"));
    assert_eq!(mac.here(&received), ["4"], "only the empty one");
    assert!(mac.attached(&received).await == as_sent, "as it was sent");
    assert_eq!(mac.here(&received), ["2", "3", "4"]);
    let sent = phone.messages(LabelRole::Sent).remove(0);
    assert!(phone.attached(&sent).await == as_sent, "as it was sent");
    let charset = "Content-Type: text/csv; charset=windows-1252\r\n";
    assert!(handed[0].message.contains(charset));
}

/// Once while it is waited for, and once more with the app quit meanwhile.
#[sqlx::test(migrator = "MIGRATOR")]
async fn an_attachment_cut_off_goes_on_from_there_and_after_a_restart(db: PgPool) {
    let office = Office::open(&db).await;
    let mac = office.device("mac").await;
    let film = random_bytes(4_000_000);
    let mut raw = b"X-Rspamd-Action: no action\r\n\
        X-Spamd-Result: default: False [0.40 / 15.00];\r\n\
        From: ada@example.org\r\nTo: joel@example.com\r\nSubject: Film\r\n\
        Message-ID: <film@example.org>\r\nDate: Fri, 04 Dec 2026 09:00:00 +0000\r\n\
        Content-Type: multipart/mixed; boundary=b\r\n\r\n\
        --b\r\nContent-Type: text/plain\r\n\r\nHere it is.\r\n\
        --b\r\nContent-Type: video/quicktime; name=film.mov\r\n\
        Content-Transfer-Encoding: base64\r\n\r\n"
        .to_vec();
    posthouse_mime::encode_lines(&film, &mut raw);
    raw.extend_from_slice(b"\r\n--b--\r\n");
    let ingest = Ingest::new(office.server.db.clone(), office.server.storage.clone());
    let outcomes = ingest.deliver(raw.into(), &[ADDRESS.to_owned()]).await;
    assert_eq!(outcomes, [Outcome::Delivered]);
    let waits = || !mac.messages(LabelRole::Inbox).is_empty();
    mac.recorder.wait_for(waits).await;
    let received = mac.messages(LabelRole::Inbox).remove(0);
    let sends = &office.server.sends;
    let cut_after = |bytes, line: &Line| {
        *sends.cutting_parts.lock().unwrap() = Some((bytes, line.is_up.clone()));
    };

    cut_after(1_000_000, &mac.line);
    let to = office.dir.path().join("film.mov");
    let asked = |to: &PathBuf| {
        let part = &received.attachments[0].part;
        mac.engine
            .copy_attachment(mac.id(&received, part), to.clone())
    };
    let mut waiting = Box::pin(asked(&to));
    let cut = mac.line.until_cut();
    tokio::select! {
        ended = &mut waiting => panic!("it ended: {ended:?}"),
        () = cut => {}
    }
    cut_after(1_000_000, &mac.line);
    mac.come_back();
    tokio::select! {
        ended = &mut waiting => panic!("it ended: {ended:?}"),
        () = mac.line.until_cut() => {}
    }
    drop(waiting);
    let mac = office.relaunched("mac", mac).await;
    assert_eq!(mac.here(&received), Vec::<String>::new());
    mac.come_back();

    let came = mac.attached(&received).await;

    let name = "film.mov".to_owned();
    assert!(came == [(name, "video/quicktime".to_owned(), film)]);
    let ranges = sends.ranges.lock().unwrap().clone();
    let from = |range: &String| -> u64 {
        let from = range
            .strip_prefix("bytes=")
            .and_then(|r| r.strip_suffix('-'));
        from.map_or(0, |from| from.parse().unwrap())
    };
    let from: Vec<u64> = ranges.iter().map(from).collect();
    assert_eq!(from[0], 0);
    assert!(from.is_sorted(), "{from:?}");
    let last = *from.last().unwrap();
    assert!((1_000_000..=2_000_000).contains(&last), "{from:?}");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn an_upload_cut_off_goes_on_from_what_the_server_holds_after_a_restart(db: PgPool) {
    const MIB: u64 = 1024 * 1024;
    let office = Office::open(&db).await;
    let (mac, phone) = (office.device("mac").await, office.device("phone").await);
    let film = random_bytes(4_000_000);
    let draft = mac.write("hello").await;
    let file = ("film.mov", "video/quicktime", &*film);
    mac.attach(draft, file).await.unwrap();
    // The server keeps the third part, and the Mac never hears that.
    let sends = &office.server.sends;
    *sends.cutting.lock().unwrap() = Some((2, mac.line.is_up.clone()));
    mac.engine.save_draft(mac.mailbox, draft).await.unwrap();
    mac.line.until_cut().await;
    let uploads = mac.engine.uploads();
    assert_eq!(uploads.len(), 1);
    let (held, total) = (uploads[0].held, uploads[0].total);
    assert_eq!(held, 2 * MIB);
    let mac = office.relaunched("mac", mac).await;
    assert!(mac.files(draft)[0].2 == film);
    sends.parts.lock().unwrap().clear();

    mac.come_back();

    mac.until_it_shows(&["hello"], &[]).await;
    let expected = [3, 4, 5].map(|part: u64| {
        let last = ((part + 1) * MIB).min(total) - 1;
        format!("bytes {}-{last}/{total}", part * MIB)
    });
    assert_eq!(*sends.parts.lock().unwrap(), expected);
    phone.until_it_shows(&["hello"], &[]).await;
    let there = phone.open(mac.message_of(draft)).await;
    assert!(phone.files(there)[0].2 == film);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_message_can_be_as_large_as_the_limit_and_no_larger(db: PgPool) {
    let office = Office::open(&db).await;
    let (mac, phone) = (office.device("mac").await, office.device("phone").await);
    let draft = Uuid::now_v7();
    let state = || {
        let state = mac.store.draft_state(mac.mailbox, draft).unwrap();
        state.unwrap()
    };
    // Whose text changes nothing but its body.
    let type_in = async |text: &str| {
        let content = DraftContent {
            text: text.into(),
            ..letter("hello")
        };
        let written = mac.engine.write_draft(mac.mailbox, draft, content);
        written.await.unwrap();
    };
    type_in("hello").await;
    let too_large = random_bytes(MAX_RAW_BYTES);
    let kind = "application/zip";
    let refused = mac.attach(draft, ("a.zip", kind, &too_large)).await;
    let Err(EngineError::FileRefused(FileRefusal::TooLarge { room })) = refused else {
        panic!("{refused:?}")
    };
    let most = random_bytes(room as usize - 57);
    mac.attach(draft, ("a.zip", kind, &most)).await.unwrap();
    // A line of base64 less, for more lines of the text, whose line breaks take two bytes. All are
    // too short to be encoded.
    let spare = MAX_RAW_BYTES as u64 - state().length;
    let lines = spare as usize / 70 + 1;
    let letters = spare as usize - 2 * lines;
    let mut text = "hello".to_owned();
    for line in 0..lines {
        text.push('\n');
        text.push_str(&"x".repeat((letters + line) / lines));
    }
    let shown = text.replace('\n', " ");
    type_in(&text).await;
    assert_eq!(state().length, MAX_RAW_BYTES as u64);

    type_in(&format!("{text}x")).await;
    assert_eq!(state().length, MAX_RAW_BYTES as u64 + 1);
    let saved = mac.engine.save_draft(mac.mailbox, draft).await;
    assert!(
        matches!(saved, Err(EngineError::DraftTooLarge)),
        "{saved:?}"
    );
    let sent = mac.engine.send_draft(mac.mailbox, draft).await;
    assert!(sent.is_err());
    assert_eq!(state().place, DraftPlace::Here);
    assert_eq!(phone.shows(), texts(&[], &[]));

    type_in(&text).await;
    mac.engine.save_draft(mac.mailbox, draft).await.unwrap();
    mac.until_it_shows(&[&shown], &[]).await;
    phone.until_it_shows(&[&shown], &[]).await;
    let there = phone.open(mac.message_of(draft)).await;
    assert!(phone.files(there)[0].2 == most);
    phone.send(there).await;
    phone.until_it_shows(&[], &[&shown]).await;
    office.hand_over().await;
    assert_eq!(office.deliveries().await[0].1, "handed_over");
}

/// What a message to answer holds as its own picture.
const PICTURE: &[u8] = b"a picture";

/// It shows in the Thread it answers from the start, on both Devices, and stays there once sent. The
/// original is Answered on both, and whoever gets the reply has the quote and its picture.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_reply_stays_in_the_thread_it_answers_and_marks_that_answered(db: PgPool) {
    let office = Office::open(&db).await;
    let (mac, phone) = (office.device("mac").await, office.device("phone").await);
    let original = office.asked_to_lunch(&[&mac, &phone]).await;
    // To one of the Mailbox's Addresses that isn't its primary one, and to somebody else.
    assert!(
        mac.store
            .can_reply_to_everyone(mac.mailbox, original.id)
            .unwrap()
    );
    let draft = Uuid::now_v7();
    let mut content = mac.reply(draft, &original).await;
    assert_eq!(
        content.to,
        "Ada Lovelace <ada@example.org>, bob@example.org"
    );
    assert_eq!((&*content.cc, &*content.subject), ("", "Re: Lunch"));

    content.text = "Yes.".into();
    mac.type_content(draft, content).await;
    mac.engine.save_draft(mac.mailbox, draft).await.unwrap();
    for device in [&mac, &phone] {
        device.until_it_shows(&["Yes."], &[]).await;
        let thread = device.store.thread(device.mailbox, original.thread_id);
        assert_eq!(thread.unwrap().len(), 2);
        // The picture it quotes is no attachment.
        assert_eq!(device.messages(LabelRole::Drafts)[0].attachments, []);
    }

    mac.send(draft).await;
    for device in [&mac, &phone] {
        device.until_it_shows(&[], &["Yes."]).await;
        let sent = device.messages(LabelRole::Sent).remove(0);
        assert_eq!(sent.thread_id, original.thread_id);
        device.until_answered(&original).await;
    }
    office.hand_over().await;
    let handed = office.handed();
    assert_eq!(handed.len(), 1);
    assert_eq!(handed[0].recipients, ["ada@example.org", "bob@example.org"]);
    let raw = handed[0].message.as_bytes();
    let parsed = posthouse_mime::parse(raw);
    assert_eq!(parsed.in_reply_to, ["<lunch@example.org>"]);
    assert_eq!(parsed.references, ["<lunch@example.org>"]);
    let shown = posthouse_mime::body(raw);
    let posthouse_mime::BodyText::Html(html) = shown.text else {
        panic!("it has no HTML");
    };
    assert!(html.contains("<p style=\"color:red\">Lunch?</p>"), "{html}");
    let parts: Vec<&String> = shown.content_ids.values().collect();
    assert_eq!(parts.len(), 1);
    assert_eq!(
        posthouse_mime::decode_part(raw, parts[0]).unwrap().body,
        PICTURE
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_reply_begun_on_one_device_is_sent_from_another_and_still_answers(db: PgPool) {
    let office = Office::open(&db).await;
    let (mac, phone) = (office.device("mac").await, office.device("phone").await);
    let original = office.asked_to_lunch(&[&mac, &phone]).await;
    let draft = Uuid::now_v7();
    let mut content = mac.reply(draft, &original).await;
    content.text = "Yes.".into();
    mac.type_content(draft, content.clone()).await;
    mac.engine.save_draft(mac.mailbox, draft).await.unwrap();
    phone.until_it_shows(&["Yes."], &[]).await;

    let message = phone.messages(LabelRole::Drafts).remove(0).id;
    let opened = phone
        .engine
        .open_draft(phone.mailbox, message)
        .await
        .unwrap();
    assert_eq!(opened.content, content);
    let quote = opened.quote.unwrap();
    assert!(quote.html.contains("Lunch?"));
    let picture = phone.engine.part(phone.mailbox, opened.id, "1".into());
    assert_eq!(picture.await.unwrap().bytes, PICTURE);

    content.text = "Yes, at noon.".into();
    phone.type_content(opened.id, content).await;
    phone.send(opened.id).await;
    for device in [&mac, &phone] {
        device.until_it_shows(&[], &["Yes, at noon."]).await;
        device.until_answered(&original).await;
    }
    office.hand_over().await;
    assert!(office.handed()[0].message.contains("\r\n> Lunch?\r\n"));
}

/// The two are in Threads of their own, and the reply is in that of the one it answers.
#[sqlx::test(migrator = "MIGRATOR")]
async fn of_two_with_one_message_id_the_one_in_the_replys_thread_is_answered(db: PgPool) {
    answer_one_of_two(&db, "Dinner", 1).await;
}

/// The two are in one Thread, so only the Device that began the reply can tell them apart.
#[sqlx::test(migrator = "MIGRATOR")]
async fn neither_of_two_with_one_message_id_is_answered_by_a_guess(db: PgPool) {
    answer_one_of_two(&db, "Lunch", 0).await;
}

/// The original, and another with its Message-ID and this subject. One Device begins a reply to the
/// first and another sends it, which marks this many. Then the first Device sends one itself, and
/// just the original is Answered.
async fn answer_one_of_two(db: &PgPool, subject: &str, marked: usize) {
    let office = Office::open(db).await;
    let (mac, phone) = (office.device("mac").await, office.device("phone").await);
    let original = office.asked_to_lunch(&[&mac, &phone]).await;
    let raw = format!(
        "From: Eve <eve@example.org>\r\nTo: {ADDRESS}\r\nSubject: {subject}\r\n\
         Message-ID: <lunch@example.org>\r\nX-Rspamd-Action: no action\r\n\
         X-Spamd-Result: default: False [0.40 / 15.00];\r\n\r\nNot that one.\r\n"
    );
    let outcomes = Ingest::new(office.server.db.clone(), office.server.storage.clone())
        .deliver(Bytes::from(raw), &[ADDRESS.to_owned()])
        .await;
    assert_eq!(outcomes, [Outcome::Delivered]);
    for device in [&mac, &phone] {
        let has_both = || device.messages(LabelRole::Inbox).len() == 2;
        device.recorder.wait_for(has_both).await;
    }
    let answered = |device: &OnLine| -> Vec<Uuid> {
        let inbox = device.messages(LabelRole::Inbox).into_iter();
        inbox
            .filter(|message| message.flags.contains(&Flag::Answered))
            .map(|message| message.id)
            .collect()
    };

    let draft = Uuid::now_v7();
    let mut content = mac.reply(draft, &original).await;
    content.text = "Yes.".into();
    mac.type_content(draft, content.clone()).await;
    mac.engine.save_draft(mac.mailbox, draft).await.unwrap();
    phone.until_it_shows(&["Yes."], &[]).await;
    let there = phone.open(phone.messages(LabelRole::Drafts)[0].id).await;
    phone.send(there).await;
    for device in [&mac, &phone] {
        // The send marks it in the write that puts the reply under Sent.
        device.until_it_shows(&[], &["Yes."]).await;
    }
    let by_phone: Vec<Uuid> = std::iter::repeat_n(original.id, marked).collect();
    let on_server: Vec<Uuid> =
        sqlx::query_scalar("SELECT id FROM messages WHERE mailbox_id = $1 AND answered")
            .bind(office.mailbox)
            .fetch_all(&office.server.db)
            .await
            .unwrap();
    assert_eq!(on_server, by_phone);

    let own = Uuid::now_v7();
    mac.reply(own, &original).await;
    content.text = "At noon.".into();
    mac.type_content(own, content).await;
    mac.send(own).await;
    for device in [&mac, &phone] {
        device.until_it_shows(&[], &["At noon.", "Yes."]).await;
        device.until_answered(&original).await;
        assert_eq!(answered(device), [original.id]);
    }
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_reply_edited_on_two_devices_is_two_with_their_quotes(db: PgPool) {
    let office = Office::open(&db).await;
    let (mac, phone) = (office.device("mac").await, office.device("phone").await);
    let original = office.asked_to_lunch(&[&mac, &phone]).await;
    let draft = Uuid::now_v7();
    let mut content = mac.reply(draft, &original).await;
    content.text = "Yes.".into();
    mac.type_content(draft, content.clone()).await;
    mac.engine.save_draft(mac.mailbox, draft).await.unwrap();
    phone.until_it_shows(&["Yes."], &[]).await;
    let there = phone.open(phone.messages(LabelRole::Drafts)[0].id).await;

    mac.line.cut();
    content.text = "Theirs".into();
    phone.type_content(there, content.clone()).await;
    phone.engine.save_draft(phone.mailbox, there).await.unwrap();
    phone.until_it_shows(&["Theirs"], &[]).await;
    content.text = "Mine".into();
    mac.type_content(draft, content).await;
    mac.engine.save_draft(mac.mailbox, draft).await.unwrap();
    mac.come_back();

    let third = office.device("third").await;
    for device in [&mac, &phone, &third] {
        device.until_it_shows(&["Mine", "Theirs"], &[]).await;
        for message in device.messages(LabelRole::Drafts) {
            assert_eq!(message.thread_id, original.thread_id);
            let opening = device.engine.open_draft(device.mailbox, message.id);
            let opened = opening.await.unwrap();
            let picture = device.engine.part(device.mailbox, opened.id, "1".into());
            assert_eq!(picture.await.unwrap().bytes, PICTURE);
            assert!(opened.quote.unwrap().html.contains("Lunch?"));
        }
    }
}

/// Begun on one Device, and opened again and sent from another, to somebody else's Mailbox. What
/// arrives there has the quote with its picture, and both files.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_forward_with_files_reaches_another_person_in_a_thread_of_its_own(db: PgPool) {
    let office = Office::open(&db).await;
    let (mac, phone) = (office.device("mac").await, office.device("phone").await);
    let eve = office.somebody_else().await;
    let plans: Vec<u8> = (0..1_500_000_u32).map(|n| (n % 251) as u8).collect();
    let original = office.sent_plans(&plans, &[&mac, &phone]).await;
    assert_eq!(mac.here(&original), [""; 0]);

    let draft = Uuid::now_v7();
    let begun = mac.forward(draft, &original).await;
    let expected = DraftContent {
        subject: "Fwd: Plans".into(),
        ..DraftContent::default()
    };
    assert_eq!(begun.content, expected);
    let header = "---------- Forwarded message ----------\n\
        From: Ada Lovelace <ada@example.org>\nDate: 4 Dec 2026 at 09:00\nSubject: Plans\n\
        To: Joel <joel@example.com>, bob@example.org\nCc: cat@example.org";
    assert_eq!(begun.quote.unwrap().attribution, header);
    let files = [
        ("plans.pdf".into(), "application/pdf".into(), plans.clone()),
        (
            "notes.txt".into(),
            "text/plain; charset=utf-8".into(),
            b"Notes".to_vec(),
        ),
    ];
    assert_eq!(mac.files(draft), files);
    let content = DraftContent {
        to: EVE.into(),
        ..begun.content
    };
    mac.type_content(draft, content.clone()).await;
    mac.engine.save_draft(mac.mailbox, draft).await.unwrap();
    // Nothing was typed, so a list shows what the original says.
    for device in [&mac, &phone] {
        device.until_it_shows(&["The plans."], &[]).await;
        let draft = device.messages(LabelRole::Drafts).remove(0);
        assert_eq!(draft.attachments.len(), 2);
        assert_ne!(draft.thread_id, original.thread_id);
    }

    let message = phone.messages(LabelRole::Drafts).remove(0).id;
    let opening = phone.engine.open_draft(phone.mailbox, message);
    let opened = opening.await.unwrap();
    assert_eq!(opened.content, content);
    assert_eq!(opened.quote.unwrap().attribution, header);
    assert_eq!(phone.files(opened.id), files);
    let content = DraftContent {
        text: "What do you think?".into(),
        ..content
    };
    phone.type_content(opened.id, content).await;
    phone.send(opened.id).await;
    for device in [&mac, &phone] {
        device.until_it_shows(&[], &["What do you think?"]).await;
        let sent = device.messages(LabelRole::Sent).remove(0);
        let thread = device.store.thread(device.mailbox, sent.thread_id).unwrap();
        assert_eq!(thread.len(), 1);
        let [original] = &device.messages(LabelRole::Inbox)[..] else {
            panic!("the original is where it was");
        };
        assert!(!original.flags.contains(&Flag::Answered));
    }
    let answered: i64 = sqlx::query_scalar("SELECT count(*) FROM messages WHERE answered")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(answered, 0);

    office.hand_over().await;
    let handed = office.handed();
    assert_eq!(
        (handed.len(), &handed[0].recipients[..]),
        (1, &[EVE.to_owned()][..])
    );
    let raw = format!(
        "X-Rspamd-Action: no action\r\nX-Spamd-Result: default: False [0.40 / 15.00];\r\n{}",
        handed[0].message
    );
    let parsed = posthouse_mime::parse(raw.as_bytes());
    assert_eq!((parsed.in_reply_to, parsed.references), (vec![], vec![]));
    office.deliver_raw(raw, EVE).await;
    let has_it = || !eve.messages(LabelRole::Inbox).is_empty();
    eve.recorder.wait_for(has_it).await;
    let came = eve.messages(LabelRole::Inbox).remove(0);
    assert_eq!(
        (&*came.subject, &*came.snippet),
        ("Fwd: Plans", "What do you think?")
    );
    let attached = eve.attached(&came).await;
    let bare = |(name, _, holds): &(String, String, Vec<u8>)| (name.clone(), holds.clone());
    assert!(attached.iter().map(bare).eq(files.iter().map(bare)));
    let body = eve.engine.body(eve.mailbox, came.id, false).await.unwrap();
    for said in ["From: Ada Lovelace", "The plans.", "posthouse-part://"] {
        assert!(body.html.contains(said), "{said}: {}", body.html);
    }
}

/// One Device can't reach the server for the files, and leaves nothing until it can. Taking a file
/// out is kept, wherever the draft is opened.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_forward_begins_once_the_connection_is_back_and_stays_without_a_file_taken_out(
    db: PgPool,
) {
    let office = Office::open(&db).await;
    let (mac, phone) = (office.device("mac").await, office.device("phone").await);
    let plans = vec![7; 1_500_000];
    let original = office.sent_plans(&plans, &[&mac, &phone]).await;
    mac.engine
        .body(mac.mailbox, original.id, false)
        .await
        .unwrap();
    let draft = Uuid::now_v7();
    mac.line.cut();
    let offline = mac
        .engine
        .begin_forward(mac.mailbox, draft, original.id, 0)
        .await;
    assert_eq!(offline.map(|_| ()), Err(EngineError::Offline));
    assert_eq!(mac.files(draft), []);
    mac.come_back();

    let begun = mac.forward(draft, &original).await;
    let taking_out = mac
        .engine
        .remove_file(mac.mailbox, draft, begun.files[0].id);
    taking_out.await.unwrap();
    mac.engine.save_draft(mac.mailbox, draft).await.unwrap();
    phone.until_it_shows(&["The plans."], &[]).await;
    let there = phone.open(phone.messages(LabelRole::Drafts)[0].id).await;
    let names: Vec<String> = phone.files(there).into_iter().map(|file| file.0).collect();
    assert_eq!(names, ["notes.txt"]);
}

/// Somebody else's Address, and what they sign in with.
const EVE: &str = "eve@elsewhere.example";

/// A server with a Mailbox that may send, and a stand-in for the outbound Postfix.
struct Office {
    server: Server,
    workspace: Uuid,
    mailbox: Uuid,
    kinds: Kinds,
    handed: Arc<Mutex<Vec<Handed>>>,
    dir: tempfile::TempDir,
}

/// The name and the address in the message's From, as a mail app reads them.
fn sender_of(message: &str) -> (Option<String>, String) {
    assert!(
        posthouse_mime::is_from_one_person(message.as_bytes()),
        "{message}"
    );
    let from = posthouse_mime::parse(message.as_bytes()).from.remove(0);
    (from.name, from.address)
}

impl Office {
    /// Signs Joel in on the website, and returns the cookie that says so.
    async fn website_session(&self) -> String {
        let form = [("address", SIGN_IN_ADDRESS), ("password", PASSWORD)];
        let answer = self.server.submit("/sign-in", &form, "").await;
        let cookie = answer.lines().find_map(|line| {
            let (name, value) = line.split_once(": ")?;
            let is_cookie = name.eq_ignore_ascii_case("set-cookie");
            is_cookie.then(|| value.split(';').next().unwrap().to_owned())
        });
        cookie.unwrap_or_else(|| panic!("no session: {answer}"))
    }

    /// Names the Mailbox on the website, as Joel.
    async fn name(&self, session: &str, name: &str) {
        let path = format!("/mailboxes/{}", self.mailbox);
        let answer = self.server.submit(&path, &[("name", name)], session).await;
        assert!(answer.starts_with("HTTP/1.1 303 "), "{answer}");
    }

    async fn until_deliveries(&self, count: usize) {
        let waiting = async {
            while self.deliveries().await.len() < count {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        let made = tokio::time::timeout(PATIENCE, waiting).await;
        made.expect("not all were sent");
    }

    async fn open(db: &PgPool) -> Office {
        let mailbox = mailbox_at(db, ADDRESS).await;
        let server = serve(db).await;
        let conn = &mut setup(db).await;
        sqlx::query(
            "WITH bumped AS (
                 UPDATE mailboxes SET version = version + 1 WHERE id = $1 RETURNING version
             )
             INSERT INTO labels (mailbox_id, version, name, role)
             SELECT $1, version, 'Sent', 'sent' FROM bumped",
        )
        .bind(mailbox)
        .execute(&mut *conn)
        .await
        .unwrap();
        let (workspace, domain): (Uuid, Uuid) =
            sqlx::query_as("SELECT workspace_id, id FROM domains")
                .fetch_one(&mut *conn)
                .await
                .unwrap();
        // The keys it signs with.
        let publishing = dkim::kinds(
            Kinds::default(),
            &Dkim {
                publisher: Arc::new(dkim::Logged),
                master_key: MasterKey::local(),
            },
        );
        jobs::queue(conn, dkim::publish_job(domain)).await.unwrap();
        let published = jobs::run_next(db, &publishing).await.unwrap();
        assert!(matches!(published, Some(Ran::Finished(_))));
        // It has the Domain checked, and nothing plays the DNS here.
        sqlx::query("DELETE FROM jobs")
            .execute(&mut *conn)
            .await
            .unwrap();

        let handed = Arc::<Mutex<Vec<Handed>>>::default();
        let edge = Edge {
            outbound: Outbound::at(&postfix(handed.clone()).await.to_string()),
            // Nothing listens at port 1.
            rspamd: Rspamd::at("127.0.0.1:1").unwrap(),
        };
        let office = Office {
            kinds: deliver::kinds(Kinds::default(), db, &server.storage, &edge),
            server,
            workspace,
            mailbox,
            handed,
            dir: tempfile::tempdir().unwrap(),
        };
        office.stage("sending_ready").await;
        sending::turn_on(db, "tests").await.unwrap();
        office.allow().await;
        office
    }

    async fn allow(&self) {
        let allowed = sending::allow(&self.server.db, self.workspace, "tests").await;
        assert!(allowed.unwrap().is_some());
    }

    async fn stage(&self, stage: &str) {
        sqlx::query("UPDATE domains SET stage = $1, dbl_clean_at = now()")
            .bind(stage)
            .execute(&mut setup(&self.server.db).await)
            .await
            .unwrap();
    }

    /// Another of Joel's Devices, synced, with a line of its own to the server.
    async fn device(&self, name: &str) -> OnLine {
        self.device_at(self.server.address, name).await
    }

    /// The same, where neither it nor the server says whether a draft's message went already. So to
    /// the server it is an app from before that, and the server is one from before that to it.
    async fn older_device(&self, name: &str) -> OnLine {
        self.device_at(self.server.unmarked, name).await
    }

    async fn device_at(&self, address: SocketAddr, name: &str) -> OnLine {
        let line = Line::to_address(address).await;
        let (engine, recorder) = signed_in_at(&line.url, self.dir.path().join(name)).await;
        OnLine {
            store: engine.store().unwrap(),
            engine,
            recorder,
            line,
            mailbox: self.mailbox,
        }
    }

    /// The Device after its app has quit and been opened again, still as cut off as it was.
    async fn relaunched(&self, name: &str, device: OnLine) -> OnLine {
        device.engine.stop().await;
        let tokens = device.recorder.tokens.lock().unwrap().clone().unwrap();
        let OnLine { line, mailbox, .. } = device;
        let (engine, recorder) = started(&line.url, self.dir.path().join(name), tokens);
        OnLine {
            store: engine.store().unwrap(),
            engine,
            recorder,
            line,
            mailbox,
        }
    }

    /// Two Devices that both have a draft with this text, and what the first calls it.
    async fn saved_draft(&self, text: &str) -> (OnLine, OnLine, Uuid) {
        let (mac, phone) = (self.device("mac").await, self.device("phone").await);
        let draft = Uuid::now_v7();
        mac.type_and_save(draft, text).await;
        for device in [&mac, &phone] {
            device.until_it_shows(&[text], &[]).await;
        }
        (mac, phone, draft)
    }

    /// Two Devices, once the first was told that the server wouldn't send "hello", and why. It is
    /// a draft on both, and opens as the draft returned.
    async fn refused(&self, why: &str) -> (OnLine, OnLine, Uuid) {
        let (mac, phone) = (self.device("mac").await, self.device("phone").await);
        let draft = mac.write("hello").await;
        mac.send(draft).await;

        assert_eq!(mac.told(why, "hello").await, draft);
        for device in [&mac, &phone] {
            device.until_it_shows(&["hello"], &[]).await;
        }
        assert_eq!(mac.open(mac.message_of(draft)).await, draft);
        assert_eq!(self.deliveries().await, []);
        (mac, phone, draft)
    }

    /// Mail that asks something, to another Address of the Mailbox and to somebody else, once these
    /// Devices have it.
    async fn asked_to_lunch(&self, devices: &[&OnLine]) -> Message {
        sqlx::query(
            "INSERT INTO addresses (workspace_id, domain_id, mailbox_id, local_part)
             SELECT workspace_id, domain_id, mailbox_id, 'shop' FROM addresses
             WHERE mailbox_id = $1 AND is_primary",
        )
        .bind(self.mailbox)
        .execute(&mut setup(&self.server.db).await)
        .await
        .unwrap();
        for device in devices {
            let knows = || device.store.mailboxes().unwrap()[0].addresses.len() == 2;
            device.engine.refresh_mailboxes();
            device.recorder.wait_for(knows).await;
        }
        let shop = ADDRESS.replace("joel", "shop");
        let raw = format!(
            "From: Ada Lovelace <ada@example.org>\r\n\
             To: Shop <{shop}>, bob@example.org\r\n\
             Subject: Lunch\r\n\
             Message-ID: <lunch@example.org>\r\n\
             Date: Fri, 04 Dec 2026 09:00:00 +0000\r\n\
             X-Rspamd-Action: no action\r\n\
             X-Spamd-Result: default: False [0.40 / 15.00];\r\n\
             Content-Type: multipart/related; boundary=b\r\n\r\n\
             --b\r\nContent-Type: text/html\r\n\r\n\
             <style>p{{color:red}}</style><p>Lunch?</p><img src=\"cid:a\">\r\n\
             --b\r\nContent-Type: image/png\r\nContent-ID: <a>\r\n\r\n\
             a picture\r\n--b--\r\n"
        );
        let outcomes = Ingest::new(self.server.db.clone(), self.server.storage.clone())
            .deliver(Bytes::from(raw), &[shop])
            .await;
        assert_eq!(outcomes, [Outcome::Delivered]);
        for device in devices {
            let has_it = || !device.messages(LabelRole::Inbox).is_empty();
            device.recorder.wait_for(has_it).await;
        }
        devices[0].messages(LabelRole::Inbox).remove(0)
    }

    /// A Device of somebody else, whose Mailbox is in another Workspace.
    async fn somebody_else(&self) -> OnLine {
        let conn = &mut setup(&self.server.db).await;
        let user: Uuid = sqlx::query_scalar(
            "INSERT INTO users (sign_in_address, password_hash) VALUES ($1, $2) RETURNING id",
        )
        .bind(EVE)
        .bind(password::hash_password(PASSWORD).await)
        .fetch_one(&mut *conn)
        .await
        .unwrap();
        let mailbox = mailbox_for(conn, user, "Elsewhere", EVE).await;
        let line = Line::to(&self.server).await;
        let dir = self.dir.path().join("eve");
        let (engine, recorder) = signed_in_as(EVE, &line.url, dir).await;
        OnLine {
            store: engine.store().unwrap(),
            engine,
            recorder,
            line,
            mailbox,
        }
    }

    async fn deliver_raw(&self, raw: String, to: &str) {
        let outcomes = Ingest::new(self.server.db.clone(), self.server.storage.clone())
            .deliver(Bytes::from(raw), &[to.to_owned()])
            .await;
        assert_eq!(outcomes, [Outcome::Delivered]);
    }

    /// Mail that has a picture in its text and two files, of which the first holds this, once these
    /// Devices have it.
    async fn sent_plans(&self, plans: &[u8], devices: &[&OnLine]) -> Message {
        let mut encoded = Vec::new();
        posthouse_mime::encode_lines(plans, &mut encoded);
        let encoded = String::from_utf8(encoded).unwrap();
        let raw = format!(
            "From: Ada Lovelace <ada@example.org>\r\n\
             To: Joel <{ADDRESS}>, bob@example.org\r\n\
             Cc: cat@example.org\r\n\
             Subject: Plans\r\n\
             Message-ID: <plans@example.org>\r\n\
             Date: Fri, 04 Dec 2026 09:00:00 +0000\r\n\
             X-Rspamd-Action: no action\r\n\
             X-Spamd-Result: default: False [0.40 / 15.00];\r\n\
             Content-Type: multipart/mixed; boundary=m\r\n\r\n\
             --m\r\nContent-Type: multipart/related; boundary=b\r\n\r\n\
             --b\r\nContent-Type: text/html\r\n\r\n\
             <p>The plans.</p><img src=\"cid:a\">\r\n\
             --b\r\nContent-Type: image/png\r\nContent-ID: <a>\r\n\r\n\
             a picture\r\n--b--\r\n\
             --m\r\nContent-Type: application/pdf; name=plans.pdf\r\n\
             Content-Transfer-Encoding: base64\r\n\r\n{encoded}\r\n\
             --m\r\nContent-Type: text/plain; charset=utf-8\r\n\
             Content-Disposition: attachment; filename=notes.txt\r\n\r\nNotes\r\n--m--\r\n"
        );
        self.deliver_raw(raw, ADDRESS).await;
        for device in devices {
            let has_it = || !device.messages(LabelRole::Inbox).is_empty();
            device.recorder.wait_for(has_it).await;
        }
        devices[0].messages(LabelRole::Inbox).remove(0)
    }

    /// Marks a draft as one whose message went already, as a save asked for again does once the
    /// draft it was for has been sent (crates/server/tests/sent_already.rs).
    async fn mark(&self, message: Uuid) {
        let marked = sqlx::query(
            "WITH bumped AS (
                 UPDATE mailboxes SET version = version + 1 WHERE id = $1 RETURNING version
             )
             UPDATE messages m SET was_sent = true, version = bumped.version
             FROM bumped WHERE m.mailbox_id = $1 AND m.id = $2",
        )
        .bind(self.mailbox)
        .bind(message)
        .execute(&mut setup(&self.server.db).await)
        .await
        .unwrap();
        assert_eq!(marked.rows_affected(), 1);
    }

    /// Runs every job that is due.
    async fn hand_over(&self) {
        while let Some(ran) = jobs::run_next(&self.server.db, &self.kinds).await.unwrap() {
            assert!(matches!(ran, Ran::Finished(_)), "{ran:?}");
        }
    }

    /// What Postfix was given.
    fn handed(&self) -> Vec<Handed> {
        self.handed.lock().unwrap().clone()
    }

    /// Brings the server Postfix's report that this recipient of the one Delivery doesn't exist, by
    /// the way that only Postfix has.
    async fn report_unknown(&self, address: &str) {
        let delivery: Uuid = sqlx::query_scalar("SELECT id FROM deliveries")
            .fetch_one(&self.server.db)
            .await
            .unwrap();
        let report = format!(
            "From: Mail Delivery System <MAILER-DAEMON@out.posthouse.test>\r\n\
             Subject: Undelivered Mail Returned to Sender\r\n\
             Content-Type: multipart/report; report-type=delivery-status; boundary=r\r\n\r\n\
             --r\r\nContent-Type: text/plain\r\n\r\nIt failed.\r\n\r\n\
             <{address}>: host mx.example.org[192.0.2.1] said: 550 5.1.1 No such address (in\r\n    \
             reply to RCPT TO command)\r\n\r\n\
             --r\r\nContent-Type: message/delivery-status\r\n\r\n\
             Reporting-MTA: dns; out.posthouse.test\r\nOriginal-Envelope-Id: {delivery}:1\r\n\r\n\
             Final-Recipient: rfc822; {address}\r\nAction: failed\r\nStatus: 5.1.1\r\n\
             Diagnostic-Code: smtp; 550 5.1.1 No such address\r\n--r--\r\n"
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let at = listener.local_addr().unwrap();
        let (_stop, stopping) = watch::channel(false);
        let reports = Reports::new(self.server.db.clone(), self.server.storage.clone());
        tokio::spawn(Lmtp::for_reports(reports).serve(listener, stopping));
        let mut stream = TcpStream::connect(at).await.unwrap();
        let said = format!(
            "LHLO out.test\r\nMAIL FROM:<>\r\nRCPT TO:<{ADDRESS}>\r\nDATA\r\n{report}.\r\nQUIT\r\n"
        );
        stream.write_all(said.as_bytes()).await.unwrap();
        let mut replies = String::new();
        stream.read_to_string(&mut replies).await.unwrap();
        assert!(replies.contains("250 2.0.0 Delivered"), "{replies}");
    }

    /// Each Delivery's Message and state.
    async fn deliveries(&self) -> Vec<(Uuid, String)> {
        sqlx::query_as("SELECT message_id, state FROM deliveries ORDER BY created_at")
            .fetch_all(&self.server.db)
            .await
            .unwrap()
    }

    /// There is one Delivery, and once every job has run, Postfix has one copy, which says this.
    async fn assert_went_once(&self, text: &str) {
        self.hand_over().await;
        let deliveries = self.deliveries().await;
        assert_eq!(deliveries.len(), 1, "{deliveries:?}");
        assert_eq!(deliveries[0].1, "handed_over");
        let handed = self.handed();
        assert_eq!(handed.len(), 1);
        let (_, body) = handed[0].message.split_once("\r\n\r\n").unwrap();
        assert_eq!(body.trim_end(), text);
    }

    /// Restores the server from a backup made before the draft was sent, or before it was saved.
    async fn restore(&self, has_draft: bool) {
        let mut restore = self.server.db.begin().await.unwrap();
        let undo: &[&'static str] = if has_draft {
            &[
                "UPDATE message_labels c SET label_id = d.id FROM labels d, labels s
               WHERE d.mailbox_id = c.mailbox_id AND d.role = 'drafts'
                 AND s.id = c.label_id AND s.role = 'sent'",
            ]
        } else {
            &[
                "DELETE FROM message_labels",
                "DELETE FROM messages",
                "DELETE FROM threads",
                "DELETE FROM uploads",
            ]
        };
        let forget = [
            // No trigger runs, as none does in a restore.
            "SET LOCAL session_replication_role = replica",
            "DELETE FROM deliveries",
            "DELETE FROM action_results",
            "DELETE FROM jobs",
            "UPDATE histories SET timeline = timeline - 1",
        ];
        for sql in forget.iter().chain(undo) {
            sqlx::query(*sql).execute(&mut *restore).await.unwrap();
        }
        restore.commit().await.unwrap();
    }
}

/// A Device that can be cut off from the server.
struct OnLine {
    engine: Engine,
    recorder: Arc<Recorder>,
    store: Arc<Store>,
    line: Line,
    mailbox: Uuid,
}

impl OnLine {
    /// Begins a draft that can be sent, and returns what to call it.
    async fn write(&self, text: &str) -> Uuid {
        let draft = Uuid::now_v7();
        self.type_in(draft, text).await;
        draft
    }

    async fn type_in(&self, draft: Uuid, text: &str) {
        let written = self.engine.write_draft(self.mailbox, draft, letter(text));
        written.await.unwrap();
    }

    async fn type_and_save(&self, draft: Uuid, text: &str) {
        self.type_in(draft, text).await;
        self.engine.save_draft(self.mailbox, draft).await.unwrap();
    }

    /// Begins a reply to everyone, and returns what it says.
    async fn reply(&self, draft: Uuid, original: &Message) -> DraftContent {
        let to = ReplyTo::Everyone;
        let begin = self
            .engine
            .begin_reply(self.mailbox, draft, original.id, to, 0);
        let begun = begin.await.unwrap();
        assert!(
            begun
                .quote
                .unwrap()
                .attribution
                .starts_with("On 4 Dec 2026 at 09:00, Ada")
        );
        begun.content
    }

    async fn forward(&self, draft: Uuid, original: &Message) -> OpenDraft {
        let forwarding = self
            .engine
            .begin_forward(self.mailbox, draft, original.id, 0);
        forwarding.await.unwrap()
    }

    async fn type_content(&self, draft: Uuid, content: DraftContent) {
        let written = self.engine.write_draft(self.mailbox, draft, content);
        written.await.unwrap();
    }

    async fn until_named(&self, name: &str) {
        let is_named = || self.store.mailboxes().unwrap()[0].name.as_deref() == Some(name);
        self.recorder.wait_for(is_named).await;
    }

    async fn until_answered(&self, original: &Message) {
        let is_answered = || {
            let thread = self.store.thread(self.mailbox, original.thread_id).unwrap();
            let mut thread = thread.iter();
            let original = thread.find(|message| message.id == original.id).unwrap();
            original.flags.contains(&Flag::Answered)
        };
        self.recorder.wait_for(is_answered).await;
    }

    async fn attach(
        &self,
        draft: Uuid,
        (name, kind, holds): (&str, &str, &[u8]),
    ) -> Result<AttachedFile, EngineError> {
        let source = FileSource::Bytes(holds.to_vec());
        let attaching =
            self.engine
                .attach_file(self.mailbox, draft, name.into(), kind.into(), source);
        attaching.await
    }

    /// The name and type of each file of the draft, and what it holds.
    fn files(&self, draft: Uuid) -> Vec<(String, String, Vec<u8>)> {
        let files = self.store.draft_files(self.mailbox, draft).unwrap();
        let files = files.into_iter().map(|file| {
            let path = self.store.file_path(self.mailbox, draft, file.id).unwrap();
            let holds = std::fs::read(path.unwrap()).unwrap();
            (file.name, file.content_type, holds)
        });
        files.collect()
    }

    /// Each attachment of the Message, as the app gets it: its name, its type and what it holds.
    async fn attached(&self, message: &Message) -> Vec<(String, String, Vec<u8>)> {
        let dir = tempfile::tempdir().unwrap();
        let mut came = Vec::new();
        for about in message.attachments.clone() {
            let to = dir.path().join(&about.part);
            let id = self.id(message, &about.part);
            let copy = self.engine.copy_attachment(id, to.clone());
            copy.await.unwrap();
            let holds = std::fs::read(to).unwrap();
            assert_eq!(about.size, holds.len() as i64);
            came.push((about.filename.unwrap(), about.content_type, holds));
        }
        came
    }

    /// Which of them are on the Device.
    fn here(&self, message: &Message) -> Vec<String> {
        let here = self
            .engine
            .attachments_here(self.mailbox, message.id, &message.raw);
        here.unwrap()
    }

    fn id(&self, message: &Message, part: &str) -> AttachmentId {
        AttachmentId {
            mailbox_id: self.mailbox,
            message_id: message.id,
            raw: message.raw.clone(),
            part: part.to_owned(),
        }
    }

    async fn send(&self, draft: Uuid) {
        self.engine.send_draft(self.mailbox, draft).await.unwrap();
    }

    /// Send asks first, since the message went already.
    async fn assert_asks(&self, draft: Uuid) {
        let asked = self.engine.send_draft(self.mailbox, draft).await;
        let asks = Err(EngineError::SendRefused(SendRefusal::AlreadySent));
        assert_eq!(asked, asks);
    }

    async fn say_yes(&self, draft: Uuid) {
        let sending = self.engine.send_draft_again(self.mailbox, draft);
        sending.await.unwrap();
    }

    /// Waits until the one draft here is as the server says: whether its message went already.
    async fn until_marked(&self, is_marked: bool) {
        let marks = || -> Vec<Option<bool>> {
            let drafts = self.messages(LabelRole::Drafts).into_iter();
            drafts.map(|draft| draft.was_sent).collect()
        };
        let is_so = || marks() == [Some(is_marked)];
        self.recorder.wait_for(is_so).await;
    }

    /// Opens the draft that this Message is, and returns what to call it.
    async fn open(&self, message: Uuid) -> Uuid {
        let opened = self.engine.open_draft(self.mailbox, message).await;
        opened.unwrap().id
    }

    /// The Message that the draft is.
    fn message_of(&self, draft: Uuid) -> Uuid {
        let state = self.store.draft_state(self.mailbox, draft).unwrap();
        state.unwrap().message_id
    }

    fn label(&self, role: LabelRole) -> Uuid {
        let labels = self.store.labels(self.mailbox).unwrap();
        labels.iter().find(|l| l.role == Some(role)).unwrap().id
    }

    async fn change_labels(&self, message: Uuid, add: &[Uuid], remove: &[Uuid]) {
        let change = LabelChange {
            message_ids: vec![message],
            add: add.to_vec(),
            remove: remove.to_vec(),
        };
        let changing = self.engine.change_labels(self.mailbox, vec![change], None);
        assert_eq!(changing.await.unwrap().changes.len(), 1);
    }

    /// The Messages listed under this Label.
    fn messages(&self, role: LabelRole) -> Vec<Message> {
        let label_id = self.label(role);
        let view = View {
            mailbox_id: self.mailbox,
            label_id,
        };
        let rows = self.store.rows(view, 0, 10).unwrap().into_iter();
        rows.flat_map(|row| self.store.thread(self.mailbox, row.thread_id).unwrap())
            .filter(|message| message.labels.contains(&label_id))
            .collect()
    }

    /// The texts under Drafts and under Sent, each in order.
    fn shows(&self) -> [Vec<String>; 2] {
        [LabelRole::Drafts, LabelRole::Sent].map(|role| {
            let messages = self.messages(role).into_iter();
            let mut texts: Vec<_> = messages.map(|message| message.snippet).collect();
            texts.sort();
            texts
        })
    }

    /// Waits until the server has all that was done here, and these are what it shows.
    async fn until_it_shows(&self, drafts: &[&str], sent: &[&str]) {
        let wanted = (vec![], texts(drafts, sent));
        let shown = || (self.store.mailboxes_waiting().unwrap(), self.shows());
        let waiting = async {
            while shown() != wanted {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        if tokio::time::timeout(PATIENCE, waiting).await.is_err() {
            let warnings = self.recorder.warnings.lock().unwrap();
            assert_eq!(shown(), wanted, "{warnings:#?}");
        }
    }

    /// Waits until the person is told that a draft with this text wasn't sent, checks that it is
    /// for this reason, and returns the draft that has the text.
    async fn told(&self, why: &str, text: &str) -> Uuid {
        let dropped = || self.store.dropped_actions().unwrap();
        let waiting = async {
            while dropped().is_empty() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        let told = tokio::time::timeout(PATIENCE, waiting).await;
        told.expect("nobody was told");
        let mut dropped = dropped();
        assert_eq!(dropped.len(), 1, "{dropped:?}");
        let dropped = dropped.remove(0);
        assert!(matches!(dropped.change, Change::Send { .. }));
        let DropReason::Rejected(problem) = &dropped.reason else {
            panic!("{dropped:?}")
        };
        assert_eq!(problem.name(), Some(why));
        let draft = dropped.draft.unwrap();
        assert_eq!(draft.content, letter(text));
        draft.id
    }

    fn come_back(&self) {
        self.line.is_up.send_replace(true);
        self.engine.network_changed();
    }
}

/// A draft that can be sent.
fn letter(text: &str) -> DraftContent {
    DraftContent {
        to: "Ada <ada@example.org>".into(),
        bcc: "secret@example.org".into(),
        subject: format!("About {text}"),
        text: text.into(),
        ..DraftContent::default()
    }
}

/// As [`OnLine::shows`] gives them.
fn texts(drafts: &[&str], sent: &[&str]) -> [Vec<String>; 2] {
    [drafts, sent].map(|texts| texts.iter().map(|text| (*text).to_owned()).collect())
}

/// What a Device reaches the server through.
struct Line {
    url: String,
    is_up: watch::Sender<bool>,
}

impl Line {
    async fn to(server: &Server) -> Line {
        Line::to_address(server.address).await
    }

    async fn to_address(far: SocketAddr) -> Line {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let is_up = watch::Sender::new(true);
        let up = is_up.subscribe();
        tokio::spawn(async move {
            while let Ok((mut near, _)) = listener.accept().await {
                let mut up = up.clone();
                if !*up.borrow() {
                    continue;
                }
                tokio::spawn(async move {
                    let mut far = TcpStream::connect(far).await.unwrap();
                    let cut = async { drop(up.wait_for(|is_up| !is_up).await) };
                    tokio::select! {
                        _ = tokio::io::copy_bidirectional(&mut near, &mut far) => {}
                        () = cut => {}
                    }
                });
            }
        });
        Line { url, is_up }
    }

    /// Ends every connection, and refuses more until the Device is back.
    fn cut(&self) {
        self.is_up.send_replace(false);
    }

    async fn until_cut(&self) {
        let mut up = self.is_up.subscribe();
        let cut = tokio::time::timeout(PATIENCE, up.wait_for(|is_up| !is_up)).await;
        drop(cut.expect("it was never cut").unwrap());
    }
}

/// What is lost as a line is cut.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Lost {
    /// The request, before the server has it.
    Request,
    /// The answer, once the server has done what was asked.
    Answer,
}

/// The sends that reach the server, and what becomes of the next.
#[derive(Default)]
struct Sends {
    heard: AtomicUsize,
    /// Which part of it is lost, and the line that is cut.
    losing: Mutex<Option<(Lost, watch::Sender<bool>)>>,
    /// The `Content-Range` of each part of a raw message that was sent.
    parts: Mutex<Vec<String>>,
    /// How many more parts are answered before the line is cut, and that line.
    cutting: Mutex<Option<(usize, watch::Sender<bool>)>>,
    /// The `Range` of each download of an attachment, empty for the whole.
    ranges: Mutex<Vec<String>>,
    /// How many bytes of the next are answered before the line is cut, and that line.
    cutting_parts: Mutex<Option<(usize, watch::Sender<bool>)>>,
}

/// Takes out what a save and a Message say of whether a draft's message went already, on the way
/// there and back, and the name of each Mailbox.
async fn without_marks(mut request: Request, next: Next) -> Response {
    let path = request.uri().path().to_owned();
    // Or the answer comes compressed.
    request.headers_mut().remove("accept-encoding");
    let request = match path.ends_with("/actions") {
        true => {
            let (mut parts, body) = request.into_parts();
            parts.headers.remove("content-length");
            Request::from_parts(parts, unmarked(body, "/actions").await)
        }
        false => request,
    };
    let answer = next.run(request).await;
    let list = match path.rsplit('/').next() {
        Some("messages" | "changes") => "/messages",
        Some("me") => "/mailboxes",
        _ => return answer,
    };
    let (mut parts, body) = answer.into_parts();
    parts.headers.remove("content-length");
    Response::from_parts(parts, unmarked(body, list).await)
}

/// The JSON without the marks of the objects in the list at this pointer, or their names if they
/// are Mailboxes.
async fn unmarked(body: axum::body::Body, list: &str) -> axum::body::Body {
    let body = to_bytes(body, usize::MAX).await.unwrap();
    let mut json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    // A problem has no list.
    let listed = json.pointer_mut(list).and_then(|list| list.as_array_mut());
    for object in listed.into_iter().flatten() {
        let object = object.as_object_mut().unwrap();
        object.remove("was_sent");
        object.remove("may_repeat");
        if list == "/mailboxes" {
            object.remove("name");
        }
    }
    json.to_string().into()
}

/// Notes the download of an attachment, and cuts it off if a test asked for that.
async fn cut_part(sends: &Sends, request: Request, next: Next) -> Response {
    let range = request.headers().get("range");
    let range = range.map_or(String::new(), |range| range.to_str().unwrap().to_owned());
    sends.ranges.lock().unwrap().push(range);
    let answer = next.run(request).await;
    let Some((most, is_up)) = sends.cutting_parts.lock().unwrap().take() else {
        return answer;
    };
    let (parts, body) = answer.into_parts();
    let body = to_bytes(body, usize::MAX).await.unwrap();
    let first = futures::stream::iter([Ok::<_, std::io::Error>(body.slice(..most))]);
    let cut = futures::stream::once(async move {
        // Once what went before is through.
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        is_up.send_replace(false);
        std::future::pending().await
    });
    let body = futures::StreamExt::chain(first, cut);
    Response::from_parts(parts, axum::body::Body::from_stream(body))
}

/// Notes each part of an upload, and loses the answer to one if a test asked for that.
async fn lose_part(sends: &Sends, request: Request, next: Next) -> Response {
    let range = request.headers().get("content-range");
    let range = range.map_or(String::new(), |range| range.to_str().unwrap().to_owned());
    sends.parts.lock().unwrap().push(range);
    let answer = next.run(request).await;
    let is_up = {
        let mut cutting = sends.cutting.lock().unwrap();
        match &mut *cutting {
            Some((0, _)) => cutting.take().map(|(_, is_up)| is_up),
            Some((left, _)) => {
                *left -= 1;
                None
            }
            None => None,
        }
    };
    let Some(is_up) = is_up else {
        return answer;
    };
    is_up.send_replace(false);
    std::future::pending().await
}

/// Counts each `send`, and loses the next if a test asked for that.
async fn lose(State(sends): State<Arc<Sends>>, request: Request, next: Next) -> Response {
    if request.method() == Method::PUT && request.uri().path().contains("/raw/") {
        return lose_part(&sends, request, next).await;
    }
    if request.uri().path().contains("/parts/") {
        return cut_part(&sends, request, next).await;
    }
    if !request.uri().path().ends_with("/actions") {
        return next.run(request).await;
    }
    let (parts, body) = request.into_parts();
    let Ok(body) = to_bytes(body, usize::MAX).await else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let is_send = String::from_utf8_lossy(&body).contains(r#""type":"send""#);
    let request = Request::from_parts(parts, body.into());
    if !is_send {
        return next.run(request).await;
    }
    sends.heard.fetch_add(1, Ordering::Relaxed);
    let losing = sends.losing.lock().unwrap().take();
    let Some((lost, is_up)) = losing else {
        return next.run(request).await;
    };
    if lost == Lost::Answer {
        let answer = next.run(request).await;
        assert_eq!(answer.status(), StatusCode::OK);
    }
    is_up.send_replace(false);
    // Nothing is left to answer on.
    std::future::pending().await
}

/// A message the outbound Postfix was given.
#[derive(Clone, Debug)]
struct Handed {
    recipients: Vec<String>,
    message: String,
}

/// Plays the outbound Postfix, which takes every message, and returns where it listens.
async fn postfix(handed: Arc<Mutex<Vec<Handed>>>) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            take_message(stream, &handed).await.unwrap();
        }
    });
    address
}

/// One SMTP connection, which gives one message.
async fn take_message(stream: TcpStream, handed: &Mutex<Vec<Handed>>) -> std::io::Result<()> {
    let (read, mut write) = stream.into_split();
    let mut lines = BufReader::new(read).lines();
    write.write_all(b"220 out.test ESMTP\r\n").await?;
    let mut recipients = Vec::new();
    while let Some(line) = lines.next_line().await? {
        let reply: &[u8] = match line.split_once(':').unwrap_or((&line, "")) {
            ("QUIT", _) => break,
            ("RCPT TO", address) => {
                recipients.push(address.trim_matches(['<', '>']).to_owned());
                b"250 2.1.5 Ok\r\n"
            }
            ("DATA", _) => {
                write.write_all(b"354 Go ahead\r\n").await?;
                let mut message = String::new();
                while let Some(line) = lines.next_line().await?.filter(|line| line != ".") {
                    message.push_str(line.strip_prefix('.').unwrap_or(&line));
                    message.push_str("\r\n");
                }
                let recipients = std::mem::take(&mut recipients);
                handed.lock().unwrap().push(Handed {
                    recipients,
                    message,
                });
                b"250 2.0.0 Ok: queued as 4jtsmw4D7PzBYjv\r\n"
            }
            _ => b"250 2.0.0 Ok\r\n",
        };
        write.write_all(reply).await?;
    }
    Ok(())
}

fn app() -> AppVersion {
    AppVersion {
        platform: Platform::Mac,
        version: "1.4.0".into(),
        build: "212".into(),
    }
}

fn device() -> NewDevice {
    NewDevice {
        name: "Joel's MacBook Pro".into(),
        platform: Platform::Mac,
    }
}

/// The subjects of the Mailbox's Messages in its Inbox.
fn subjects(store: &Store, mailbox: Uuid) -> Vec<String> {
    let Some(inbox) = store
        .labels(mailbox)
        .unwrap()
        .into_iter()
        .find(|l| l.name == "Inbox")
    else {
        return Vec::new();
    };
    let view = View {
        mailbox_id: mailbox,
        label_id: inbox.id,
    };
    store
        .rows(view, 0, 100)
        .unwrap()
        .into_iter()
        .flat_map(|row| store.thread(mailbox, row.thread_id).unwrap())
        .map(|m| m.subject)
        .collect()
}

/// The observer, token store and logger.
#[derive(Default)]
struct Recorder {
    idle: Mutex<bool>,
    /// The warnings and errors logged, and any sign-out.
    warnings: Mutex<Vec<String>>,
    /// The last pair the engine had.
    tokens: Mutex<Option<TokenPair>>,
    changed: Notify,
}

impl Recorder {
    fn idle(&self) -> bool {
        *self.idle.lock().unwrap()
    }

    /// Waits until `done` holds, checking each time the engine reports
    /// something, for [`PATIENCE`] at most.
    async fn wait_for(&self, done: impl Fn() -> bool) {
        let waiting = async {
            loop {
                let changed = self.changed.notified();
                if done() {
                    return;
                }
                changed.await;
            }
        };
        tokio::time::timeout(PATIENCE, waiting)
            .await
            .expect("it never happened");
    }
}

impl Observer for Recorder {
    fn views_changed(&self, _: Vec<View>) {
        self.changed.notify_waiters();
    }
    fn status(&self, status: SyncStatus) {
        *self.idle.lock().unwrap() = status == SyncStatus::Idle;
        self.changed.notify_waiters();
    }
    fn actions_dropped(&self) {}
    fn signed_out(&self, reason: SignedOutReason) {
        let heard = format!("signed out: {reason:?}");
        self.warnings.lock().unwrap().push(heard);
        self.changed.notify_waiters();
    }
}

impl TokenStore for Recorder {
    fn save(&self, tokens: TokenPair) -> Result<(), TokenSaveError> {
        *self.tokens.lock().unwrap() = Some(tokens);
        Ok(())
    }
}

impl Logger for Recorder {
    fn log(&self, level: LogLevel, message: String) {
        self.warnings
            .lock()
            .unwrap()
            .push(format!("{level:?} {message}"));
    }
}

/// The server, serving on a loopback port until it is dropped, with its
/// Nudge listener running.
struct Server {
    url: String,
    address: SocketAddr,
    /// Where nothing is said of whether a draft's message went already, nor of a Mailbox's name.
    unmarked: SocketAddr,
    db: PgPool,
    storage: Storage,
    sends: Arc<Sends>,
    /// Where it keeps unfinished uploads.
    _uploads: tempfile::TempDir,
    _stop: watch::Sender<bool>,
    _turn: SemaphorePermit<'static>,
}

impl Server {
    /// Has the next `send` lose this, whoever it is from, as this line is cut.
    fn lose_next_send(&self, lost: Lost, line: &Line) {
        *self.sends.losing.lock().unwrap() = Some((lost, line.is_up.clone()));
    }

    /// Submits a form on the website, as a browser does from a page of its own. Returns the answer
    /// as it came.
    async fn submit(&self, path: &str, fields: &[(&str, &str)], session: &str) -> String {
        let encoded =
            |text: &str| -> String { text.bytes().map(|byte| format!("%{byte:02X}")).collect() };
        let fields = fields.iter();
        let fields = fields.map(|(name, value)| format!("{name}={}", encoded(value)));
        let body = fields.collect::<Vec<_>>().join("&");
        let origin = Settings::default().origin.origin().ascii_serialization();
        let request = format!(
            "POST {path} HTTP/1.1\r\nHost: {}\r\nOrigin: {origin}\r\nCookie: {session}\r\n\
             Content-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\n\
             Connection: close\r\n\r\n{body}",
            self.address,
            body.len()
        );
        let mut stream = TcpStream::connect(self.address).await.unwrap();
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).await.unwrap();
        answer
    }

    /// How many times a `send` was asked for, retries included.
    fn sends_heard(&self) -> usize {
        self.sends.heard.load(Ordering::Relaxed)
    }

    /// Delivers a message to [`ADDRESS`], as Postfix hands it over.
    async fn deliver(&self, subject: &str) {
        self.deliver_reply(subject, None).await;
    }

    /// As [`Server::deliver`], in answer to the message with this Message-ID.
    async fn deliver_reply(&self, subject: &str, to: Option<&str>) {
        self.deliver_to(&[ADDRESS], subject, to).await;
    }

    /// As [`Server::deliver_reply`], to each of these Addresses at once.
    async fn deliver_to(&self, addresses: &[&str], subject: &str, to: Option<&str>) {
        let in_reply_to = to.map_or(String::new(), |id| format!("In-Reply-To: {id}\r\n"));
        let raw = format!(
            "Received: from mail.example.org (mail.example.org [192.0.2.1])\r\n\
             \tby mx.posthouse.test (Postfix) with ESMTP id 17B40C6D19\r\n\
             \tfor <{ADDRESS}>; Fri, 04 Dec 2026 19:26:09 +0000 (UTC)\r\n\
             From: Ada Lovelace <ada@example.org>\r\n\
             To: {}\r\n\
             Subject: {subject}\r\n\
             Message-ID: <{}@example.org>\r\n\
             {in_reply_to}\
             Date: Fri, 04 Dec 2026 09:00:00 +0000\r\n\
             X-Rspamd-Action: no action\r\n\
             X-Spamd-Result: default: False [0.40 / 15.00];\r\n\
             \r\n\
             Are we still on?\r\n",
            addresses.join(", "),
            Uuid::new_v4()
        );
        let recipients: Vec<String> = addresses.iter().map(|a| (*a).to_owned()).collect();
        let outcomes = Ingest::new(self.db.clone(), self.storage.clone())
            .deliver(Bytes::from(raw), &recipients)
            .await;
        assert_eq!(outcomes, vec![Outcome::Delivered; addresses.len()]);
    }
}

/// Starts a server, once fewer than [`SERVERS`] run.
async fn serve(db: &PgPool) -> Server {
    let turn = SERVERS.acquire().await.unwrap();
    // Not the test's own pool: sqlx gives those 20 connections between them, and a server that waits
    // for one can wait until it gives up.
    let pool = PgPoolOptions::new()
        .max_connections(CONNECTIONS)
        .connect_lazy_with((*db.connect_options()).clone());
    // The database can only be dropped once nothing is connected to it.
    tokio::spawn({
        let (tests, pool) = (db.clone(), pool.clone());
        async move {
            tests.close_event().await;
            pool.close().await;
        }
    });
    let db = &pool;
    let uploads = tempfile::tempdir().unwrap();
    let settings = Settings {
        uploads_folder: Some(uploads.path().to_owned()),
        ..Settings::default()
    };
    let mut state = AppState::new(db.clone(), settings).expect("valid settings");
    let storage = Storage {
        blobs: Arc::new(Memory::default()),
        master_key: MasterKey::local(),
    };
    state.storage = storage.clone();
    state.live = Arc::new(Live::new(PING));
    let (stop, stopping) = watch::channel(false);
    live::listen(state.db.clone(), state.live.clone(), stopping.clone())
        .await
        .expect("listening for Nudges");
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let sends = Arc::<Sends>::default();
    let app = router(state).layer(middleware::from_fn_with_state(sends.clone(), lose));
    let older = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let unmarked = older.local_addr().unwrap();
    let older_app = app.clone().layer(middleware::from_fn(without_marks));
    for (listener, app) in [(listener, app), (older, older_app)] {
        let app = app.into_make_service_with_connect_info::<SocketAddr>();
        let mut stopping = stopping.clone();
        tokio::spawn(async move {
            axum::serve(listener, app)
                .with_graceful_shutdown(async move {
                    let _ = stopping.wait_for(|stop| *stop).await;
                })
                .await
                .unwrap();
        });
    }
    Server {
        url: format!("http://{address}"),
        address,
        unmarked,
        db: db.clone(),
        storage,
        sends,
        _uploads: uploads,
        _stop: stop,
        _turn: turn,
    }
}

/// A connection for the test's setup, acting as an operator would.
async fn setup(db: &PgPool) -> PgConnection {
    let mut conn = db.acquire().await.unwrap().detach();
    sqlx::query("SET posthouse.actor = 'operator: test setup'")
        .execute(&mut conn)
        .await
        .unwrap();
    conn
}

/// A User who signs in with a password, and their Mailbox, with an Inbox,
/// and `address` as its primary Address at a Verified Domain.
async fn mailbox_at(db: &PgPool, address: &str) -> Uuid {
    let conn = &mut setup(db).await;
    let hash = password::hash_password(PASSWORD).await;
    let user: Uuid = sqlx::query_scalar(
        "INSERT INTO users (sign_in_address, password_hash) VALUES ($1, $2) RETURNING id",
    )
    .bind(SIGN_IN_ADDRESS)
    .bind(hash)
    .fetch_one(&mut *conn)
    .await
    .unwrap();
    mailbox_for(conn, user, "Moss household", address).await
}

/// A Workspace of this name that the User is in, and their Mailbox in it, as [`mailbox_at`] makes.
async fn mailbox_for(conn: &mut PgConnection, user: Uuid, name: &str, address: &str) -> Uuid {
    let workspace: Uuid =
        sqlx::query_scalar("INSERT INTO workspaces (name) VALUES ($1) RETURNING id")
            .bind(name)
            .fetch_one(&mut *conn)
            .await
            .unwrap();
    let mailbox: Uuid =
        sqlx::query_scalar("INSERT INTO mailboxes (workspace_id) VALUES ($1) RETURNING id")
            .bind(workspace)
            .fetch_one(&mut *conn)
            .await
            .unwrap();
    let (local_part, domain) = address.split_once('@').unwrap();
    sqlx::query(
        "WITH member AS (
             INSERT INTO workspace_members (workspace_id, user_id) VALUES ($1, $3)
         ), access AS (
             INSERT INTO mailbox_access (workspace_id, mailbox_id, user_id) VALUES ($1, $2, $3)
         ), domain AS (
             INSERT INTO domains (workspace_id, name, stage, dbl_clean_at)
             VALUES ($1, $4, 'verified', now())
             RETURNING id
         )
         INSERT INTO addresses (workspace_id, domain_id, mailbox_id, local_part, is_primary)
         SELECT $1, id, $2, $5, true FROM domain",
    )
    .bind(workspace)
    .bind(mailbox)
    .bind(user)
    .bind(domain)
    .bind(local_part)
    .execute(&mut *conn)
    .await
    .unwrap();
    for (name, role) in [
        ("Inbox", "inbox"),
        ("Archive", "archive"),
        ("Drafts", "drafts"),
        ("Junk", "junk"),
        ("Trash", "trash"),
    ] {
        // Each Label takes the Mailbox's next version, as a `MailboxWrite`
        // would give it.
        sqlx::query(
            "WITH bumped AS (
                 UPDATE mailboxes SET version = version + 1 WHERE id = $1 RETURNING version
             )
             INSERT INTO labels (mailbox_id, version, name, role)
             SELECT $1, version, $2, $3 FROM bumped",
        )
        .bind(mailbox)
        .bind(name)
        .bind(role)
        .execute(&mut *conn)
        .await
        .unwrap();
    }
    mailbox
}
