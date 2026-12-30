//! Forwarding (docs/engine.md, "Forwarding"), against the fake server. What a forward has in common
//! with a reply is tested in `replies.rs`.

mod support;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use posthouse_engine::engine::{ATTACHMENTS_DIR, AttachmentId, EngineError};
use posthouse_engine::store::{
    DraftContent, DraftPlace, FileSource, LeftOut, OpenDraft, ReplyTo, WhyLeftOut,
};
use posthouse_engine::sync::transport::Request;
use posthouse_mime::{frame_draft, read_draft_and_files};
use posthouse_protocol::{Change, Flag, LabelRole, MAX_RAW_BYTES, Message};
use support::mac::{
    LOGO, Mac, assert_forwards, assert_quotes, forwarded_header, is_put, original, server,
    with_files,
};
use support::to;
use uuid::Uuid;

/// What a file of the original holds.
fn holding(len: usize, seed: usize) -> Vec<u8> {
    (0..len).map(|n| ((n + seed) % 251) as u8).collect()
}

/// A Mac that has this message.
async fn with(raw: &[u8]) -> (Mac, Message) {
    let (server, mailbox) = server();
    let message = server.deliver_parsed(mailbox, raw, LabelRole::Inbox);
    (Mac::on(&server, mailbox).await, message)
}

/// A Mac that has a message with two files that aren't here yet.
async fn with_large() -> (Mac, Message, [Vec<u8>; 2]) {
    let files = [holding(1_200_000, 0), holding(900_000, 7)];
    let raw = with_files(&[("application/pdf", &files[0]), ("image/png", &files[1])]);
    let (mac, message) = with(&raw).await;
    (mac, message, files)
}

fn part_path(message: &Message, part: &str) -> &'static str {
    Box::leak(format!("/raw/{}/parts/{part}", message.raw).into_boxed_str())
}

fn names(draft: &OpenDraft) -> Vec<&str> {
    draft.files.iter().map(|file| &*file.name).collect()
}

fn to_cat(begun: &OpenDraft) -> DraftContent {
    DraftContent {
        to: "cat@example.org".into(),
        ..begun.content.clone()
    }
}

trait Forwards {
    async fn put(&self, id: Uuid, content: DraftContent);
    async fn settle(&self);
    async fn close(&self, id: Uuid);
    fn raws(&self) -> Vec<Vec<u8>>;
    fn sent(&self) -> Vec<Vec<u8>>;
    fn answers(&self) -> Vec<Option<Uuid>>;
    fn holds(&self, draft: &OpenDraft) -> Vec<Vec<u8>>;
    fn state(&self, id: Uuid) -> Option<posthouse_engine::store::DraftState>;
}

impl Forwards for Mac {
    async fn put(&self, id: Uuid, content: DraftContent) {
        let writing = self.engine.write_draft(self.mailbox, id, content);
        writing.await.unwrap();
    }

