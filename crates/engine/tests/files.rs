//! Files attached to drafts (docs/engine.md, "Files"): kept here, uploaded in pieces that resume,
//! and never lost or sent with another draft.

mod support;

use std::path::PathBuf;
use std::time::Duration;

use posthouse_engine::engine::{EngineError, SyncStatus, UPLOAD_PIECE, Upload};
use posthouse_engine::store::{
    AttachedFile, DraftContent, DraftPlace, DropReason, FileRefusal, FileSource, GivenUp,
    SendRefusal,
};
use posthouse_engine::sync::transport::Method;
use posthouse_mime::{decode_part, encoded_len, parse, read_draft_and_files};
use posthouse_protocol::{Change, Flag, MAX_RAW_BYTES};
use support::mac::{Mac, is_put, typed};
use support::{CHUNK, saves};
use uuid::Uuid;

const MB: usize = 1024 * 1024;

/// Bytes that no two seeds share, and that don't repeat.
fn bytes(seed: u64, len: usize) -> Vec<u8> {
    let mut random = fastrand::Rng::with_seed(seed);
    let mut bytes = vec![0; len];
    random.fill(&mut bytes);
    bytes
}

/// What a draft says, and each file it has: its name and what it holds.
type Said = (String, Vec<(String, Vec<u8>)>);

/// A draft's raw message as its text and its files, each a name and what it holds.
fn said(raw: &[u8]) -> Said {
    let (draft, files) = read_draft_and_files(raw).unwrap();
    let files = files
        .iter()
        .map(|found| (found.file.name.clone(), found.decode(raw)));
    (draft.text, files.collect())
}

impl Mac {
    async fn try_attach(
        &self,
        id: Uuid,
        name: &str,
        holds: &[u8],
    ) -> Result<AttachedFile, EngineError> {
        let source = FileSource::Bytes(holds.to_vec());
        let kind = "application/pdf".to_owned();
        self.engine
            .attach_file(self.mailbox, id, name.into(), kind, source)
            .await
    }

    async fn attach(&self, id: Uuid, name: &str, holds: &[u8]) -> Uuid {
        self.try_attach(id, name, holds).await.unwrap().id
    }

    async fn remove(&self, id: Uuid, file: Uuid) {
        self.engine
            .remove_file(self.mailbox, id, file)
            .await
            .unwrap();
    }

    /// Queues a save, and doesn't wait for it.
    async fn begin_saving(&self, id: Uuid) {
        self.engine.save_draft(self.mailbox, id).await.unwrap();
    }

    /// What each draft on the server says, and has.
    fn all_on_server(&self) -> Vec<Said> {
        let drafts = self.server.drafts(self.mailbox).into_values();
        let mut said: Vec<_> = drafts.map(|raw| said(raw.as_bytes())).collect();
        said.sort();
        said
    }

    fn files_dir(&self) -> PathBuf {
        self.dir.path().join("engine/attachments")
    }

    /// How many files are kept here for drafts, and how many bytes the store itself has.
    fn kept(&self) -> usize {
        std::fs::read_dir(self.files_dir()).map_or(0, |files| files.count())
    }

    fn store_size(&self) -> u64 {
        ["store.sqlite", "store.sqlite-wal"]
            .iter()
            .filter_map(|name| std::fs::metadata(self.dir.path().join("engine").join(name)).ok())
            .map(|about| about.len())
            .sum()
    }

    fn room(&self, id: Uuid) -> Option<u64> {
        self.store()
            .draft_state(self.mailbox, id)
            .unwrap()
            .unwrap()
            .room
    }

    /// The `Content-Range` of each upload asked for, as its first byte and the one after its last.
    fn ranges(&self) -> Vec<(usize, usize)> {
        let puts = self
            .server
            .requests()
            .into_iter()
            .filter(|seen| seen.method == Method::Put);
        puts.map(|seen| {
            let range = seen.content_range.unwrap();
            let (range, _) = range["bytes ".len()..].split_once('/').unwrap();
            let (first, last) = range.split_once('-').unwrap();
            (first.parse().unwrap(), last.parse::<usize>().unwrap() + 1)
        })
        .collect()
    }

    /// Saves it, and waits until the server has it.
    async fn put(&self, id: Uuid) {
        self.begin_saving(id).await;
        self.settled().await;
    }

