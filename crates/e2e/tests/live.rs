//! The engine against the real server: mail delivered to a local Address
//! reaches the engine's store through a Nudge on the live connection.
//!
//! The server runs in-process on a loopback port, against the local
//! Postgres, as the server's own tests run it (crates/server/tests/common).

use std::collections::{BTreeSet, HashMap, HashSet};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use posthouse_engine::auth::{Auth, KeptStore};
use posthouse_engine::engine::{
    Engine, EngineConfig, Observer, SignedOutReason, SyncStatus, TokenSaveError, TokenStore,
};
use posthouse_engine::log::{LogLevel, Logger};
use posthouse_engine::store::{
    DraftContent, DraftPlace, DropReason, LabelChange, Store, Unwanted, View,
};
use posthouse_engine::sync::AppVersion;
use posthouse_protocol::{Change, Flag, LabelRole, NewDevice, Platform, TokenPair, label_name_key};
use posthouse_server::auth::password;
use posthouse_server::db::MIGRATOR;
use posthouse_server::http::router;
use posthouse_server::ingest::{Ingest, Outcome};
use posthouse_server::live::{self, Live};
use posthouse_server::master_key::MasterKey;
use posthouse_server::state::{AppState, Settings};
use posthouse_server::storage::Storage;
use posthouse_server::storage::blobs::Memory;
use sqlx::{Connection, PgConnection, PgPool};
use tokio::sync::{Notify, watch};
use uuid::Uuid;

const SIGN_IN_ADDRESS: &str = "joel@example.net";
const PASSWORD: &str = "correct horse battery staple";
const ADDRESS: &str = "joel@example.com";

/// How often the server pings: far more often than the real 30 seconds, so
/// an engine that didn't answer pings would lose its connection during the
/// test. The server drops a socket after three pings unanswered, so a
/// second leaves room for a busy machine.
const PING: Duration = Duration::from_secs(1);

/// How long the test waits for something that should happen.
const PATIENCE: Duration = Duration::from_secs(20);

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
    let [(mac, heard), (phone, phone_heard)] = &devices[..] else {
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
    // Or it might come once the draft has gone, and then stay until the phone next syncs.
    let hash: Vec<u8> = sqlx::query_scalar("SELECT raw_hash FROM messages WHERE id <> $1")
        .bind(message)
        .fetch_one(&db)
        .await
        .unwrap();
    let hash = posthouse_server::storage::hex(&hash);
    let has_body = || phone.store().unwrap().has_body(&hash).unwrap();
    tokio::time::timeout(PATIENCE, async {
        // The app isn't told of a body that is prefetched.
        while !has_body() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the phone never had the draft's body");
    mac.delete_emptied_draft(mailbox, draft).await.unwrap();
    heard.wait_for(is_settled).await;
    let phone_store = phone.store().unwrap();
    let is_gone = || phone_store.thread_of(mailbox, message).unwrap().is_none() && kept() == 0;
    phone_heard.wait_for(is_gone).await;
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
    let tokens = Auth::new(&server.url, app())
        .unwrap()
        .sign_in_password(SIGN_IN_ADDRESS.into(), PASSWORD.into(), device())
        .await
        .unwrap();
    let recorder = Arc::new(Recorder::default());
    let config = EngineConfig {
        data_dir,
        server_url: server.url.clone(),
        app: app(),
        signed_in: None,
    };
    let (saves, observes, logs) = (recorder.clone(), recorder.clone(), recorder.clone());
    let engine = Engine::open(config, tokens, saves, observes, logs).unwrap();
    engine.start();
    recorder.wait_for(|| recorder.idle()).await;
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
    fn save(&self, _: TokenPair) -> Result<(), TokenSaveError> {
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
    db: PgPool,
    storage: Storage,
    _stop: watch::Sender<bool>,
}

impl Server {
    /// Delivers a message to [`ADDRESS`], as Postfix hands it over.
    async fn deliver(&self, subject: &str) {
        self.deliver_reply(subject, None).await;
    }

    /// As [`Server::deliver`], in answer to the message with this Message-ID.
    async fn deliver_reply(&self, subject: &str, to: Option<&str>) {
        let in_reply_to = to.map_or(String::new(), |id| format!("In-Reply-To: {id}\r\n"));
        let raw = format!(
            "Received: from mail.example.org (mail.example.org [192.0.2.1])\r\n\
             \tby mx.posthouse.test (Postfix) with ESMTP id 17B40C6D19\r\n\
             \tfor <{ADDRESS}>; Fri, 04 Dec 2026 19:26:09 +0000 (UTC)\r\n\
             From: Ada Lovelace <ada@example.org>\r\n\
             To: {ADDRESS}\r\n\
             Subject: {subject}\r\n\
             Message-ID: <{}@example.org>\r\n\
             {in_reply_to}\
             Date: Fri, 04 Dec 2026 09:00:00 +0000\r\n\
             X-Rspamd-Action: no action\r\n\
             X-Spamd-Result: default: False [0.40 / 15.00];\r\n\
             \r\n\
             Are we still on?\r\n",
            Uuid::new_v4()
        );
        let outcomes = Ingest::new(self.db.clone(), self.storage.clone())
            .deliver(Bytes::from(raw), &[ADDRESS.into()])
            .await;
        assert_eq!(outcomes, [Outcome::Delivered]);
    }
}

async fn serve(db: &PgPool) -> Server {
    let mut state = AppState::new(db.clone(), Settings::default()).expect("valid settings");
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
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let app = router(state).into_make_service_with_connect_info::<SocketAddr>();
    tokio::spawn(async move {
        let mut stopping = stopping;
        axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                let _ = stopping.wait_for(|stop| *stop).await;
            })
            .await
            .unwrap();
    });
    Server {
        url: format!("http://{address}"),
        db: db.clone(),
        storage,
        _stop: stop,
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
    let workspace: Uuid =
        sqlx::query_scalar("INSERT INTO workspaces (name) VALUES ('Moss household') RETURNING id")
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