    async fn settle(&self) {
        for _ in 0..5 {
            self.engine.sync_now();
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
        assert_eq!(self.unsent(), 0);
    }

    /// Its window closes with nothing in it but what it began with.
    async fn close(&self, id: Uuid) {
        let deleting = self.engine.delete_emptied_draft(self.mailbox, id);
        deleting.await.unwrap();
        self.engine.forget_removed_files(id).await.unwrap();
    }

    fn raws(&self) -> Vec<Vec<u8>> {
        let drafts = self.server.drafts(self.mailbox).into_values();
        drafts.map(String::into_bytes).collect()
    }

    fn sent(&self) -> Vec<Vec<u8>> {
        let mut sent = Vec::new();
        self.server
            .edit(self.mailbox, |held| sent = held.done.delivered.clone());
        sent.iter().map(|hash| self.server.raw(hash)).collect()
    }

    fn answers(&self) -> Vec<Option<Uuid>> {
        let acted = self.server.acted(self.mailbox).into_iter();
        let answers = acted.filter_map(|action| match action.change {
            Change::Send { answers, .. } => Some(answers),
            _ => None,
        });
        answers.collect()
    }

    fn holds(&self, draft: &OpenDraft) -> Vec<Vec<u8>> {
        let files = draft.files.iter().map(|file| {
            let path = self.store().file_path(self.mailbox, draft.id, file.id);
            std::fs::read(path.unwrap().unwrap()).unwrap()
        });
        files.collect()
    }

    fn state(&self, id: Uuid) -> Option<posthouse_engine::store::DraftState> {
        self.store().draft_state(self.mailbox, id).unwrap()
    }
}

#[tokio::test(start_paused = true)]
async fn a_forward_is_to_nobody_with_the_original_quoted_and_its_files() {
    let nested: &[u8] = b"Subject: inside\r\n\r\nHi";
    let raw = with_files(&[
        ("text/csv; charset=windows-1252", b"a;b"),
        ("application/pdf", b""),
        ("message/rfc822", nested),
        ("image/png", LOGO),
    ]);
    let (mac, message) = with(&raw).await;
    let id = Uuid::now_v7();
    let begun = mac.forward(id, message.id).await;
    assert_eq!(begun.id, id);
    let expected = DraftContent {
        subject: "Fwd: Lunch".into(),
        ..DraftContent::default()
    };
    assert_eq!(begun.content, expected);
    assert_eq!(names(&begun), ["0.bin", "1.bin", "2.bin.eml", "3.bin"]);
    assert_eq!(
        begun.files[0].content_type,
        "text/csv; charset=windows-1252"
    );
    assert_eq!(mac.holds(&begun)[0], b"a;b");
    assert_eq!(mac.holds(&begun)[1], b"");
    assert_eq!(mac.holds(&begun)[3], LOGO);
    assert_eq!(begun.left_out, []);
    let quote = begun.quote.clone().unwrap();
    assert_eq!(quote.attribution, forwarded_header());
    assert!(quote.html.contains("<p style=\"color:red\">On Friday?</p>"));
    // The picture in the text belongs to the quote.
    let part = mac.engine.part(mac.mailbox, id, "1".into()).await.unwrap();
    assert_eq!((&*part.content_type, &*part.bytes), ("image/png", LOGO));
    assert_eq!(
        mac.store().draft_files(mac.mailbox, id).unwrap(),
        begun.files
    );
}

#[tokio::test(start_paused = true)]
async fn an_untouched_forward_leaves_nothing() {
    let (mut mac, message) = with(&with_files(&[("application/pdf", b"pdf")])).await;
    let id = Uuid::now_v7();
    let begun = mac.forward(id, message.id).await;
    mac.put(id, begun.content.clone()).await;
    mac.save(id).await;
    assert_eq!((mac.state(id), mac.unsent()), (None, 0));
    assert_eq!(mac.store().stranded_drafts().unwrap(), []);
    assert_eq!(mac.kept_files(), 2);
    mac.close(id).await;
    assert_eq!(mac.kept_files(), 0);

    // One changed and put back as it began goes too, though it was saved.
    let begun = mac.forward(id, message.id).await;
    mac.put(id, to_cat(&begun)).await;
    let file = begun.files[0].id;
    mac.engine.remove_file(mac.mailbox, id, file).await.unwrap();
    mac.save(id).await;
    mac.settle().await;
    assert_eq!(mac.raws().len(), 1);
    mac.put(id, begun.content.clone()).await;
    mac.engine
        .restore_file(mac.mailbox, id, file)
        .await
        .unwrap();
    mac.close(id).await;
    mac.settle().await;
    assert_eq!((mac.raws().len(), mac.kept_files()), (0, 0));
    assert_eq!(mac.rows(LabelRole::Drafts).len(), 0);

    // Or the app is killed.
    mac.forward(id, message.id).await;
    assert_eq!(mac.kept_files(), 2);
    mac.killed().await;
    assert_eq!((mac.kept_files(), mac.state(id)), (0, None));
}

#[tokio::test(start_paused = true)]
async fn recipients_or_a_removed_file_alone_make_it_a_draft() {
    let raw = with_files(&[("application/pdf", b"pdf"), ("text/plain", b"text")]);
    let (mac, message) = with(&raw).await;
    let id = Uuid::now_v7();
    let begun = mac.forward(id, message.id).await;
    mac.put(id, to_cat(&begun)).await;
    mac.save(id).await;
    let opened = mac.open(mac.message(id)).await;
    // Each is called what it was as the forward began.
    assert_eq!((&opened.files, &opened.quote), (&begun.files, &begun.quote));

    let other = Uuid::now_v7();
    let begun = mac.forward(other, message.id).await;
    let [first, second] = &begun.files[..] else {
        panic!("{begun:?}");
    };
    let elsewhere = mac.engine.remove_file(mac.mailbox, other, Uuid::now_v7());
    elsewhere.await.unwrap();
    assert_eq!(mac.state(other), None);
    mac.engine
        .remove_file(mac.mailbox, other, first.id)
        .await
        .unwrap();
    assert_eq!(
        mac.store().draft_files(mac.mailbox, other).unwrap(),
        std::slice::from_ref(second)
    );
    // It can be put back, in its place, until the window closes.
    let restoring = mac.engine.restore_file(mac.mailbox, other, first.id);
    restoring.await.unwrap();
    let files = mac.store().draft_files(mac.mailbox, other).unwrap();
    assert_eq!(files, begun.files);
    mac.engine
        .remove_file(mac.mailbox, other, first.id)
        .await
        .unwrap();
    mac.save(other).await;
    mac.settle().await;
    let saved = mac.raws().into_iter().map(|raw| {
        let files = assert_forwards(&raw).into_iter();
        files
            .map(|found| found.file.name)
            .collect::<Vec<_>>()
            .join(" ")
    });
    let mut saved: Vec<String> = saved.collect();
    saved.sort();
    assert_eq!(saved, ["0.bin 1.bin", "1.bin"]);
    // Nor does what was taken out stay on the disk.
    mac.close(id).await;
    let kept = mac.kept_files();
    mac.engine.forget_removed_files(other).await.unwrap();
    assert_eq!(mac.kept_files(), kept - 1);
}

#[tokio::test(start_paused = true)]
async fn a_file_added_to_it_comes_after_the_originals() {
    let (mac, message) = with(&with_files(&[("application/pdf", b"pdf")])).await;
    let id = Uuid::now_v7();
    mac.forward(id, message.id).await;
    let (name, kind) = ("more.txt".to_owned(), "text/plain".to_owned());
    let holds = FileSource::Bytes(b"more".to_vec());
    let attaching = mac.engine.attach_file(mac.mailbox, id, name, kind, holds);
    attaching.await.unwrap();
    mac.save(id).await;
    mac.settle().await;
    let raw = &mac.raws()[0];
    let files = assert_forwards(raw);
    assert_eq!(files[0].decode(raw), b"pdf");
    assert_eq!(files[1].decode(raw), b"more");
}

#[tokio::test(start_paused = true)]
async fn it_starts_a_thread_of_its_own_and_the_original_is_not_answered() {
    let (mac, message) = with(&with_files(&[("application/pdf", b"pdf")])).await;
    let id = Uuid::now_v7();
    let begun = mac.forward(id, message.id).await;
    mac.go_offline().await;
    mac.put(id, to_cat(&begun)).await;
    mac.save(id).await;
    let draft = mac.message(id);
    let thread = || mac.store().thread_of(mac.mailbox, draft).unwrap().unwrap();
    // As the server has yet to hear of it, and after.
    assert_eq!(thread(), draft);
    assert_eq!(mac.shown(draft).snippet, "On Friday?");
    mac.go_online().await;
    mac.settle().await;
    assert_ne!(thread(), message.thread_id);

    // Sent from another Mac, that opened it.
    let other = Mac::on(&mac.server, mac.mailbox).await;
    let theirs = other.open(draft).await;
    assert_eq!(theirs.content, to_cat(&begun));
    assert_eq!(names(&theirs), ["0.bin"]);
    let quote = theirs.quote.unwrap();
    assert_eq!(quote.attribution, forwarded_header());
    let sending = other.engine.send_draft(other.mailbox, theirs.id);
    sending.await.unwrap();
    other.settle().await;
    mac.settle().await;
    assert_eq!(mac.answers(), [None]);
    assert_eq!(assert_forwards(&mac.sent()[0]).len(), 1);
    for mac in [&mac, &other] {
        assert!(!mac.shown(message.id).flags.contains(&Flag::Answered));
        let sent = mac.rows(LabelRole::Sent);
        assert_eq!((sent.len(), sent[0].message_count), (1, 1));
        assert_ne!(sent[0].thread_id, message.thread_id);
    }
}

#[tokio::test(start_paused = true)]
async fn every_copy_of_it_is_the_same_forward() {
    let (mut mac, message) = with(&with_files(&[("application/pdf", b"pdf")])).await;
    let before = mac.backup();
    let id = Uuid::now_v7();
    let begun = mac.forward(id, message.id).await;
    let typing = |text: &str| DraftContent {
        text: text.into(),
        ..to_cat(&begun)
    };
    mac.put(id, typing("Start")).await;
    mac.save(id).await;
    mac.settle().await;
    let all = |mac: &Mac, count: usize| {
        let raws = mac.raws();
        assert_eq!(raws.len(), count);
        for raw in raws {
            assert_eq!(assert_forwards(&raw)[0].decode(&raw), b"pdf");
        }
    };
    // Two Macs change it.
    let other = Mac::on(&mac.server, mac.mailbox).await;
    let theirs = other.open(mac.message(id)).await.id;
    mac.put(id, typing("Mine")).await;
    other.put(theirs, typing("Theirs")).await;
    mac.save(id).await;
    mac.settle().await;
    other.save(theirs).await;
    other.settle().await;
    all(&mac, 2);
    // The server is restored to before it.
    mac.restored_with(before).await;
    mac.settle().await;
    all(&mac, 1);
    // It is typed into as it waits to be sent, which is a draft of its own.
    mac.go_offline().await;
    mac.engine.send_draft(mac.mailbox, id).await.unwrap();
    mac.put(id, typing("And this")).await;
    mac.save(id).await;
    mac.killed().await;
    mac.server.set_offline(false);
    mac.idle_after(|| mac.engine.start()).await;
    mac.settle().await;
    all(&mac, 1);
    // After that has gone too.
    mac.engine.send_draft(mac.mailbox, id).await.unwrap();
    mac.settle().await;
    assert_eq!(mac.answers(), [None; 2]);
    for raw in mac.sent() {
        assert_eq!(assert_forwards(&raw)[0].decode(&raw), b"pdf");
    }
}

#[tokio::test(start_paused = true)]
async fn an_untouched_one_can_be_sent_once_it_is_to_somebody_and_not_before() {
    let (mac, message) = with(&original()).await;
    let id = Uuid::now_v7();
    let begun = mac.forward(id, message.id).await;
    let refused = mac.engine.send_draft(mac.mailbox, id).await;
    assert!(matches!(refused, Err(EngineError::SendRefused(_))));
    assert_eq!(mac.state(id), None);
    mac.put(id, to_cat(&begun)).await;
    mac.engine.send_draft(mac.mailbox, id).await.unwrap();
    mac.settle().await;
    assert_eq!(assert_forwards(&mac.sent()[0]), []);
}

#[tokio::test(start_paused = true)]
async fn its_files_are_downloaded_first_by_themselves_and_it_says_how_far() {
    let (mac, message, files) = with_large().await;
    let id = Uuid::now_v7();
    let (arrived, go_on) = mac.server.gate(to(part_path(&message, "3")));
    let forwarding = mac.forward(id, message.id);
    let looking = async {
        arrived.await.unwrap();
        // The first is here, and the second is on its way.
        let [under_way] = &mac.engine.beginnings()[..] else {
            panic!("one is about to begin");
        };
        assert_eq!((under_way.id, under_way.is_waiting), (id, false));
        assert_eq!(
            (under_way.received, under_way.total),
            (1_200_000, 2_100_000)
        );
        // It is no download that the reader offers to stop.
        assert_eq!(mac.engine.attachment_downloads(), []);
        go_on.send(()).unwrap();
    };
    let (begun, ()) = tokio::join!(forwarding, looking);
    assert_eq!(mac.engine.beginnings(), []);
    assert!(mac.holds(&begun) == files);
    // Never the whole message.
    let whole = Box::leak(format!("/raw/{}", message.raw).into_boxed_str());
    assert_eq!(mac.server.requests_to(whole).len(), 0);
    // Again, with no network.
    mac.go_offline().await;
    let again = mac.forward(Uuid::now_v7(), message.id).await;
    assert!(mac.holds(&again) == files);
}

#[tokio::test(start_paused = true)]
async fn it_goes_on_after_a_lost_connection() {
    let (mac, message, files) = with_large().await;
    // Within the first, and then before the second has begun.
    mac.server.cut_next(to(part_path(&message, "2")), 500_000);
    let failure = || Err(support::mac::cut());
    mac.server
        .fail_next(to(part_path(&message, "3")), failure());
    mac.server
        .fail_next(to(part_path(&message, "3")), failure());
    let begun = mac.forward(Uuid::now_v7(), message.id).await;
    assert!(mac.holds(&begun) == files);
    let asked = mac.server.requests_to(part_path(&message, "2"));
    assert_eq!(asked[1].range.as_deref(), Some("bytes=500000-"));
}

#[tokio::test(start_paused = true)]
async fn what_cant_be_downloaded_begins_nothing() {
    let (mac, message, files) = with_large().await;
    mac.engine
        .body(mac.mailbox, message.id, false)
        .await
        .unwrap();
    let id = Uuid::now_v7();
    let begin = async || {
        let begun = mac.engine.begin_forward(mac.mailbox, id, message.id, 0);
        begun.await.map(|_| ())
    };
    mac.go_offline().await;
    assert_eq!(begin().await, Err(EngineError::Offline));
    mac.go_online().await;
    let unanswered = mac.server.requests_to(part_path(&message, "2")).len();
    // It stops part-way, for as long as anyone waits.
    let path = part_path(&message, "3");
    mac.server.cut_next(to(path), 300_000);
    let asked = AtomicUsize::new(0);
    let again =
        move |request: &Request| to(path)(request) && asked.fetch_add(1, Ordering::SeqCst) > 0;
    mac.server.fail_always(again, Duration::ZERO, None);
    assert_eq!(begin().await, Err(EngineError::Offline));
    let before = mac.server.requests_to(path).len();
    assert!(before > 1);
    assert_eq!((mac.kept_files(), mac.state(id)), (0, None));
    assert_eq!(mac.engine.beginnings(), []);
    mac.server.recover();
    let begun = mac.forward(id, message.id).await;
    assert!(mac.holds(&begun) == files);
    // What came of the first was kept, and the second goes on from where it stopped.
    let asked = mac.server.requests_to(part_path(&message, "2"));
    assert_eq!(asked.len() - unanswered, 1);
    let asked = &mac.server.requests_to(path)[before..];
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0].range.as_deref(), Some("bytes=300000-"));
}