    async fn settled(&self) {
        for _ in 0..600 {
            if self.unsent() == 0 {
                return;
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        panic!("something still waits");
    }
}

/// The first criterion that matters: what was attached is there after a kill, though the file it
/// came from has gone, and gets to the server and to another Mac.
#[tokio::test(start_paused = true)]
async fn a_file_outlives_the_app_and_the_original_and_reaches_another_mac() {
    let mut mac = Mac::new().await;
    mac.go_offline().await;
    let original = mac.dir.path().join("original");
    let (holds, id) = (bytes(1, 200_000), Uuid::now_v7());
    std::fs::write(&original, &holds).unwrap();
    mac.write(id, "with a file").await;
    let source = FileSource::Path(original.clone());
    let kind = "image/png".to_owned();
    let attached = mac
        .engine
        .attach_file(mac.mailbox, id, "Café.png".into(), kind, source);
    let attached = attached.await.unwrap();
    assert_eq!(
        (attached.name.as_str(), attached.size),
        ("Café.png", 200_000)
    );
    std::fs::remove_file(original).unwrap();

    mac.killed().await;
    mac.server.set_offline(false);
    mac.idle_after(|| mac.engine.start()).await;

    let expected = (
        "with a file".to_owned(),
        vec![("Café.png".to_owned(), holds.clone())],
    );
    assert_eq!(mac.all_on_server(), [expected]);
    let there = Mac::on(&mac.server, mac.mailbox).await;
    let opened = there.open(mac.message(id)).await;
    assert_eq!(opened.content, typed("with a file"));
    let [file] = &opened.files[..] else {
        panic!("{:?}", opened.files);
    };
    assert_eq!(
        (file.name.as_str(), file.content_type.as_str()),
        ("Café.png", "image/png")
    );
    let path = there.store().file_path(there.mailbox, opened.id, file.id);
    assert!(std::fs::read(path.unwrap().unwrap()).unwrap() == holds);
    // Nothing has changed there, so nothing is saved.
    let before = there.server.requests().len();
    there
        .engine
        .save_draft(there.mailbox, opened.id)
        .await
        .unwrap();
    assert_eq!(there.server.requests().len(), before);

    // What it shows is what the server says, sizes included.
    let shown = mac.shown(mac.message(id));
    assert_eq!(shown.attachments.len(), 1);
    assert_eq!(shown.attachments[0].size, 200_000);
    let part = mac
        .engine
        .part(mac.mailbox, shown.id, "2".into())
        .await
        .unwrap();
    assert!(part.bytes == holds);
}

#[tokio::test(start_paused = true)]
async fn it_shows_as_it_will_on_the_server_before_that_has_heard_of_it() {
    let mac = Mac::new().await;
    mac.go_offline().await;
    let id = Uuid::now_v7();
    mac.write(id, "a").await;
    mac.attach(id, "one.pdf", &bytes(1, 3000)).await;
    mac.attach(id, "two.pdf", &bytes(2, 70_000)).await;
    mac.begin_saving(id).await;
    let before = mac.shown(mac.message(id));
    let part = mac
        .engine
        .part(mac.mailbox, before.id, "3".into())
        .await
        .unwrap();
    assert!(part.bytes == bytes(2, 70_000));

    mac.go_online().await;
    let after = mac.shown(mac.message(id));
    assert_eq!(before.attachments, after.attachments);
    assert_eq!((before.size, &before.raw), (after.size, &after.raw));
    assert_eq!(
        (before.snippet, before.subject),
        (after.snippet, after.subject)
    );
    let raw = mac.server.raw(&after.raw);
    assert_eq!(raw.len() as i64, after.size);
    assert_eq!(parse(&raw).attachments, after.attachments);
}

/// The limit is that of the whole encoded message, to the byte, as the file is added and as text
/// grows.
#[tokio::test(start_paused = true)]
async fn the_limit_counts_all_of_the_message_and_says_how_much_room_is_left() {
    let mac = Mac::new().await;
    let id = Uuid::now_v7();
    mac.write(id, "a").await;
    mac.attach(id, "first.pdf", &bytes(1, 10 * MB)).await;
    let told = mac.room(id).unwrap();
    let too_much = bytes(2, 12 * MB);
    let refused = mac.try_attach(id, "second.pdf", &too_much).await;
    let Err(EngineError::FileRefused(FileRefusal::TooLarge { room })) = refused else {
        panic!("{refused:?}");
    };
    // What it said before allows for any usual name.
    assert!(told <= room && room < told + 1000, "{told} {room}");
    assert_eq!(mac.kept(), 1, "nothing of it stays");
    assert_eq!(mac.open_files(id), ["first.pdf"]);

    let room = room as usize;
    assert!(
        mac.try_attach(id, "second.pdf", &too_much[..room + 1])
            .await
            .is_err()
    );
    mac.attach(id, "second.pdf", &too_much[..room]).await;
    mac.begin_saving(id).await;
    mac.settled().await;
    let raw = mac.shown(mac.message(id));
    assert!(
        (MAX_RAW_BYTES as i64 - 4..=MAX_RAW_BYTES as i64).contains(&raw.size),
        "{}",
        raw.size
    );

    // More text takes the last of the room.
    let more = DraftContent {
        text: "word ".repeat(100),
        ..typed("a")
    };
    mac.engine
        .write_draft(mac.mailbox, id, more.clone())
        .await
        .unwrap();
    assert_eq!(
        mac.room(id),
        None,
        "said as it is typed, not only as it is saved"
    );
    let saved = mac.engine.save_draft(mac.mailbox, id).await;
    assert_eq!(saved, Err(EngineError::DraftTooLarge));
    let content = DraftContent {
        to: "ada@example.org".into(),
        bcc: String::new(),
        ..more
    };
    mac.engine
        .write_draft(mac.mailbox, id, content)
        .await
        .unwrap();
    let sent = mac.engine.send_draft(mac.mailbox, id).await;
    assert_eq!(sent, Err(EngineError::SendRefused(SendRefusal::TooLarge)));
}

impl Mac {
    /// The names of the files that a window on this draft would show, asked as it opens.
    fn open_files(&self, id: Uuid) -> Vec<String> {
        let message = self.message(id);
        let raw = self.store().draft_of(self.mailbox, message).unwrap();
        assert_eq!(raw, Some(id));
        let state = self.store().draft_files(self.mailbox, id).unwrap();
        state.into_iter().map(|file| file.name).collect()
    }
}

/// Cut off part-way, an upload goes on from the byte the server holds.
#[tokio::test(start_paused = true)]
async fn an_upload_cut_off_goes_on_from_what_the_server_holds() {
    let mut mac = Mac::new().await;
    let id = Uuid::now_v7();
    mac.write(id, "large").await;
    let holds = bytes(1, 5 * MB);
    mac.attach(id, "large.pdf", &holds).await;
    // In the middle of the third piece, and of one of the server's own.
    mac.server
        .cut_uploads_after(2 * UPLOAD_PIECE + 5 * CHUNK + 100);
    mac.begin_saving(id).await;
    mac.recorder
        .until(|| {
            let statuses = mac.recorder.statuses.lock().unwrap();
            statuses
                .iter()
                .any(|s| matches!(s, SyncStatus::DraftsWaiting { .. }))
        })
        .await;
    let held = 2 * UPLOAD_PIECE + 5 * CHUNK;
    assert_eq!(mac.server.partials(), [held]);

    // The app is killed too, and knows nothing of it but what the server says.
    mac.killed().await;
    let before = mac.ranges().len();
    mac.idle_after(|| mac.engine.start()).await;
    mac.settled().await;
    let after = mac.ranges()[before..].to_vec();
    assert_eq!(after[0].0, held, "{after:?}");
    for pair in after.windows(2) {
        assert_eq!(pair[0].1, pair[1].0, "nothing twice, and no gap: {after:?}");
    }
    assert_eq!(
        mac.all_on_server(),
        [("large".into(), vec![("large.pdf".into(), holds)])]
    );
}

/// However often the link drops, it gets there, with no long wait while it gets further.
#[tokio::test(start_paused = true)]
async fn an_upload_over_a_link_that_keeps_dropping_gets_there() {
    let mac = Mac::new().await;
    let id = Uuid::now_v7();
    mac.write(id, "large").await;
    mac.attach(id, "large.pdf", &bytes(1, 4 * MB)).await;
    mac.begin_saving(id).await;
    let mut seconds = 0;
    while mac.unsent() > 0 {
        mac.server.cut_uploads_after(3 * CHUNK + 1);
        tokio::time::sleep(Duration::from_secs(1)).await;
        seconds += 1;
        assert!(seconds < 200, "{:?}", mac.server.partials());
    }
    assert_eq!(mac.on_server().len(), 1);
}

/// Neither a server that forgets what it is sent, nor one that loses it now and then, is sent the
/// same for ever.
#[tokio::test(start_paused = true)]
async fn an_upload_that_gets_nowhere_waits_longer_each_time() {
    let mac = Mac::new().await;
    let id = Uuid::now_v7();
    mac.write(id, "large").await;
    mac.attach(id, "large.pdf", &bytes(1, 3 * MB)).await;
    mac.server.forget_parts(true);
    mac.begin_saving(id).await;
    tokio::time::sleep(Duration::from_secs(3600)).await;
    let tries = mac.ranges().len();
    assert!((8..25).contains(&tries), "{tries} in an hour");

    // It loses all of it whenever it nearly has it.
    mac.server.forget_parts(false);
    mac.engine.sync_now();
    let before = mac.ranges().len();
    for _ in 0..3600 {
        if mac.server.partials().iter().any(|held| *held >= 3 * MB) {
            mac.server.lose_partials();
        }
        tokio::task::yield_now().await;
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let sent = mac.ranges().len() - before;
    assert!(sent < 100, "{sent} pieces in six minutes");
    mac.settled().await;
}

/// The partial goes after 24 hours, and the upload begins again.
#[tokio::test(start_paused = true)]
async fn an_upload_the_server_has_let_go_begins_again() {
    let mac = Mac::new().await;
    let id = Uuid::now_v7();
    mac.write(id, "large").await;
    mac.attach(id, "large.pdf", &bytes(1, 3 * MB)).await;
    mac.server.cut_uploads_after(UPLOAD_PIECE + CHUNK);
    mac.begin_saving(id).await;
    while mac.server.partials() != [UPLOAD_PIECE + CHUNK] {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    mac.server.lose_partials();
    mac.settled().await;
    assert_eq!(
        mac.ranges().iter().filter(|(first, _)| *first == 0).count(),
        2
    );
    assert_eq!(mac.on_server(), ["large"]);
}

/// Everything else goes while a large upload is on its way, another draft included.
#[tokio::test(start_paused = true)]
async fn a_large_upload_holds_up_nothing_else() {
    let mac = Mac::new().await;
    let mail = mac
        .server
        .deliver(mac.mailbox, "Mail", "ada@example.org", &[]);
    mac.idle_after(|| mac.engine.sync_now()).await;
    mac.server.slow_uploads(Duration::from_secs(10));
    let (large, small) = (Uuid::now_v7(), Uuid::now_v7());
    mac.write(large, "large").await;
    mac.attach(large, "large.pdf", &bytes(1, 10 * MB)).await;
    mac.begin_saving(large).await;
    tokio::time::sleep(Duration::from_secs(15)).await;

    mac.write(small, "small").await;
    mac.begin_saving(small).await;
    let flagged = vec![mail.id];
    let flagging = mac
        .engine
        .set_flag(mac.mailbox, flagged, Flag::Starred, true, None);
    flagging.await.unwrap();
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(
        mac.server
            .flags(mac.mailbox, mail.id)
            .contains(&Flag::Starred)
    );
    tokio::time::sleep(Duration::from_secs(20)).await;
    assert_eq!(
        mac.on_server(),
        ["small"],
        "after the piece on its way, and its own"
    );
    let upload = mac.engine.uploads();
    assert!(
        upload[0].held > 0 && upload[0].held < upload[0].total,
        "{upload:?}"
    );

    mac.settled().await;
    assert_eq!(mac.on_server(), ["large", "small"]);
    let firsts: Vec<usize> = mac.ranges().iter().map(|(first, _)| *first).collect();
    let large = firsts.iter().filter(|first| **first > 0).count();
    assert_eq!(
        firsts.len(),
        large + 2,
        "each byte of it went once: {firsts:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn progress_is_told_of_a_large_upload_alone() {
    let mac = Mac::new().await;
    let id = Uuid::now_v7();
    mac.write_and_save(id, "small").await;
    assert_eq!(*mac.recorder.uploads.lock().unwrap(), 0);

    mac.server.slow_uploads(Duration::from_secs(1));
    mac.attach(id, "large.pdf", &bytes(1, 3 * MB)).await;
    mac.begin_saving(id).await;
    let mut seen: Vec<Upload> = Vec::new();
    while mac.unsent() > 0 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        seen.extend(mac.engine.uploads());
        seen.dedup();
    }
    let held: Vec<u64> = seen.iter().map(|upload| upload.held).collect();
    assert!(held.len() >= 4 && held.is_sorted(), "{held:?}");
    assert_eq!(held[0], 0);
    let size = mac.shown(mac.message(id)).size as u64;
    for upload in &seen {
        assert_eq!((upload.message_id, upload.total), (mac.message(id), size));
    }
    assert!(mac.engine.uploads().is_empty());
    assert!(*mac.recorder.uploads.lock().unwrap() >= held.len());
}

/// What is sent while the draft is still being saved goes in its place, not after it.
#[tokio::test(start_paused = true)]
async fn sending_doesnt_wait_for_an_older_save_of_the_same_draft_to_upload() {
    let mac = Mac::new().await;
    mac.server.slow_uploads(Duration::from_secs(10));
    let id = Uuid::now_v7();
    let letter = |text: &str| DraftContent {
        to: "ada@example.org".into(),
        bcc: String::new(),
        ..typed(text)
    };
    mac.engine
        .write_draft(mac.mailbox, id, letter("first"))
        .await
        .unwrap();
    let holds = bytes(1, 8 * MB);
    mac.attach(id, "large.pdf", &holds).await;
    mac.begin_saving(id).await;
    tokio::time::sleep(Duration::from_secs(25)).await;
    let before = mac.ranges().len();
    assert!((2..5).contains(&before));

    mac.engine
        .write_draft(mac.mailbox, id, letter("last"))
        .await
        .unwrap();
    mac.engine.send_draft(mac.mailbox, id).await.unwrap();
    mac.settled().await;

    let pieces = encoded_len(holds.len() as u64) as usize / UPLOAD_PIECE + 1;
    let after = mac.ranges().len() - before;
    assert!(
        after <= pieces + 1,
        "{after} pieces after it was sent, of {pieces}"
    );
    let mut sent = Vec::new();
    mac.server
        .edit(mac.mailbox, |mailbox| sent = mailbox.done.delivered.clone());
    assert_eq!(sent.len(), 1);
    assert_eq!(
        said(&mac.server.raw(&sent[0])),
        ("last".into(), vec![("large.pdf".into(), holds)])
    );
    let mut saves = Vec::new();
    for action in mac.server.acted(mac.mailbox) {
        if let Change::SaveDraft { raw, base_raw, .. } = action.change {
            saves.push((raw, base_raw));
        }
    }
    assert_eq!(
        saves,
        [(sent[0].clone(), None)],
        "the first was never asked for"
    );
}

/// A save the server may have applied is never replaced, not even by one that is sent.
#[tokio::test(start_paused = true)]
async fn a_large_save_that_may_have_been_applied_is_not_taken_back() {
    let mac = Mac::new().await;
    let id = Uuid::now_v7();
    let letter = |text: &str| DraftContent {
        to: "ada@example.org".into(),
        bcc: String::new(),
        ..typed(text)
    };
    mac.engine
        .write_draft(mac.mailbox, id, letter("first"))
        .await
        .unwrap();
    mac.attach(id, "large.pdf", &bytes(1, 2 * MB)).await;
    mac.server.lose_next_results();
    mac.begin_saving(id).await;
    while !mac
        .server
        .requests()
        .iter()
        .any(|seen| seen.path.ends_with("/actions"))
    {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    mac.engine
        .write_draft(mac.mailbox, id, letter("last"))
        .await
        .unwrap();
    mac.engine.send_draft(mac.mailbox, id).await.unwrap();
    mac.settled().await;
    let mut sent = Vec::new();
    mac.server
        .edit(mac.mailbox, |mailbox| sent = mailbox.done.delivered.clone());
    assert_eq!(sent.len(), 1);
    assert_eq!(said(&mac.server.raw(&sent[0])).0, "last");
    assert!(
        mac.server.drafts(mac.mailbox).is_empty(),
        "no copy of the first"
    );
}

/// Saved again and again, a draft with large files adds next to nothing to the store.
#[tokio::test(start_paused = true)]
async fn many_saves_of_a_large_draft_leave_the_store_small() {
    let mac = Mac::new().await;
    mac.go_offline().await;
    let id = Uuid::now_v7();
    mac.write(id, "0").await;
    mac.attach(id, "large.pdf", &bytes(1, 2 * MB)).await;
    let before = mac.store_size();
    for n in 1..60 {
        mac.write(id, &format!("text {n}")).await;
        mac.begin_saving(id).await;
    }
    assert!(
        mac.store_size() < before + 5 * MB as u64,
        "{}",
        mac.store_size()
    );
    assert_eq!(mac.kept(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_file_goes_once_nothing_needs_it_and_not_before() {
    let mut mac = Mac::new().await;
    let (id, other) = (Uuid::now_v7(), Uuid::now_v7());
    let holds = bytes(1, 3000);
    mac.write(id, "one").await;
    mac.write(other, "two").await;
    // The same one, in two drafts and twice in one, is kept once.
    let first = mac.attach(id, "a.pdf", &holds).await;
    let second = mac.attach(id, "again.pdf", &holds).await;
    mac.attach(other, "a.pdf", &holds).await;
    assert_eq!(mac.kept(), 1);
    mac.begin_saving(other).await;
    mac.put(id).await;
    assert_eq!(mac.all_on_server()[0].1.len(), 2);

    // Taken out, it can be put back where it was, until that is let go.
    mac.remove(id, first).await;
    assert_eq!(mac.open_files(id), ["again.pdf"]);
    mac.put(id).await;
    assert_eq!(
        mac.all_on_server()[0].1,
        [("again.pdf".to_owned(), holds.clone())]
    );
    mac.engine
        .restore_file(mac.mailbox, id, first)
        .await
        .unwrap();
    assert_eq!(mac.open_files(id), ["a.pdf", "again.pdf"]);
    mac.put(id).await;
    assert_eq!(mac.all_on_server()[0].1.len(), 2);
    mac.remove(id, first).await;
    mac.remove(id, second).await;
    mac.engine.forget_removed_files(id).await.unwrap();
    let gone = mac.engine.restore_file(mac.mailbox, id, first).await;
    assert_eq!(gone, Err(EngineError::NotFound));
    assert_eq!(mac.kept(), 1, "the other draft has it");

    mac.put(id).await;
    mac.engine.discard_draft(mac.mailbox, other).await.unwrap();
    assert_eq!(mac.kept(), 0);

    // One taken out as the app is killed goes at the next launch, and so does half a copy.
    let last = mac.attach(id, "b.pdf", &bytes(2, 500)).await;
    mac.remove(id, last).await;
    std::fs::write(mac.files_dir().join("0193.part"), b"half").unwrap();
    assert_eq!(mac.kept(), 2);
    mac.killed().await;
    assert_eq!(mac.kept(), 1);
    mac.idle_after(|| mac.engine.start()).await;
    mac.settled().await;
    assert_eq!(mac.kept(), 0);
}

#[tokio::test(start_paused = true)]
async fn a_draft_with_only_a_file_is_not_empty() {
    let mac = Mac::new().await;
    let id = Uuid::now_v7();
    let file = mac.attach(id, "a.pdf", b"holds").await;
    mac.put(id).await;
    assert_eq!(
        mac.all_on_server(),
        [(String::new(), vec![("a.pdf".into(), b"holds".to_vec())])]
    );
    let emptying = mac.engine.delete_emptied_draft(mac.mailbox, id).await;
    emptying.unwrap();
    assert_eq!(mac.on_server().len(), 1);

    mac.remove(id, file).await;
    mac.engine
        .delete_emptied_draft(mac.mailbox, id)
        .await
        .unwrap();
    mac.settled().await;
    assert_eq!(mac.on_server().len(), 0);
    assert_eq!(mac.kept(), 0);
}

#[tokio::test(start_paused = true)]
async fn after_a_conflict_each_copy_has_its_own_files() {
    let mac = Mac::new().await;
    let id = Uuid::now_v7();
    mac.write(id, "ours").await;
    mac.attach(id, "shared.pdf", b"shared").await;
    mac.put(id).await;
    let there = Mac::on(&mac.server, mac.mailbox).await;
    let theirs = there.open(mac.message(id)).await.id;
    there.write(theirs, "theirs").await;
    there.attach(theirs, "theirs.pdf", b"theirs").await;
    there.put(theirs).await;

    mac.write(id, "ours again").await;
    mac.attach(id, "ours.pdf", b"ours").await;
    // Another is written behind it, which is then built again as the copy's.
    let (arrived, release) = mac.server.gate(saves);
    mac.begin_saving(id).await;
    arrived.await.unwrap();
    mac.attach(id, "late.pdf", b"late").await;
    mac.begin_saving(id).await;
    release.send(()).unwrap();
    mac.settled().await;

    let file = |name: &str, holds: &str| (format!("{name}.pdf"), holds.as_bytes().to_vec());
    let shared = file("shared", "shared");
    let expected = [
        (
            "ours again".to_owned(),
            vec![shared.clone(), file("ours", "ours"), file("late", "late")],
        ),
        ("theirs".to_owned(), vec![shared, file("theirs", "theirs")]),
    ];
    assert_eq!(mac.all_on_server(), expected);
    let headers = mac.server.drafts(mac.mailbox).into_values();
    let mut headers: Vec<_> = headers
        .map(|raw| parse(raw.as_bytes()).message_id)
        .collect();
    headers.dedup();
    assert_eq!(headers.len(), 2, "two messages, not one twice");
}

#[tokio::test(start_paused = true)]
async fn what_is_attached_once_it_is_sent_goes_with_a_new_draft() {
    let mac = Mac::new().await;
    mac.go_offline().await;
    let id = Uuid::now_v7();
    let letter = DraftContent {
        to: "ada@example.org".into(),
        ..DraftContent::default()
    };
    mac.engine
        .write_draft(mac.mailbox, id, letter)
        .await
        .unwrap();
    let first = mac.attach(id, "sent.pdf", b"sent").await;
    mac.engine.send_draft(mac.mailbox, id).await.unwrap();
    // A window that is still open on it.
    mac.attach(id, "late.pdf", b"late").await;
    mac.remove(id, first).await;
    mac.begin_saving(id).await;
    mac.go_online().await;
    mac.settled().await;

    let mut sent = Vec::new();
    mac.server
        .edit(mac.mailbox, |mailbox| sent = mailbox.done.delivered.clone());
    let sent: Vec<_> = sent
        .iter()
        .map(|raw| said(&mac.server.raw(raw)).1)
        .collect();
    assert_eq!(sent, [[("sent.pdf".to_owned(), b"sent".to_vec())]]);
    assert_eq!(
        mac.all_on_server()[0].1,
        [("late.pdf".to_owned(), b"late".to_vec())]
    );
}

#[tokio::test(start_paused = true)]
async fn a_send_given_up_leaves_its_files_with_its_text() {
    let mac = Mac::new().await;
    let id = Uuid::now_v7();
    let letter = DraftContent {
        to: "ada@example.org".into(),
        ..DraftContent::default()
    };
    for reason in ["sending-not-allowed", "already-sent"] {
        let id = if reason == "already-sent" {
            Uuid::now_v7()
        } else {
            id
        };
        mac.engine
            .write_draft(mac.mailbox, id, letter.clone())
            .await
            .unwrap();
        mac.attach(id, "a.pdf", reason.as_bytes()).await;
        mac.put(id).await;
        mac.server.reject_next(reason);
        mac.engine.send_draft(mac.mailbox, id).await.unwrap();
        tokio::time::sleep(Duration::from_secs(5)).await;
        let dropped = mac.store().dropped_actions().unwrap().pop().unwrap();
        let draft = dropped.draft.unwrap();
        assert_eq!(draft.files[0].name, "a.pdf");
        let path = mac
            .store()
            .file_path(mac.mailbox, draft.id, draft.files[0].id);
        assert_eq!(
            std::fs::read(path.unwrap().unwrap()).unwrap(),
            reason.as_bytes()
        );
    }
}

/// `413`, though this Mac thought that it would fit: it is told once, and not tried for ever.
#[tokio::test(start_paused = true)]
async fn a_message_the_server_finds_too_large_is_told_of_and_kept() {
    let mac = Mac::new().await;
    let id = Uuid::now_v7();
    mac.write(id, "large").await;
    mac.attach(id, "a.pdf", b"holds").await;
    mac.server
        .fail_next(is_put, Ok(support::problem(413, "too-large", None)));
    mac.begin_saving(id).await;
    mac.recorder
        .until(|| *mac.recorder.dropped.lock().unwrap() > 0)
        .await;
    let dropped = mac.store().dropped_actions().unwrap();
    assert!(matches!(&dropped[0].reason, DropReason::Rejected(problem)
        if problem.name() == Some("too-large")));
    assert_eq!(mac.place(id).0, DraftPlace::Here);
    assert_eq!(mac.open_files(id), ["a.pdf"]);
    assert_eq!(mac.uploads(Method::Put), 1);
}

#[tokio::test(start_paused = true)]
async fn a_restore_that_loses_a_draft_brings_it_back_with_its_files() {
    let mac = Mac::new().await;
    let before = mac.backup();
    let id = Uuid::now_v7();
    mac.write(id, "kept").await;
    let holds = bytes(1, 100_000);
    mac.attach(id, "a.pdf", &holds).await;
    mac.put(id).await;
    mac.restored_with(before).await;
    mac.settled().await;
    assert_eq!(
        mac.all_on_server(),
        [("kept".into(), vec![("a.pdf".into(), holds)])]
    );
}

#[tokio::test(start_paused = true)]
async fn a_mailbox_that_goes_leaves_the_files_here() {
    let mut mac = Mac::new().await;
    let id = Uuid::now_v7();
    mac.write(id, "kept").await;
    mac.attach(id, "a.pdf", b"holds").await;
    mac.server.hide_mailbox(mac.mailbox);
    mac.idle_after(|| mac.engine.refresh_mailboxes()).await;
    mac.killed().await;
    mac.idle_after(|| mac.engine.start()).await;
    let stranded = mac.store().stranded_drafts().unwrap();
    assert_eq!(stranded[0].1.files[0].name, "a.pdf");
    assert_eq!(mac.kept(), 1);
    mac.server.return_mailbox(mac.mailbox);
    mac.idle_after(|| mac.engine.refresh_mailboxes()).await;
    mac.put(id).await;
    assert_eq!(
        mac.all_on_server()[0].1,
        [("a.pdf".to_owned(), b"holds".to_vec())]
    );
}

/// Text that the person agreed to lose goes only with the files they were told of.
#[tokio::test(start_paused = true)]
async fn a_file_added_since_its_writer_agreed_to_lose_the_draft_stays() {
    let mac = Mac::new().await;
    let id = Uuid::now_v7();
    mac.write_and_save(id, "saved").await;
    let agreed = GivenUp {
        content: typed("saved"),
        files: Vec::new(),
    };
    mac.attach(id, "late.pdf", b"late").await;
    let trashed = mac.engine.trash_draft(mac.mailbox, id, Some(agreed)).await;
    assert_eq!(trashed.unwrap().at, None);
    assert_eq!(mac.open_files(id), ["late.pdf"]);
}

#[tokio::test(start_paused = true)]
async fn a_file_that_cant_be_read_or_kept_changes_nothing() {
    let mac = Mac::new().await;
    let id = Uuid::now_v7();
    mac.write_and_save(id, "as it was").await;
    let attach = async |path: PathBuf| {
        let source = FileSource::Path(path);
        let kind = "text/plain".to_owned();
        mac.engine
            .attach_file(mac.mailbox, id, "a".into(), kind, source)
            .await
    };
    let unreadable = Err(EngineError::FileRefused(FileRefusal::Unreadable));
    assert_eq!(
        attach(mac.dir.path().to_owned()).await,
        unreadable,
        "a folder"
    );
    assert_eq!(attach(mac.dir.path().join("none")).await, unreadable);
    assert_eq!(mac.kept(), 0);

    // Something is in the way of where they are kept.
    let _ = std::fs::remove_dir_all(mac.files_dir());
    std::fs::write(mac.files_dir(), b"").unwrap();
    assert!(mac.try_attach(id, "a", b"holds").await.is_err());
    assert_eq!(mac.open_files(id), [""; 0]);
    assert_eq!(mac.place(id).0, DraftPlace::Server, "and it needs no save");
    std::fs::remove_file(mac.files_dir()).unwrap();
    mac.attach(id, "a", b"").await;
    mac.put(id).await;
    assert_eq!(mac.all_on_server()[0].1, [("a".to_owned(), Vec::new())]);
}

/// One draft whose file has gone from the disk, as by a fault there, keeps no other from the
/// server.
#[tokio::test(start_paused = true)]
async fn a_file_missing_from_the_disk_holds_up_only_its_own_draft() {
    let mac = Mac::new().await;
    mac.go_offline().await;
    let (broken, other) = (Uuid::now_v7(), Uuid::now_v7());
    mac.write(broken, "broken").await;
    let file = mac.attach(broken, "a.pdf", b"holds").await;
    mac.begin_saving(broken).await;
    std::fs::remove_dir_all(mac.files_dir()).unwrap();
    mac.write(other, "other").await;
    mac.begin_saving(other).await;
    mac.server.set_offline(false);
    mac.engine.sync_now();
    tokio::time::sleep(Duration::from_secs(60)).await;
    assert_eq!(mac.on_server(), ["other"]);

    // Without it, the draft can be sent as another.
    mac.remove(broken, file).await;
    let letter = DraftContent {
        to: "ada@example.org".into(),
        bcc: String::new(),
        ..typed("mended")
    };
    mac.engine
        .write_draft(mac.mailbox, broken, letter)
        .await
        .unwrap();
    mac.begin_saving(broken).await;
    let state = mac
        .store()
        .draft_state(mac.mailbox, broken)
        .unwrap()
        .unwrap();
    assert_eq!(state.place, DraftPlace::Waiting);
}

#[tokio::test(start_paused = true)]
async fn a_file_missing_at_launch_holds_up_only_its_own_draft() {
    let mut mac = Mac::new().await;
    // It comes first, and the other has a file that was taken out.
    let (broken, other) = (Uuid::now_v7(), Uuid::now_v7());
    mac.write(broken, "broken").await;
    mac.attach(broken, "a.pdf", b"holds").await;
    std::fs::remove_dir_all(mac.files_dir()).unwrap();
    mac.write(other, "other").await;
    let removed = mac.attach(other, "b.pdf", b"holds more").await;
    mac.remove(other, removed).await;
    mac.killed().await;

    mac.idle_after(|| mac.engine.start()).await;

    assert_eq!(mac.on_server(), ["other"]);
    assert_eq!(mac.kept(), 0, "what was taken out has gone");
    let state = mac.store().draft_state(mac.mailbox, broken);
    let state = state.unwrap().unwrap();
    assert_eq!((state.place, mac.unsent()), (DraftPlace::Here, 1));
}

#[tokio::test(start_paused = true)]
async fn nothing_of_a_file_is_logged() {
    let mac = Mac::new().await;
    let id = Uuid::now_v7();
    mac.write(id, "text").await;
    mac.attach(id, "Private name.pdf", b"private holds").await;
    mac.server.cut_uploads_after(10);
    mac.begin_saving(id).await;
    mac.settled().await;
    let _ = mac
        .try_attach(id, "Private name.pdf", &vec![0; 25 * MB])
        .await;
    for line in mac.recorder.logs.lock().unwrap().iter() {
        assert!(!line.to_lowercase().contains("private"), "{line}");
    }
}

/// A copy of what another Mac made differs from what this build would, so it is kept as it is.
#[tokio::test(start_paused = true)]
async fn a_draft_laid_out_otherwise_opens_and_reads_as_it_is() {
    let mac = Mac::new().await;
    let id = Uuid::now_v7();
    mac.write(id, "text").await;
    mac.attach(id, "a.pdf", b"holds").await;
    mac.put(id).await;
    let message = mac.message(id);
    let raw = mac.server.drafts(mac.mailbox)[&message].clone();
    // One header stands elsewhere, as a later version might have it.
    let odd = raw.replace(
        "Content-Transfer-Encoding: base64\r\nContent-Disposition: attachment; filename=\"a.pdf\"",
        "Content-Disposition: attachment; filename=\"a.pdf\"\r\nContent-Transfer-Encoding: base64",
    );
    assert_ne!(odd, raw);
    mac.server
        .save_elsewhere(mac.mailbox, message, odd.as_bytes());

    let there = Mac::on(&mac.server, mac.mailbox).await;
    let opened = there.open(message).await;
    assert_eq!(opened.files[0].name, "a.pdf");
    there.go_offline().await;
    let part = there
        .engine
        .part(there.mailbox, message, "2".into())
        .await
        .unwrap();
    assert_eq!(part.bytes, b"holds");
    assert_eq!(decode_part(odd.as_bytes(), "2").unwrap().body, b"holds");
}