#[tokio::test(start_paused = true)]
async fn giving_up_on_it_stops_the_download_unless_the_reader_wants_that_too() {
    for is_wanted in [false, true] {
        let (mac, message, files) = with_large().await;
        let id = Uuid::now_v7();
        let (arrived, go_on) = mac.server.gate(to(part_path(&message, "2")));
        let dir = tempfile::tempdir().unwrap();
        let copy = dir.path().join("copy");
        let forwarding = mac.engine.begin_forward(mac.mailbox, id, message.id, 0);
        let reading = async {
            let asked = AttachmentId {
                mailbox_id: mac.mailbox,
                message_id: message.id,
                raw: message.raw.clone(),
                part: "2".into(),
            };
            if is_wanted {
                mac.engine
                    .copy_attachment(asked, copy.clone())
                    .await
                    .unwrap();
            }
        };
        let giving_up = async {
            arrived.await.unwrap();
            tokio::time::sleep(Duration::from_secs(1)).await;
            mac.engine.cancel_beginning(id);
            tokio::time::sleep(Duration::from_secs(1)).await;
            assert_eq!(mac.engine.beginnings(), []);
            let left = mac.engine.attachment_downloads().len();
            assert_eq!(left, usize::from(is_wanted));
            let _ = go_on.send(());
            // For as long as it would take to come.
            tokio::time::sleep(Duration::from_secs(60)).await;
        };
        let (begun, (), ()) = tokio::join!(forwarding, reading, giving_up);
        let come = mac.dir.path().join("engine").join(ATTACHMENTS_DIR);
        let come = come.join(format!("{}-2", message.raw));
        assert_eq!(come.exists(), is_wanted);
        assert_eq!(begun.map(|_| ()), Err(EngineError::Cancelled));
        if is_wanted {
            assert!(std::fs::read(&copy).unwrap() == files[0]);
        }
        assert_eq!((mac.kept_files(), mac.state(id)), (0, None));
        assert_eq!(mac.server.requests_to(part_path(&message, "3")).len(), 0);
        // Another try works.
        let begun = mac.forward(id, message.id).await;
        assert!(mac.holds(&begun) == files);
    }
}

#[tokio::test(start_paused = true)]
async fn files_with_no_room_stay_behind_and_are_named_wherever_it_opens_here() {
    let large = holding(9_000_000, 0);
    let kind = "application/pdf";
    let raw = with_files(&[
        (kind, &large),
        (kind, &large),
        (kind, &large),
        (kind, b"small"),
    ]);
    let (mut mac, message) = with(&raw).await;
    let id = Uuid::now_v7();
    let begun = mac.forward(id, message.id).await;
    assert_eq!(names(&begun), ["0.bin", "1.bin", "3.bin"]);
    let left_out = [LeftOut {
        name: "2.bin".into(),
        size: 9_000_000,
        why: WhyLeftOut::TooLarge,
    }];
    assert_eq!(begun.left_out, left_out);
    // What can't come along isn't downloaded.
    for (part, times) in [("2", 1), ("3", 1), ("4", 0), ("5", 1)] {
        let asked = mac.server.requests_to(part_path(&message, part));
        assert_eq!(asked.len(), times, "part {part}");
    }

    mac.put(id, to_cat(&begun)).await;
    let state = mac.state(id).unwrap();
    assert!(state.length <= MAX_RAW_BYTES as u64 && state.room.is_some());
    mac.save(id).await;
    mac.settle().await;
    mac.killed().await;
    mac.idle_after(|| mac.engine.start()).await;
    let opened = mac.open(mac.message(id)).await;
    assert_eq!((opened.id, &opened.left_out[..]), (id, &left_out[..]));
    // Nothing in the message says so.
    let other = Mac::on(&mac.server, mac.mailbox).await;
    let theirs = other.open(mac.message(id)).await;
    assert_eq!((names(&theirs).len(), theirs.left_out), (3, vec![]));
    // Sent, and typed into again.
    mac.go_offline().await;
    mac.engine.send_draft(mac.mailbox, id).await.unwrap();
    let content = DraftContent {
        text: "More".into(),
        ..to_cat(&begun)
    };
    mac.put(id, content).await;
    mac.save(id).await;
    assert_eq!(mac.open(mac.message(id)).await.left_out, left_out);
}

#[tokio::test(start_paused = true)]
async fn the_quote_counts_towards_what_its_files_have_room_for() {
    let picture = "QUJD".repeat(5_000_000);
    let raw = with_files(&[("application/pdf", &holding(6_000_000, 0))]);
    let raw = String::from_utf8(raw).unwrap();
    let raw = raw.replace("YSBsb2dv", &picture);
    let (mac, message) = with(raw.as_bytes()).await;
    let begun = mac.forward(Uuid::now_v7(), message.id).await;
    assert_eq!(names(&begun), [""; 0]);
    assert_eq!(begun.left_out.len(), 1);
    assert!(!begun.quote.unwrap().is_shortened);
}

/// Until this Mac hears of it from the server, all of a message sent from here is here. After that a
/// large file of it is like that of any other.
#[tokio::test(start_paused = true)]
async fn one_that_was_sent_from_here_is_forwarded_and_never_says_who_had_a_blind_copy() {
    let (mac, _) = with(&original()).await;
    let sent = Uuid::now_v7();
    let holds = holding(2_000_000, 3);
    let content = DraftContent {
        to: "Ada <ada@example.org>".into(),
        bcc: "secret@example.org".into(),
        subject: "Plans".into(),
        text: "See attached.".into(),
        ..DraftContent::default()
    };
    mac.put(sent, content).await;
    let (name, kind) = ("plans.pdf".to_owned(), "application/pdf".to_owned());
    let source = FileSource::Bytes(holds.clone());
    let attaching = mac
        .engine
        .attach_file(mac.mailbox, sent, name, kind, source);
    attaching.await.unwrap();
    let message = mac.message(sent);
    mac.server.fail_always(to("/changes"), Duration::ZERO, None);
    mac.engine.send_draft(mac.mailbox, sent).await.unwrap();
    mac.settle().await;
    assert_eq!(mac.sent().len(), 1);
    mac.go_offline().await;
    let begun = mac.forward(Uuid::now_v7(), message).await;
    assert_eq!(names(&begun), ["plans.pdf"]);
    assert!(mac.holds(&begun) == std::slice::from_ref(&holds));

    mac.server.recover();
    mac.go_online().await;
    mac.settle().await;
    let part = part_path(&mac.shown(message), "2");
    mac.go_offline().await;
    let begin = mac
        .engine
        .begin_forward(mac.mailbox, Uuid::now_v7(), message, 0);
    assert_eq!(begin.await.map(|_| ()), Err(EngineError::Offline));
    mac.go_online().await;
    let before = mac.server.requests_to(part).len();
    let begun = mac.forward(Uuid::now_v7(), message).await;
    assert_eq!(names(&begun), ["plans.pdf"]);
    assert!(mac.holds(&begun) == [holds]);
    assert_eq!(mac.server.requests_to(part).len(), before + 1);
    let attribution = begun.quote.unwrap().attribution;
    assert!(attribution.ends_with("\nSubject: Plans\nTo: Ada <ada@example.org>"));
    assert!(!attribution.contains("secret"));
}

#[tokio::test(start_paused = true)]
async fn a_message_that_is_here_whole_is_forwarded_offline() {
    let raw = with_files(&[("application/pdf", &holding(300_000, 0))]);
    let (mac, message) = with(&raw).await;
    let body = mac.engine.body(mac.mailbox, message.id, false);
    body.await.unwrap();
    mac.go_offline().await;
    let begun = mac.forward(Uuid::now_v7(), message.id).await;
    assert!(mac.holds(&begun) == [holding(300_000, 0)]);
}

#[tokio::test(start_paused = true)]
async fn what_cant_be_replied_to_cant_be_forwarded() {
    let (mac, message) = with(&original()).await;
    let begin = async |mac: &Mac, message: Uuid| {
        let begun = mac
            .engine
            .begin_forward(mac.mailbox, Uuid::now_v7(), message, 0);
        begun.await.map(|_| ()).unwrap_err()
    };
    assert_eq!(begin(&mac, Uuid::now_v7()).await, EngineError::NotFound);
    let draft = Uuid::now_v7();
    mac.write_and_save(draft, "a draft").await;
    assert_eq!(begin(&mac, mac.message(draft)).await, EngineError::NotFound);
    mac.label(message.id, LabelRole::Trash).await;
    assert_eq!(begin(&mac, message.id).await, EngineError::NotFound);
}

/// It is moved to Trash while its files download.
#[tokio::test(start_paused = true)]
async fn an_original_that_goes_meanwhile_begins_nothing() {
    let (mac, message, _) = with_large().await;
    let id = Uuid::now_v7();
    let (arrived, go_on) = mac.server.gate(to(part_path(&message, "3")));
    let forwarding = mac.engine.begin_forward(mac.mailbox, id, message.id, 0);
    let deleting = async {
        arrived.await.unwrap();
        mac.label(message.id, LabelRole::Trash).await;
        go_on.send(()).unwrap();
    };
    let (begun, ()) = tokio::join!(forwarding, deleting);
    assert_eq!(begun.map(|_| ()), Err(EngineError::NotFound));
    assert_eq!(mac.kept_files(), 0);
}

/// Another Mac's copy of a forward that says anything more isn't guessed at.
#[tokio::test(start_paused = true)]
async fn one_that_another_app_changed_isnt_opened() {
    let (mac, message) = with(&original()).await;
    let id = Uuid::now_v7();
    let begun = mac.forward(id, message.id).await;
    mac.put(id, to_cat(&begun)).await;
    mac.save(id).await;
    mac.settle().await;
    let draft = mac.message(id);
    let raw = String::from_utf8(mac.raws().remove(0)).unwrap();
    let changed = raw.replace("</body>", "<p>More</p></body>");
    assert_ne!(changed, raw);
    let saving = changed.as_bytes();
    mac.server.save_elsewhere(mac.mailbox, draft, saving);
    let other = Mac::on(&mac.server, mac.mailbox).await;
    let opened = other.engine.open_draft(other.mailbox, draft).await;
    assert_eq!(opened.map(|_| ()), Err(EngineError::DraftNotPlain));
}

/// The engine is updated with a reply unfinished, and only here.
#[tokio::test(start_paused = true)]
async fn a_reply_from_before_forwards_still_opens() {
    let (mut mac, message) = with(&original()).await;
    let id = Uuid::now_v7();
    let begun = mac.reply(id, message.id, ReplyTo::Sender).await;
    let content = DraftContent {
        text: "Half a".into(),
        ..begun.content.clone()
    };
    mac.server.fail_always(is_put, Duration::ZERO, None);
    mac.put(id, content.clone()).await;
    mac.save(id).await;
    let draft = mac.message(id);
    let path = mac.dir.path().join("engine/store.sqlite");
    let elsewhere = tempfile::tempdir().unwrap();
    mac.engine = support::mac::open(&mac.server, elsewhere.path(), &mac.clock).0;
    let conn = rusqlite::Connection::open(path).unwrap();
    conn.execute_batch(
        "ALTER TABLE drafts DROP COLUMN was_sent;
         ALTER TABLE drafts DROP COLUMN may_repeat;
         ALTER TABLE messages DROP COLUMN was_sent;
         DROP TABLE reply_files;
         ALTER TABLE replies DROP COLUMN is_forward;
         ALTER TABLE replies DROP COLUMN left_out;
         ALTER TABLE mailboxes DROP COLUMN name;
         PRAGMA user_version = 17;",
    )
    .unwrap();
    drop(conn);
    mac.killed().await;
    let opened = mac.open(draft).await;
    assert_eq!((opened.id, &opened.content), (id, &content));
    assert_eq!((&opened.quote, &opened.left_out), (&begun.quote, &vec![]));
    mac.server.recover();
    mac.idle_after(|| mac.engine.start()).await;
    mac.settle().await;
    assert_quotes(&mac.raws()[0]);
    assert_eq!(mac.place(id), (DraftPlace::Server, true));
}

#[tokio::test(start_paused = true)]
async fn the_largest_one_that_begins_can_be_sent_to_many() {
    let raw = with_files(&[("application/pdf", &holding(19_000_000, 0))]);
    let (mac, message) = with(&raw).await;
    let id = Uuid::now_v7();
    let begun = mac.forward(id, message.id).await;
    assert_eq!((names(&begun).len(), begun.left_out.len()), (1, 0));
    let to: Vec<String> = (0..500).map(|n| format!("person{n}@example.org")).collect();
    let content = DraftContent {
        to: to.join(", "),
        ..begun.content
    };
    mac.put(id, content).await;
    mac.engine.send_draft(mac.mailbox, id).await.unwrap();
    mac.settle().await;
    let raw = mac.sent().remove(0);
    let (draft, found) = read_draft_and_files(&raw).unwrap();
    assert!(raw.len() <= MAX_RAW_BYTES);
    let files: Vec<_> = found.into_iter().skip(1).map(|found| found.file).collect();
    assert!(frame_draft(&draft, &files).bytes.len() < 64 * 1024);
}

/// The reader's own download would say at once that there is no connection. With a forward that has
/// had some of its files waiting for it too, it goes on.
#[tokio::test(start_paused = true)]
async fn a_download_that_it_joins_goes_on_after_a_lost_connection() {
    let (mac, message, files) = with_large().await;
    let path = part_path(&message, "3");
    let (arrived, go_on) = mac.server.gate(to(path));
    mac.server.fail_next(to(path), Err(support::mac::cut()));
    let dir = tempfile::tempdir().unwrap();
    let asked = AttachmentId {
        mailbox_id: mac.mailbox,
        message_id: message.id,
        raw: message.raw.clone(),
        part: "3".into(),
    };
    let reading = mac.engine.copy_attachment(asked, dir.path().join("copy"));
    let id = Uuid::now_v7();
    let forwarding = async {
        arrived.await.unwrap();
        let begin = mac.engine.begin_forward(mac.mailbox, id, message.id, 0);
        let losing = async {
            let has_first = || {
                let beginnings = mac.engine.beginnings();
                beginnings.iter().any(|b| b.received == 1_200_000)
            };
            while !has_first() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
            go_on.send(()).unwrap();
        };
        tokio::join!(begin, losing).0
    };
    let (read, begun) = tokio::join!(reading, forwarding);
    assert!(mac.holds(&begun.unwrap()) == files);
    assert_eq!(read, Ok(()));
}

#[tokio::test(start_paused = true)]
async fn how_far_it_says_it_is_never_goes_back() {
    let files: Vec<Vec<u8>> = (0..4).map(|n| holding(700_000, n)).collect();
    let named: Vec<_> = files.iter().map(|f| ("application/pdf", &**f)).collect();
    let (mac, message) = with(&with_files(&named)).await;
    let mut forwarding = Box::pin(mac.forward(Uuid::now_v7(), message.id));
    let mut said = Vec::new();
    let begun = loop {
        tokio::select! {
            biased;
            () = mac.recorder.downloads.notified() => {
                said.extend(mac.engine.beginnings().iter().map(|b| b.received));
            }
            begun = &mut forwarding => break begun,
        }
    };
    assert!(mac.holds(&begun) == files);
    assert!(said.len() > 8 && said.is_sorted(), "{said:?}");
    assert_eq!(said.last(), Some(&2_800_000));
}

/// Puts a pipe where this file is. Whatever opens it waits for the test to write there.
fn pipe_at(path: &std::path::Path, dir: &std::path::Path) -> std::path::PathBuf {
    std::fs::remove_file(path).unwrap();
    let made = std::process::Command::new("mkfifo").arg(path).status();
    assert!(made.unwrap().success());
    // Outside the folder, whose own is deleted.
    let other = dir.join(Uuid::now_v7().to_string());
    std::fs::hard_link(path, &other).unwrap();
    other
}

/// What it has is let go of once the server has it, which can be as it is read.
#[tokio::test(flavor = "multi_thread")]
async fn one_sent_from_here_whose_files_go_as_they_are_read_is_downloaded() {
    // As the original is read for its text, and then as one of its files is copied.
    for is_read_before in [false, true] {
        let (mac, _) = with(&original()).await;
        let sent = Uuid::now_v7();
        let holds = holding(2_000_000, 3);
        let content = DraftContent {
            to: "Ada <ada@example.org>".into(),
            ..DraftContent::default()
        };
        mac.put(sent, content).await;
        let source = FileSource::Bytes(holds.clone());
        let (name, kind) = ("plans.pdf".to_owned(), "application/pdf".to_owned());
        let attaching = mac
            .engine
            .attach_file(mac.mailbox, sent, name, kind, source);
        let file = attaching.await.unwrap();
        let path = mac.store().file_path(mac.mailbox, sent, file.id);
        let path = path.unwrap().unwrap();
        let message = mac.message(sent);
        mac.server.fail_always(to("/changes"), Duration::ZERO, None);
        mac.engine.send_draft(mac.mailbox, sent).await.unwrap();
        while mac.sent().is_empty() {
            mac.engine.network_changed();
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
        if is_read_before {
            let id = Uuid::now_v7();
            mac.forward(id, message).await;
            mac.engine.forget_removed_files(id).await.unwrap();
        }
        let pipe = pipe_at(&path, mac.dir.path());
        let letting_go = async {
            // It is waiting for the pipe by now, or finds that the file has gone.
            tokio::time::sleep(Duration::from_millis(300)).await;
            mac.server.recover();
            while path.exists() {
                mac.engine.network_changed();
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            // It waits too, for ever if nothing reads there after all.
            let pipe = pipe.clone();
            std::thread::spawn(move || std::fs::File::options().write(true).open(pipe));
        };
        let begin = mac
            .engine
            .begin_forward(mac.mailbox, Uuid::now_v7(), message, 0);
        let (begun, ()) = tokio::join!(begin, letting_go);
        assert!(mac.holds(&begun.unwrap()) == [holds]);
    }
}

/// Runs this with one thread for all that waits for the disk, so that what is asked of that queues.
fn on_one_thread(test: impl Future<Output = ()>) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .max_blocking_threads(1)
        .build();
    runtime.unwrap().block_on(test);
}

/// Lets what is under way get on for about so long.
async fn get_on(steps: usize) {
    for _ in 0..steps {
        std::thread::sleep(Duration::from_micros(100));
        for _ in 0..5 {
            tokio::task::yield_now().await;
        }
    }
}

/// An original that is all here, with small files.
fn small_files() -> Vec<u8> {
    let holds = holding(50_000, 0);
    with_files(&[("application/pdf", &holds[..]); 6])
}

#[test]
fn giving_up_as_a_file_is_copied_leaves_nothing_of_it() {
    on_one_thread(async {
        let (mac, message) = with(&small_files()).await;
        let body = mac.engine.body(mac.mailbox, message.id, false);
        body.await.unwrap();
        let mut given_up = 0;
        for steps in 0..60 {
            let id = Uuid::now_v7();
            let begin = mac.engine.begin_forward(mac.mailbox, id, message.id, 0);
            let giving_up = async {
                get_on(steps).await;
                let busy = || std::thread::sleep(Duration::from_millis(5));
                let busy = tokio::task::spawn_blocking(busy);
                get_on(3).await;
                mac.engine.cancel_beginning(id);
                busy.await.unwrap();
            };
            let (begun, ()) = tokio::join!(begin, giving_up);
            match begun {
                Ok(_) => mac.engine.forget_removed_files(id).await.unwrap(),
                Err(error) => {
                    assert_eq!(error, EngineError::Cancelled);
                    given_up += 1;
                }
            }
            // After whatever was still queued.
            for _ in 0..3 {
                tokio::task::spawn_blocking(|| ()).await.unwrap();
            }
            assert_eq!(mac.kept_files(), 0, "after {steps} steps");
        }
        assert!(given_up > 10, "{given_up}");
    });
}

#[test]
fn signing_out_as_the_files_are_copied_is_no_other_failure() {
    on_one_thread(async {
        let mut signed_out = 0;
        for steps in (0..40).chain(0..40) {
            let (mac, message) = with(&small_files()).await;
            let body = mac.engine.body(mac.mailbox, message.id, false);
            body.await.unwrap();
            let id = Uuid::now_v7();
            let begin = mac.engine.begin_forward(mac.mailbox, id, message.id, 0);
            let signing_out = async {
                get_on(steps).await;
                mac.engine.sign_out().await.unwrap();
            };
            let (begun, ()) = tokio::join!(begin, signing_out);
            if let Err(error) = begun {
                assert_eq!(error, EngineError::SignedOut, "after {steps} steps");
                signed_out += 1;
            }
            let left = std::process::Command::new("find")
                .arg(mac.dir.path())
                .output();
            let left = String::from_utf8(left.unwrap().stdout).unwrap();
            assert!(!mac.dir.path().join("engine").exists(), "{steps}: {left}");
        }
        assert!(signed_out > 5, "{signed_out}");
    });
}

/// The HTML names it where a quote keeps nothing, so it is no attachment that the server lists.
#[tokio::test(start_paused = true)]
async fn a_part_that_the_quote_does_not_show_is_attached() {
    let raw = String::from_utf8(original()).unwrap();
    let raw = raw.replace("<img src=\"cid:logo\">", "<img srcset=\"cid:logo 2x\">");
    let (mac, message) = with(raw.as_bytes()).await;
    assert_eq!(message.attachments, []);
    let begun = mac.forward(Uuid::now_v7(), message.id).await;
    assert_eq!(mac.holds(&begun), [LOGO]);
}
