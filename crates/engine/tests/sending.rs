//! Sending drafts: each goes out once, and whatever stops one leaves its text a draft
//! (docs/engine.md, "Sending").

mod support;

use std::time::Duration;

use posthouse_engine::engine::EngineError;
use posthouse_engine::store::{
    DraftContent, DropReason, DroppedAction, LabelChange, LabelsDone, RecipientField, ReplyTo,
    SendRefusal, Unwanted,
};
use posthouse_engine::sync::transport::{Method, Request};
use posthouse_mime::{Draft, build_draft, read_draft_and_files};
use posthouse_protocol::{Change, Flag, LabelRole, Message};
use support::mac::{
    ANSWER, FORWARD, Mac, check_listed, original, original_with_file, read, subject_of,
};
use support::{problem, saves, sends, sha256, to};
use uuid::Uuid;

/// Something that can be sent.
fn letter(text: &str) -> DraftContent {
    DraftContent {
        to: "Ada <ada@example.org>".into(),
        bcc: "secret@example.org".into(),
        subject: subject_of(text),
        text: text.into(),
        ..DraftContent::default()
    }
}

/// The same, as another Mac saves it.
fn letter_elsewhere(text: &str) -> Vec<u8> {
    let content = letter(text);
    build_draft(&Draft {
        from: "joel@example.com".into(),
        to: content.to,
        bcc: content.bcc,
        subject: content.subject,
        text: content.text,
        message_id: "elsewhere@example.com".into(),
        ..Draft::default()
    })
}

trait Sends {
    async fn type_letter(&self, id: Uuid, text: &str);
    async fn send(&self, id: Uuid) -> Result<(), EngineError>;
    async fn assert_asks_before_a_second_copy(&self, id: Uuid, text: &str);
    async fn write_and_send(&self, id: Uuid, text: &str);
    fn went_out(&self) -> Vec<String>;
    fn uncertain(&self) -> Vec<String>;
    fn waits(&self) -> Vec<Uuid>;
    fn dropped(&self) -> Vec<DroppedAction>;
    fn sent_actions(&self) -> Vec<(Uuid, String, Uuid)>;
    async fn trash(&self, message: Uuid) -> LabelsDone;
    async fn settle(&self);
    async fn settle_once(&self);
    fn assert_kept_as_draft(&self, text: &str);
    async fn saved(&self, text: &str) -> Uuid;
    fn assert_told(&self, id: Uuid, text: &str, why: &DropReason);
    async fn sent_and_deleted_elsewhere(&self, draft: Uuid);
}

impl Sends for Mac {
    async fn type_letter(&self, id: Uuid, text: &str) {
        let written = self.engine.write_draft(self.mailbox, id, letter(text));
        written.await.unwrap();
    }

    async fn send(&self, id: Uuid) -> Result<(), EngineError> {
        self.engine.send_draft(self.mailbox, id).await
    }

    /// The message went already, so Send asks first, and changes nothing. It goes once the person
    /// says yes.
    async fn assert_asks_before_a_second_copy(&self, id: Uuid, text: &str) {
        let before = self.dropped();
        let asks = Err(EngineError::SendRefused(SendRefusal::AlreadySent));
        assert_eq!(self.send(id).await, asks);
        self.settle().await;
        assert_eq!(self.went_out(), [""; 0]);
        assert_eq!(self.dropped(), before);
        self.assert_kept_as_draft(text);

        let sending = self.engine.send_draft_again(self.mailbox, id);
        sending.await.unwrap();
        self.settle().await;
        assert_eq!(self.went_out(), [text]);
        assert_eq!(self.dropped(), []);
    }

    async fn write_and_send(&self, id: Uuid, text: &str) {
        self.type_letter(id, text).await;
        self.send(id).await.unwrap();
    }

    /// The text of each message the server has let go out.
    fn went_out(&self) -> Vec<String> {
        let mut raws = Vec::new();
        self.server.edit(self.mailbox, |mailbox| {
            raws = mailbox.done.delivered.clone()
        });
        raws.iter().map(|raw| self.text_of(raw)).collect()
    }

    /// And of each whose Delivery is uncertain.
    fn uncertain(&self) -> Vec<String> {
        let mut raws = Vec::new();
        self.server.edit(self.mailbox, |mailbox| {
            raws = mailbox.done.uncertain.clone()
        });
        raws.iter().map(|raw| self.text_of(raw)).collect()
    }

    fn waits(&self) -> Vec<Uuid> {
        self.store().sending(self.mailbox).unwrap()
    }

    fn dropped(&self) -> Vec<DroppedAction> {
        self.store().dropped_actions().unwrap()
    }

    /// The sends the server has answered: which draft, its raw message and `first_tried_in`.
    fn sent_actions(&self) -> Vec<(Uuid, String, Uuid)> {
        let acted = self.server.acted(self.mailbox).into_iter();
        acted
            .filter_map(|action| match action.change {
                Change::Send {
                    message_id,
                    raw,
                    first_tried_in,
                    ..
                } => Some((message_id, raw, first_tried_in)),
                _ => None,
            })
            .collect()
    }

    async fn trash(&self, message: Uuid) -> LabelsDone {
        let change = LabelChange {
            message_ids: vec![message],
            add: vec![self.server.label(self.mailbox, LabelRole::Trash)],
            remove: vec![],
        };
        let changing = self.engine.change_labels(self.mailbox, vec![change], None);
        changing.await.unwrap()
    }

    /// Syncs until nothing waits.
    async fn settle(&self) {
        for _ in 0..20 {
            self.engine.sync_now();
            tokio::time::sleep(Duration::from_secs(2)).await;
            if self.unsent() == 0 {
                break;
            }
        }
        self.engine.sync_now();
        tokio::time::sleep(Duration::from_secs(2)).await;
    }

    /// One sync, and what that begins.
    async fn settle_once(&self) {
        self.engine.sync_now();
        tokio::time::sleep(Duration::from_secs(2)).await;
    }

    /// Nothing waits, the text is one draft, here and on the server, and it can be written on.
    fn assert_kept_as_draft(&self, text: &str) {
        assert_eq!(self.unsent(), 0);
        assert_eq!(self.waits(), [] as [Uuid; 0]);
        let on_server = self.on_server();
        assert_eq!(on_server.iter().filter(|t| *t == text).count(), 1);
        let subject = subject_of(text);
        let listed = self.listed(LabelRole::Drafts);
        assert_eq!(listed.iter().filter(|s| **s == subject).count(), 1);
    }

    /// A draft that the server has.
    async fn saved(&self, text: &str) -> Uuid {
        let draft = Uuid::now_v7();
        self.type_letter(draft, text).await;
        self.save(draft).await;
        self.settle().await;
        draft
    }

    /// The person is told once that it wasn't sent, and can open what they wrote from there.
    fn assert_told(&self, id: Uuid, text: &str, why: &DropReason) {
        let dropped = self.dropped();
        assert_eq!(dropped.len(), 1, "{dropped:?}");
        assert_eq!(&dropped[0].reason, why);
        let open = dropped[0].draft.clone().unwrap();
        assert_eq!((open.id, open.content), (id, letter(text)));
    }

    /// Another Mac sends the draft, the sent Message is deleted for good, and this one hears of it.
    async fn sent_and_deleted_elsewhere(&self, draft: Uuid) {
        let message = self.message(draft);
        send_elsewhere(self, message);
        self.server.delete(self.mailbox, message);
        self.settle().await;
        assert_eq!(self.store().thread_of(self.mailbox, message).unwrap(), None);
    }
}

trait Texts {
    fn text_of(&self, raw: &str) -> String;
}

impl Texts for Mac {
    fn text_of(&self, raw: &str) -> String {
        read_draft_and_files(&self.server.raw(raw)).unwrap().0.text
    }
}

#[tokio::test(start_paused = true)]
async fn a_draft_is_sent_once_its_last_save_is_answered_and_never_in_one_batch() {
    let mac = Mac::new().await;
    let draft = Uuid::now_v7();
    mac.write_and_send(draft, "hello").await;
    mac.settle().await;

    assert_eq!(mac.went_out(), ["hello"]);
    let acted = mac.server.acted(mac.mailbox);
    let [save, send] = acted.as_slice() else {
        panic!("{acted:?}")
    };
    let Change::SaveDraft {
        message_id, raw, ..
    } = &save.change
    else {
        panic!("{save:?}")
    };
    let expected = Change::Send {
        message_id: *message_id,
        raw: raw.clone(),
        answers: None,
        first_tried_in: mac.server.history(),
        may_repeat: Some(false),
    };
    assert_eq!(send.change, expected);
    let batches = mac.server.requests_to("/actions").len();
    assert_eq!(batches, 2);
    assert_eq!(mac.listed(LabelRole::Sent), ["About hello"]);
    assert_eq!(mac.listed(LabelRole::Drafts), [""; 0]);
    assert_eq!(mac.unsent(), 0);
    assert_eq!(mac.store().draft_state(mac.mailbox, draft).unwrap(), None);
}

#[tokio::test(start_paused = true)]
async fn one_that_cant_be_sent_says_why_and_stays_open() {
    let mac = Mac::new().await;
    let many = |n: usize| {
        let people: Vec<String> = (0..n).map(|n| format!("p{n}@example.org")).collect();
        people.join(", ")
    };
    let bad = |field, text: &str| SendRefusal::BadRecipient {
        field,
        text: text.into(),
    };
    let with = |to: &str, cc: &str, bcc: &str| DraftContent {
        to: to.into(),
        cc: cc.into(),
        bcc: bcc.into(),
        text: "text".into(),
        ..DraftContent::default()
    };
    let too_large = DraftContent {
        text: "é".repeat(20 * 1024 * 1024),
        ..letter("")
    };
    let cases = [
        (with("", "", ""), SendRefusal::NobodyNamed),
        (
            with("ada@example.org, bob", "", ""),
            bad(RecipientField::To, "bob"),
        ),
        (
            with("ada@example.org", "ann@home", ""),
            bad(RecipientField::Cc, "ann@home"),
        ),
        (
            with("", "", "Ann <ann@example.org> Bob <bob@example.org>"),
            bad(
                RecipientField::Bcc,
                "Ann <ann@example.org> Bob <bob@example.org>",
            ),
        ),
        (
            with(&many(1001), "", ""),
            SendRefusal::TooManyRecipients { count: 1001 },
        ),
        (too_large, SendRefusal::TooLarge),
    ];
    for (content, refusal) in cases {
        let id = Uuid::now_v7();
        let written = mac.engine.write_draft(mac.mailbox, id, content.clone());
        written.await.unwrap();
        assert_eq!(mac.send(id).await, Err(EngineError::SendRefused(refusal)));
        assert_eq!(mac.waits(), [] as [Uuid; 0]);
        assert!(!mac.place(id).1, "nothing was queued");
    }
    let nobody = EngineError::SendRefused(SendRefusal::NobodyNamed);
    assert_eq!(
        mac.send(Uuid::now_v7()).await,
        Err(nobody),
        "never typed into"
    );

    // As many as may be, one of them twice.
    let id = Uuid::now_v7();
    let content = with(&many(1000), "P1@example.org", "");
    mac.engine
        .write_draft(mac.mailbox, id, content)
        .await
        .unwrap();
    mac.send(id).await.unwrap();
}

/// The person reads what they typed in what is said, so it never reaches the log.
#[tokio::test(start_paused = true)]
async fn nothing_of_a_refused_send_is_logged() {
    let mac = Mac::new().await;
    let id = Uuid::now_v7();
    let content = DraftContent {
        to: "hush-hush".into(),
        ..letter("private")
    };
    mac.engine
        .write_draft(mac.mailbox, id, content)
        .await
        .unwrap();
    let refused = mac.send(id).await.unwrap_err();
    assert!(!refused.to_string().contains("hush"));
    mac.server.reject_next("from-not-allowed");
    mac.write_and_send(Uuid::now_v7(), "private").await;
    mac.settle().await;

    for line in mac.recorder.logs.lock().unwrap().iter() {
        for secret in ["hush", "private", "ada@", "secret@"] {
            assert!(!line.contains(secret), "{line}");
        }
    }
}

#[tokio::test(start_paused = true)]
async fn one_in_trash_isnt_sent() {
    let mac = Mac::new().await;
    let draft = Uuid::now_v7();
    mac.type_letter(draft, "binned").await;
    mac.save(draft).await;
    mac.settle().await;
    mac.trash(mac.message(draft)).await;

    let refused = Err(EngineError::SendRefused(SendRefusal::InTrash));
    assert_eq!(mac.send(draft).await, refused);
    mac.type_letter(draft, "more").await;
    assert_eq!(
        mac.send(draft).await,
        refused,
        "nor is what was typed saved in it"
    );
    assert_eq!(mac.waits(), [] as [Uuid; 0]);
}

/// It shows in Drafts, marked, until the server has taken it, and then under Sent, though the sync
/// that says so has yet to come. It is never in both, nor in neither.
#[tokio::test(start_paused = true)]
async fn it_waits_in_drafts_and_then_is_under_sent() {
    let mac = Mac::new().await;
    let draft = Uuid::now_v7();
    mac.go_offline().await;
    mac.write_and_send(draft, "hello").await;
    let message = mac.message(draft);

    assert_eq!(mac.waits(), [message]);
    assert!(mac.rows(LabelRole::Drafts)[0].is_sending);
    assert_eq!(mac.listed(LabelRole::Sent), [""; 0]);
    let (_, sending) = mac
        .store()
        .thread_and_sending(mac.mailbox, message)
        .unwrap();
    assert_eq!(sending, [message]);

    // The answer comes, and no sync after it.
    let (asked, go_on) = mac.server.gate(|r: &Request| {
        r.path.ends_with("/changes") && r.query.iter().any(|(name, _)| name == "since")
    });
    let store = mac.store();
    let look = async {
        for _ in 0..2_000 {
            let (drafts, sent) = (mac.listed(LabelRole::Drafts), mac.listed(LabelRole::Sent));
            // The two reads may fall either side of the answer.
            if drafts.len() + sent.len() != 1 {
                let again = (mac.listed(LabelRole::Drafts), mac.listed(LabelRole::Sent));
                assert_eq!(again.0.len() + again.1.len(), 1, "{again:?}");
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    mac.server.set_offline(false);
    mac.engine.network_changed();
    asked.await.unwrap();
    go_on.send(()).unwrap();
    look.await;

    assert_eq!(mac.listed(LabelRole::Sent), ["About hello"]);
    assert_eq!(store.sending(mac.mailbox).unwrap(), [] as [Uuid; 0]);
    assert!(!mac.rows(LabelRole::Sent)[0].is_sending);
}

/// Nothing has been pulled since the answer, so only that says it was sent.
#[tokio::test(start_paused = true)]
async fn the_answer_alone_puts_it_under_sent() {
    let mac = Mac::new().await;
    let draft = Uuid::now_v7();
    mac.type_letter(draft, "hello").await;
    mac.save(draft).await;
    mac.settle().await;
    mac.server.fail_always(to("/changes"), Duration::ZERO, None);
    mac.send(draft).await.unwrap();
    tokio::time::sleep(Duration::from_secs(1)).await;

    assert_eq!(mac.went_out(), ["hello"]);
    assert_eq!(mac.listed(LabelRole::Drafts), [""; 0]);
    assert_eq!(mac.listed(LabelRole::Sent), ["About hello"]);
    assert_eq!(mac.waits(), [] as [Uuid; 0]);
    assert_eq!(mac.unsent(), 0);

    mac.server.recover();
    mac.settle().await;
    assert_eq!(mac.listed(LabelRole::Sent), ["About hello"]);
}

#[tokio::test(start_paused = true)]
async fn asked_twice_it_goes_once() {
    let mac = Mac::new().await;
    let draft = Uuid::now_v7();
    mac.write_and_send(draft, "hello").await;
    mac.send(draft).await.unwrap();
    tokio::time::sleep(Duration::from_millis(3)).await;
    let _ = mac.send(draft).await;
    mac.settle().await;

    assert_eq!(mac.went_out(), ["hello"]);
    assert_eq!(mac.dropped(), []);
}

/// The app is killed at every request, and goes on after. It goes out once, however far it got.
#[tokio::test(start_paused = true)]
async fn killed_at_any_moment_it_goes_once() {
    for requests in 0..12 {
        for loses in [false, true] {
            let mut mac = Mac::new().await;
            let draft = Uuid::now_v7();
            mac.type_letter(draft, "hello").await;
            mac.server.cut_off_after(requests);
            if loses {
                mac.server.lose_next_results();
            }
            mac.send(draft).await.unwrap();
            tokio::time::sleep(Duration::from_secs(1)).await;
            mac.killed().await;
            let waits = mac.waits().len();
            let sent = mac.listed(LabelRole::Sent).len();
            assert_eq!(waits + sent, 1, "{requests}: it waits or was sent");
            mac.server.set_offline(false);
            mac.idle_after(|| mac.engine.start()).await;
            mac.settle().await;

            assert_eq!(mac.went_out(), ["hello"], "{requests} {loses}");
            assert_eq!(mac.listed(LabelRole::Sent), ["About hello"]);
            assert_eq!(mac.listed(LabelRole::Drafts), [""; 0]);
            assert_eq!(mac.unsent(), 0);
        }
    }
}

/// Before the write that sends it, it is a draft with all its text, and nothing goes.
#[tokio::test(start_paused = true)]
async fn killed_before_it_is_queued_it_is_still_a_draft() {
    let mut mac = Mac::new().await;
    let draft = Uuid::now_v7();
    mac.type_letter(draft, "hello").await;
    mac.killed().await;
    mac.idle_after(|| mac.engine.start()).await;
    mac.settle().await;

    assert_eq!(mac.went_out(), [""; 0]);
    mac.assert_kept_as_draft("hello");
    assert_eq!(mac.open(mac.message(draft)).await.content, letter("hello"));
}

/// The connection goes with the send, which the server may have applied. The same Action goes again.
#[tokio::test(start_paused = true)]
async fn a_send_whose_answer_was_lost_goes_again_under_the_same_id() {
    for applied in [true, false] {
        let mac = Mac::new().await;
        let draft = Uuid::now_v7();
        mac.type_letter(draft, "hello").await;
        mac.save(draft).await;
        mac.settle().await;
        let lost = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = lost.clone();
        let note = move |r: &Request| {
            if sends(r) {
                seen.lock().unwrap().push(r.body.clone().unwrap());
            }
            false
        };
        mac.server.fail_always(note, Duration::ZERO, None);
        if applied {
            mac.server.lose_next_results();
        } else {
            let gone = support::mac::cut();
            mac.server.fail_next(sends, Err(gone));
        }
        mac.send(draft).await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(mac.went_out().len(), usize::from(applied));
        assert_eq!(mac.waits().len(), 1, "nobody here knows");
        // It may have gone, so nothing calls it off.
        assert_eq!(mac.trash(mac.message(draft)).await, LabelsDone::default());
        mac.settle().await;

        assert_eq!(mac.went_out(), ["hello"]);
        let bodies = lost.lock().unwrap();
        assert!(bodies.len() >= 2);
        assert!(bodies.iter().all(|body| *body == bodies[0]));
        assert_eq!(mac.dropped(), []);
    }
}

/// Every rejection, and one that a later server may have. The draft is where it was, unless it isn't
/// the one to send any more.
#[tokio::test(start_paused = true)]
async fn a_refused_send_leaves_the_text_a_draft() {
    for name in [
        "sending-not-allowed",
        "from-not-allowed",
        "domain-not-ready",
        "no-recipients",
        "bad-recipients",
        "too-many-recipients",
        "bad-message",
        "over-the-moon",
        "already-sent",
        "draft-changed",
    ] {
        let mut mac = Mac::new().await;
        let draft = Uuid::now_v7();
        mac.type_letter(draft, "hello").await;
        mac.save(draft).await;
        mac.settle().await;
        let before = mac.message(draft);
        let header = mac.headers();
        mac.server.reject_next(name);
        mac.send(draft).await.unwrap();
        tokio::time::sleep(Duration::from_secs(1)).await;

        assert_eq!(*mac.recorder.dropped.lock().unwrap(), 1, "{name}");
        // Until the person has seen it, a restart included.
        mac.killed().await;
        let dropped = mac.dropped();
        let [dropped] = dropped.as_slice() else {
            panic!("{name}: {dropped:?}")
        };
        assert!(matches!(&dropped.reason, DropReason::Rejected(why) if why.name() == Some(name)));
        assert_eq!(dropped.subject.as_deref(), Some("About hello"));
        assert_eq!(dropped.mailbox_id, Some(mac.mailbox));
        let open = dropped.draft.clone().unwrap();
        assert_eq!(open.content, letter("hello"));
        mac.idle_after(|| mac.engine.start()).await;
        mac.settle().await;

        assert_eq!(mac.went_out(), [""; 0], "{name}");
        let now = mac.message(open.id);
        assert_eq!(mac.open(now).await.content, letter("hello"));
        if ["already-sent", "draft-changed"].contains(&name) {
            assert_ne!(now, before, "{name}");
            // The first is still here, since this server only said that it had changed.
            assert_eq!(mac.on_server(), ["hello", "hello"]);
            let headers = mac.headers();
            assert_ne!(headers[0], headers[1]);
        } else {
            assert_eq!(now, before, "{name}");
            mac.assert_kept_as_draft("hello");
            assert_eq!(mac.headers(), header);
        }
        // And can be sent, though not as one that went already without a yes to that.
        if name == "already-sent" {
            let asks = Err(EngineError::SendRefused(SendRefusal::AlreadySent));
            assert_eq!(mac.send(open.id).await, asks);
            let sending = mac.engine.send_draft_again(mac.mailbox, open.id);
            sending.await.unwrap();
        } else {
            mac.send(open.id).await.unwrap();
        }
        assert_eq!(mac.dropped(), [], "it has been seen to");
        mac.settle().await;
        assert_eq!(mac.went_out(), ["hello"], "{name}");
    }
}

/// The server had no such upload: it goes again as a new Action, first tried when it was.
#[tokio::test(start_paused = true)]
async fn a_send_the_server_has_no_upload_for_is_uploaded_again() {
    let mac = Mac::new().await;
    let draft = Uuid::now_v7();
    mac.type_letter(draft, "hello").await;
    mac.save(draft).await;
    mac.settle().await;
    let puts = mac.uploads(Method::Put);
    mac.server.reject_next("raw-not-uploaded");
    mac.send(draft).await.unwrap();
    mac.settle().await;

    assert_eq!(mac.went_out(), ["hello"]);
    assert_eq!(mac.uploads(Method::Put), puts + 1);
    let acted = mac.server.acted(mac.mailbox);
    let [.., refused, sent] = acted.as_slice() else {
        panic!("{acted:?}")
    };
    assert_ne!(refused.id, sent.id);
    assert_eq!(refused.change, sent.change);
    assert_eq!(mac.dropped(), []);
}

/// Another Mac saved the draft before the last save came, so the server kept that as another, and
/// that is what goes, as a message of its own.
#[tokio::test(start_paused = true)]
async fn after_a_conflict_the_copy_is_what_is_sent() {
    let mac = Mac::new().await;
    let draft = mac.saved("first").await;
    let original = mac.message(draft);
    let first = mac.headers();
    mac.save_elsewhere(original, "theirs");
    mac.write_and_send(draft, "mine").await;
    mac.settle().await;

    assert_eq!(mac.went_out(), ["mine"]);
    assert_eq!(mac.on_server(), ["theirs"]);
    assert_eq!(mac.dropped(), []);
    let sent = mac.sent_actions();
    assert_eq!(sent.len(), 1);
    assert_ne!(sent[0].0, original);
    let header = read(&String::from_utf8(mac.server.raw(&sent[0].1)).unwrap()).message_id;
    assert_ne!(
        [header].as_slice(),
        first,
        "whoever gets both can tell them apart"
    );
    assert_eq!(mac.listed(LabelRole::Sent), ["About mine"]);
}

/// Another Mac deleted the draft for good before the last save came. Nobody can tell whether the
/// person would still send it, and a send can't be undone, so it doesn't go.
#[tokio::test(start_paused = true)]
async fn a_draft_deleted_elsewhere_before_its_last_save_isnt_sent() {
    // The last save has more typed in it, or only a new `Date`.
    for text in ["typed since", "first"] {
        let mac = Mac::new().await;
        let draft = mac.saved("first").await;
        mac.clock.sleep_through(Duration::from_secs(3600));
        mac.server.delete(mac.mailbox, mac.message(draft));
        mac.write_and_send(draft, text).await;
        mac.settle().await;

        assert_eq!(mac.went_out(), [""; 0]);
        assert_eq!(mac.sent_actions(), []);
        mac.assert_kept_as_draft(text);
        mac.assert_told(draft, text, &DropReason::DeletedElsewhere);
        assert_eq!(*mac.recorder.dropped.lock().unwrap(), 1);

        // Whoever sends it all the same means to.
        mac.send(draft).await.unwrap();
        mac.settle().await;
        assert_eq!(mac.went_out(), [text]);
        assert_eq!(mac.on_server(), [""; 0]);
        assert_eq!(mac.dropped(), []);
    }
}

/// Another Mac sent the draft, and then the sent Message was deleted for good. This one has heard
/// that it went away, but not that it was sent, which only the server can say. So it asks first.
#[tokio::test(start_paused = true)]
async fn a_draft_sent_elsewhere_and_then_deleted_isnt_sent_again() {
    for (is_offline, is_saved, text) in [
        (false, false, "first"),
        (false, false, "typed since"),
        (true, false, "first"),
        (true, false, "typed since"),
        (true, true, "typed since"),
    ] {
        for is_later in [false, true] {
            let mac = Mac::new().await;
            let draft = mac.saved("first").await;
            mac.sent_and_deleted_elsewhere(draft).await;
            if is_offline {
                mac.go_offline().await;
            }
            if is_later {
                mac.clock.sleep_through(Duration::from_secs(3600));
            }
            mac.type_letter(draft, text).await;
            if is_saved {
                mac.save(draft).await;
            }
            mac.send(draft).await.unwrap();
            if is_offline {
                mac.go_online().await;
            }
            mac.settle().await;

            println!("offline {is_offline}, saved {is_saved}, later {is_later}, {text}");
            assert_eq!(mac.went_out(), [""; 0]);
            assert_eq!(mac.sent_actions(), []);
            mac.assert_kept_as_draft(text);
            mac.assert_told(draft, text, &DropReason::SentElsewhere);
        }
    }
}

/// Another Mac deleted the draft for good, unsent, and this one has heard. Whoever sends it from
/// the window that is still open means to.
#[tokio::test(start_paused = true)]
async fn a_draft_known_to_be_deleted_elsewhere_goes_once_when_it_is_sent() {
    for (is_offline, is_saved, text) in [
        (false, false, "first"),
        (false, false, "typed since"),
        (true, false, "first"),
        (true, false, "typed since"),
        (true, true, "typed since"),
    ] {
        let mac = Mac::new().await;
        let draft = mac.saved("first").await;
        mac.server.delete(mac.mailbox, mac.message(draft));
        mac.settle().await;
        if is_offline {
            mac.go_offline().await;
        }
        mac.type_letter(draft, text).await;
        if is_saved {
            mac.save(draft).await;
        }
        mac.send(draft).await.unwrap();
        if is_offline {
            mac.go_online().await;
        }
        mac.settle().await;

        println!("offline {is_offline}, saved {is_saved}, {text}");
        assert_eq!(mac.went_out(), [text]);
        assert_eq!(mac.dropped(), []);
        assert_eq!(mac.on_server(), [""; 0]);
        assert_eq!(mac.unsent(), 0);
    }
}

/// What the person knew was of the first draft. The copy that the server kept is another, and it is
/// deleted before it is sent.
#[tokio::test(start_paused = true)]
async fn a_copy_deleted_before_it_is_sent_isnt_sent_whatever_was_known_of_the_first() {
    let mac = Mac::new().await;
    let draft = mac.saved("first").await;
    mac.server.delete(mac.mailbox, mac.message(draft));
    mac.settle().await;
    let (saving, go_on) = mac.server.gate(saves);
    mac.write_and_send(draft, "typed since").await;
    saving.await.unwrap();
    let (again, go_on_again) = mac.server.gate(saves);
    go_on.send(()).unwrap();
    again.await.unwrap();
    let copy = *mac.server.drafts(mac.mailbox).keys().next().unwrap();
    mac.server.delete(mac.mailbox, copy);
    go_on_again.send(()).unwrap();
    mac.settle().await;

    assert_eq!(mac.went_out(), [""; 0]);
    mac.assert_kept_as_draft("typed since");
    mac.assert_told(draft, "typed since", &DropReason::DeletedElsewhere);
}

/// The store knew that the draft had gone before the server was restored, so its save isn't one
/// from nothing. The server says what became of the draft, as far as it knows.
#[tokio::test(start_paused = true)]
async fn a_restore_makes_nothing_new_of_a_draft_known_to_have_gone() {
    let mac = Mac::new().await;
    let none = mac.backup();
    let draft = mac.saved("first").await;
    let message = mac.message(draft);
    mac.go_offline().await;
    mac.write_and_send(draft, "typed since").await;
    // The deletion is heard of while the save fails.
    mac.server
        .fail_always(saves, Duration::ZERO, Some((500, None)));
    mac.server.delete(mac.mailbox, message);
    mac.server.set_offline(false);
    mac.engine.sync_now();
    tokio::time::sleep(Duration::from_secs(5)).await;
    mac.server
        .edit(mac.mailbox, |mailbox| mailbox.deleted.clear());
    mac.server.recover();
    mac.restored_with(none).await;
    mac.settle().await;

    assert_eq!(mac.went_out(), [""; 0]);
    mac.assert_kept_as_draft("typed since");
    mac.assert_told(draft, "typed since", &DropReason::DeletedElsewhere);
}

/// The send is given up once this Mac has heard that the draft went away, and then sent again from
/// what the notice opens. Another Mac had sent it.
#[tokio::test(start_paused = true)]
async fn a_send_given_up_is_no_second_message_when_it_is_sent_from_the_notice() {
    for (is_too_old, is_deleted) in [(true, true), (true, false), (false, true), (false, false)] {
        let mac = Mac::new().await;
        let draft = mac.saved("hello").await;
        let message = mac.message(draft);
        mac.server
            .fail_always(sends, Duration::ZERO, Some((500, None)));
        mac.send(draft).await.unwrap();
        tokio::time::sleep(Duration::from_secs(1)).await;
        send_elsewhere(&mac, message);
        if is_deleted {
            mac.server.delete(mac.mailbox, message);
        }
        mac.engine.sync_now();
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert_eq!(mac.waits(), [message]);
        if is_too_old {
            mac.clock.sleep_through(Duration::from_secs(91 * 86_400));
        } else {
            mac.server.hide_mailbox(mac.mailbox);
            mac.idle_after(|| mac.engine.refresh_mailboxes()).await;
            mac.server.return_mailbox(mac.mailbox);
            mac.idle_after(|| mac.engine.refresh_mailboxes()).await;
        }
        mac.server.recover();
        mac.settle().await;
        let dropped = mac.dropped();
        assert_eq!(dropped.len(), 1);
        let open = dropped[0].draft.clone().unwrap();
        assert_eq!(open.content, letter("hello"));
        println!("too old: {is_too_old}, deleted: {is_deleted}: {dropped:?}");
        // Only the save of one that was deleted too tells more than that the server has the text.
        let is_known = dropped[0].reason == DropReason::SentElsewhere;
        assert_eq!(is_known, is_too_old && is_deleted);
        if !is_known {
            mac.send(open.id).await.unwrap();
            mac.settle().await;
        }

        let dropped = mac.dropped();
        assert_eq!(dropped.len(), 1);
        assert!(says_sent(&dropped[0].reason), "{dropped:?}");
        mac.assert_asks_before_a_second_copy(open.id, "hello").await;
    }
}

/// The save and the send behind it are given up, so the text is only here. It is saved at the next
/// launch, and the answer is that another Mac had sent the draft. The notice says so by then, since
/// the text is a draft of its own that would go as a second message.
#[tokio::test(start_paused = true)]
async fn a_notice_says_that_the_draft_was_sent_once_a_later_save_finds_that_out() {
    for has_lost_mailbox in [true, false] {
        let mut mac = Mac::new().await;
        let draft = mac.saved("first").await;
        mac.go_offline().await;
        mac.write_and_send(draft, "typed since").await;
        send_elsewhere(&mac, mac.message(draft));
        if has_lost_mailbox {
            mac.server.hide_mailbox(mac.mailbox);
            mac.server.set_offline(false);
            mac.idle_after(|| mac.engine.refresh_mailboxes()).await;
            mac.server.return_mailbox(mac.mailbox);
        } else {
            mac.server.reject_next("too-large");
            mac.server.set_offline(false);
        }
        mac.engine.refresh_mailboxes();
        mac.settle_once().await;
        let dropped = mac.dropped();
        assert_eq!(dropped.iter().filter(|d| d.draft.is_some()).count(), 1);
        assert!(dropped.iter().all(|d| !says_sent(&d.reason)), "{dropped:?}");
        mac.killed().await;
        mac.engine.start();
        mac.settle().await;

        println!("lost its Mailbox: {has_lost_mailbox}");
        mac.assert_kept_as_draft("typed since");
        let dropped = mac.dropped().into_iter().filter(|d| d.draft.is_some());
        let reasons: Vec<DropReason> = dropped.map(|dropped| dropped.reason).collect();
        assert_eq!(reasons, [DropReason::SentElsewhere]);
        assert_eq!(*mac.recorder.dropped.lock().unwrap(), 1, "they hear of it");
        assert_eq!(mac.went_out(), [""; 0]);
    }
}

/// The server had the text, so no save waited with the send. While the Mailbox was away, another Mac
/// changed or deleted the draft. The text is saved again at the next launch, which would otherwise
/// forget it.
#[tokio::test(start_paused = true)]
async fn a_send_given_up_with_its_mailbox_leaves_its_text_whatever_became_of_the_draft() {
    for theirs in ["nothing", "changed", "deleted"] {
        let mut mac = Mac::new().await;
        let draft = mac.saved("hello").await;
        let message = mac.message(draft);
        mac.go_offline().await;
        mac.send(draft).await.unwrap();
        mac.server.hide_mailbox(mac.mailbox);
        mac.server.set_offline(false);
        mac.idle_after(|| mac.engine.refresh_mailboxes()).await;
        mac.server.return_mailbox(mac.mailbox);
        match theirs {
            "nothing" => {}
            "changed" => mac.save_elsewhere(message, "theirs"),
            _ => mac.server.delete(mac.mailbox, message),
        }
        mac.idle_after(|| mac.engine.refresh_mailboxes()).await;
        mac.settle_once().await;
        for _ in 0..2 {
            mac.killed().await;
            mac.engine.start();
            mac.settle().await;
        }

        println!("{theirs}");
        mac.assert_kept_as_draft("hello");
        mac.assert_told(draft, "hello", &DropReason::MailboxGone);
        assert_eq!(mac.went_out(), [""; 0]);
        let others = usize::from(theirs == "changed");
        assert_eq!(mac.on_server().len(), 1 + others);
    }
}

/// Until the Mailbox has synced since it returned, the store holds none of its Messages. That says
/// nothing of a draft that another Mac deleted meanwhile, so the send is dropped.
#[tokio::test(start_paused = true)]
async fn a_send_from_a_mailbox_yet_to_sync_knows_of_no_deletion() {
    for text in ["first", "typed since"] {
        let mac = Mac::new().await;
        let draft = mac.saved("first").await;
        let message = mac.message(draft);
        mac.server.hide_mailbox(mac.mailbox);
        mac.idle_after(|| mac.engine.refresh_mailboxes()).await;
        mac.server.return_mailbox(mac.mailbox);
        mac.server.delete(mac.mailbox, message);
        let (syncing, go_on) = mac.server.gate(to("/messages"));
        mac.engine.refresh_mailboxes();
        syncing.await.unwrap();
        assert_eq!(mac.store().synced_history(mac.mailbox).unwrap(), None);
        mac.clock.sleep_through(Duration::from_secs(3600));
        mac.type_letter(draft, text).await;
        mac.send(draft).await.unwrap();
        go_on.send(()).unwrap();
        mac.settle().await;

        println!("{text}");
        assert_eq!(mac.went_out(), [""; 0]);
        mac.assert_kept_as_draft(text);
        mac.assert_told(draft, text, &DropReason::DeletedElsewhere);
    }
}

/// The server knew that another Mac had sent the draft, and a restore lost that. What this Mac knew
/// was of before, so the person is asked before the message goes, perhaps for the second time.
#[tokio::test(start_paused = true)]
async fn a_send_of_a_draft_known_to_have_gone_asks_first_after_a_restore() {
    let mac = Mac::new().await;
    let none = mac.backup();
    let draft = mac.saved("first").await;
    mac.sent_and_deleted_elsewhere(draft).await;
    mac.go_offline().await;
    mac.write_and_send(draft, "typed since").await;
    mac.server.set_offline(false);
    mac.server.edit(mac.mailbox, |mailbox| {
        mailbox.sent.clear();
        mailbox.deleted.clear();
    });
    mac.restored_with(none).await;
    mac.settle().await;

    assert_eq!(mac.went_out(), [""; 0]);
    mac.assert_kept_as_draft("typed since");
    mac.assert_told(draft, "typed since", &DropReason::DeletedElsewhere);
    mac.send(draft).await.unwrap();
    mac.settle().await;
    assert_eq!(mac.went_out(), ["typed since"]);
}

/// The person deleted the draft for good at this Mac, and goes on in the window that was open on
/// it. They know that it had gone as they send what it says.
#[tokio::test(start_paused = true)]
async fn a_draft_deleted_here_and_then_sent_from_its_window_goes() {
    // Sent before the server hears of the delete, or after, with a save in between or none.
    for (synced, saved, text) in [
        (false, false, "typed since"),
        (false, true, "typed since"),
        (true, false, "typed since"),
        (true, true, "typed since"),
        (false, false, "first"),
        (true, false, "first"),
    ] {
        let mac = Mac::new().await;
        let draft = mac.saved("first").await;
        let message = mac.message(draft);
        mac.trash(message).await;
        mac.settle().await;
        mac.go_offline().await;
        let one = Unwanted {
            message_id: message,
            draft: Some(mac.shown(message).raw),
        };
        let deleting = mac
            .engine
            .delete_forever(mac.mailbox, vec![one], vec![draft]);
        assert_eq!(deleting.await.unwrap(), [message]);
        if synced {
            mac.go_online().await;
            mac.settle().await;
            mac.go_offline().await;
        }
        mac.type_letter(draft, text).await;
        if saved {
            mac.save(draft).await;
        }
        mac.send(draft).await.unwrap();
        mac.go_online().await;
        mac.settle().await;

        let case = format!("synced {synced}, saved {saved}, {text}");
        assert_eq!(mac.went_out(), [text], "{case}");
        assert_eq!(mac.dropped(), [], "{case}");
        assert_eq!(mac.on_server(), [""; 0], "{case}");
        assert_eq!(mac.unsent(), 0, "{case}");
    }
}

/// Another Mac sent the draft while this one's last save was on its way. It goes no second time.
#[tokio::test(start_paused = true)]
async fn a_draft_sent_elsewhere_before_its_last_save_isnt_sent_again() {
    let mac = Mac::new().await;
    let draft = Uuid::now_v7();
    mac.type_letter(draft, "first").await;
    mac.save(draft).await;
    mac.settle().await;
    let original = mac.message(draft);
    send_elsewhere(&mac, original);
    mac.write_and_send(draft, "typed since").await;
    mac.settle().await;

    assert_eq!(mac.went_out(), [""; 0], "not from here");
    mac.assert_kept_as_draft("typed since");
    assert_eq!(mac.listed(LabelRole::Sent), ["About first"]);
    let dropped = mac.dropped();
    assert_eq!(dropped.len(), 1);
    assert_eq!(dropped[0].reason, DropReason::SentElsewhere);
    let open = dropped[0].draft.clone().unwrap();
    assert_eq!((open.id, open.content), (draft, letter("typed since")));
    assert_eq!(*mac.recorder.dropped.lock().unwrap(), 1);

    // Sent after all, it is another message than the first.
    mac.assert_asks_before_a_second_copy(draft, "typed since")
        .await;
}

/// Whether the person hears that it was sent already.
fn says_sent(why: &DropReason) -> bool {
    match why {
        DropReason::Rejected(problem) => problem.name() == Some("already-sent"),
        why => *why == DropReason::SentElsewhere,
    }
}

/// Another Mac sends the draft, as the server and any other Device then has it.
fn send_elsewhere(mac: &Mac, message: Uuid) {
    let sent = mac.server.label(mac.mailbox, LabelRole::Sent);
    let raw = sha256(mac.server.drafts(mac.mailbox)[&message].as_bytes());
    mac.server.edit(mac.mailbox, |mailbox| {
        mailbox.sent.insert(message, raw);
    });
    let send = |m: &mut Message| m.labels = vec![sent];
    mac.server.change(mac.mailbox, message, send);
}

/// The same draft, sent from two Macs: the second is refused, and its text kept.
#[tokio::test(start_paused = true)]
async fn a_draft_sent_from_two_macs_goes_once() {
    let mac = Mac::new().await;
    let draft = Uuid::now_v7();
    mac.type_letter(draft, "hello").await;
    mac.save(draft).await;
    mac.settle().await;
    let other = Mac::on(&mac.server, mac.mailbox).await;
    let theirs = other.open(mac.message(draft)).await;
    mac.send(draft).await.unwrap();
    other.send(theirs.id).await.unwrap();
    mac.settle().await;
    other.settle().await;
    mac.settle().await;

    assert_eq!(mac.went_out(), ["hello"]);
    let told = mac.dropped().len() + other.dropped().len();
    assert_eq!(told, 1);
    assert_eq!(mac.on_server(), ["hello"], "the second's text");
}

/// Another Mac saved the draft after this one's last save, so this one's text isn't the draft's.
#[tokio::test(start_paused = true)]
async fn a_draft_changed_elsewhere_keeps_both_and_sends_neither() {
    let mac = Mac::new().await;
    let draft = Uuid::now_v7();
    mac.type_letter(draft, "mine").await;
    mac.save(draft).await;
    mac.settle().await;
    let original = mac.message(draft);
    mac.save_elsewhere(original, "theirs");
    mac.send(draft).await.unwrap();
    mac.settle().await;

    assert_eq!(mac.went_out(), [""; 0]);
    assert_eq!(mac.on_server(), ["mine", "theirs"]);
    assert_ne!(mac.message(draft), original);
    let headers = mac.headers();
    assert_ne!(headers[0], headers[1]);
    assert_eq!(mac.dropped().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_send_whose_save_is_rejected_isnt_posted_and_the_person_hears_once() {
    let mac = Mac::new().await;
    let draft = Uuid::now_v7();
    mac.server.reject_next("too-large");
    mac.write_and_send(draft, "hello").await;
    mac.settle().await;

    assert_eq!(mac.sent_actions(), []);
    assert_eq!(mac.waits(), [] as [Uuid; 0]);
    let dropped = mac.dropped();
    assert_eq!(dropped.len(), 1);
    assert!(matches!(dropped[0].change, Change::Send { .. }));
    let open = dropped[0].draft.clone().unwrap();
    assert_eq!((open.id, open.content), (draft, letter("hello")));
    assert_eq!(mac.unsent(), 1, "what a sign-out would lose");

    mac.send(draft).await.unwrap();
    mac.settle().await;
    assert_eq!(mac.went_out(), ["hello"]);
}

#[tokio::test(start_paused = true)]
async fn a_send_that_waited_over_90_days_is_told_of_and_kept() {
    let mac = Mac::new().await;
    let draft = Uuid::now_v7();
    mac.go_offline().await;
    mac.write_and_send(draft, "hello").await;
    mac.clock.sleep_through(Duration::from_secs(91 * 86_400));
    mac.go_online().await;
    mac.settle().await;

    assert_eq!(mac.went_out(), [""; 0]);
    mac.assert_kept_as_draft("hello");
    let dropped = mac.dropped();
    assert_eq!(dropped.len(), 1);
    assert_eq!(dropped[0].reason, DropReason::TooOld);
    assert_eq!(dropped[0].draft.as_ref().unwrap().id, draft);
}

/// The server had the text, so no save waited with the `send`. By the time that is given up, another
/// Mac has changed or deleted the draft, which this one hears before its text is saved again or
/// after, or not before the app is killed.
#[tokio::test(start_paused = true)]
async fn a_send_given_up_for_its_age_leaves_its_text_under_drafts() {
    for theirs in ["nothing", "changed", "deleted", "deleted long ago"] {
        for order in ["saved first", "pulled first", "killed between"] {
            let mut mac = Mac::new().await;
            let draft = mac.saved("hello").await;
            let original = mac.message(draft);
            mac.go_offline().await;
            mac.send(draft).await.unwrap();
            match theirs {
                "nothing" => {}
                "changed" => mac.save_elsewhere(original, "theirs"),
                _ => mac.server.delete(mac.mailbox, original),
            }
            if theirs == "deleted long ago" {
                mac.server.expire_changes(mac.mailbox);
            }
            mac.clock.sleep_through(Duration::from_secs(91 * 86_400));
            let held = if order == "saved first" {
                to("/changes")
            } else {
                to("/actions")
            };
            let (arrived, go_on) = mac.server.gate(held);
            mac.server.set_offline(false);
            mac.engine.sync_now();
            // Nothing is there to hold if no save goes.
            let _ = tokio::time::timeout(Duration::from_secs(5), arrived).await;
            tokio::time::sleep(Duration::from_secs(5)).await;
            if order == "killed between" {
                mac.killed().await;
                mac.engine.start();
            }
            let _ = go_on.send(());
            mac.settle().await;

            let case = format!("{theirs}, {order}");
            println!("{case}");
            assert_eq!(mac.went_out(), [""; 0], "{case}");
            mac.assert_kept_as_draft("hello");
            mac.assert_told(draft, "hello", &DropReason::TooOld);
            let theirs = mac.on_server().iter().filter(|t| *t == "theirs").count();
            assert_eq!(mac.on_server().len(), 1 + theirs, "{case}");
            // A launch forgets the drafts that have gone.
            mac.killed().await;
            mac.engine.start();
            mac.settle().await;
            mac.assert_kept_as_draft("hello");
            mac.assert_told(draft, "hello", &DropReason::TooOld);
        }
    }
}

/// Whether the server had the draft or not.
#[tokio::test(start_paused = true)]
async fn a_send_whose_mailbox_goes_leaves_its_text_here() {
    for saved in [true, false] {
        let mut mac = Mac::new().await;
        let draft = Uuid::now_v7();
        mac.type_letter(draft, "hello").await;
        if saved {
            mac.save(draft).await;
            mac.settle().await;
        }
        mac.go_offline().await;
        mac.send(draft).await.unwrap();
        mac.server.hide_mailbox(mac.mailbox);
        mac.server.set_offline(false);
        mac.idle_after(|| mac.engine.refresh_mailboxes()).await;

        let dropped = mac.dropped();
        assert_eq!(dropped.len(), 1);
        assert_eq!(dropped[0].reason, DropReason::MailboxGone);
        assert_eq!(dropped[0].draft.as_ref().unwrap().content, letter("hello"));
        mac.killed().await;
        assert_eq!(mac.dropped()[0].draft.as_ref().unwrap().id, draft);
        mac.server.return_mailbox(mac.mailbox);
        mac.idle_after(|| mac.engine.start()).await;
        mac.settle().await;
        assert_eq!(mac.went_out(), [""; 0]);
        // It couldn't be saved until the Mailbox was back.
        mac.killed().await;
        mac.engine.start();
        mac.settle().await;
        mac.assert_kept_as_draft("hello");
        assert_eq!(mac.went_out(), [""; 0]);
    }
}

/// Offline, the person thinks better of it.
#[tokio::test(start_paused = true)]
async fn deleting_one_that_waits_calls_it_off() {
    let mac = Mac::new().await;
    let draft = Uuid::now_v7();
    mac.go_offline().await;
    mac.write_and_send(draft, "hello").await;
    let message = mac.message(draft);
    let done = mac.trash(message).await;

    assert_eq!(done.changes.len(), 1);
    assert_eq!(mac.waits(), [] as [Uuid; 0]);
    assert_eq!(mac.listed(LabelRole::Trash), ["About hello"]);
    mac.go_online().await;
    mac.settle().await;
    assert_eq!(mac.went_out(), [""; 0]);
    assert_eq!(mac.listed(LabelRole::Trash), ["About hello"]);

    // Taken out again, it is a draft like any other.
    let trash = mac.server.label(mac.mailbox, LabelRole::Trash);
    let back = LabelChange {
        message_ids: vec![message],
        add: vec![],
        remove: vec![trash],
    };
    let undone = mac.engine.change_labels(mac.mailbox, vec![back], done.at);
    undone.await.unwrap();
    mac.settle().await;
    mac.assert_kept_as_draft("hello");
}

/// While it waits, no Label changes, and a star is for what is sent.
#[tokio::test(start_paused = true)]
async fn one_that_waits_takes_a_star_and_no_label() {
    let mac = Mac::new().await;
    let work = mac.server.add_label(mac.mailbox, "Work");
    mac.settle().await;
    let draft = Uuid::now_v7();
    mac.go_offline().await;
    mac.write_and_send(draft, "hello").await;
    let message = mac.message(draft);
    let change = LabelChange {
        message_ids: vec![message],
        add: vec![work],
        remove: vec![],
    };
    let changed = mac.engine.change_labels(mac.mailbox, vec![change], None);
    assert_eq!(changed.await.unwrap(), LabelsDone::default());
    let flagging = mac
        .engine
        .set_flag(mac.mailbox, vec![message], Flag::Starred, true, None);
    assert_eq!(flagging.await.unwrap().message_ids, [message]);
    mac.go_online().await;
    mac.settle().await;

    assert_eq!(mac.went_out(), ["hello"]);
    let sent = mac.shown(message);
    assert!(sent.flags.contains(&Flag::Starred));
    assert_eq!(
        sent.labels,
        [mac.server.label(mac.mailbox, LabelRole::Sent)]
    );
}

/// A star chosen as the send waited goes with its text, not to what another Mac made of the draft.
#[tokio::test(start_paused = true)]
async fn a_star_follows_the_text_of_a_refused_send() {
    let mac = Mac::new().await;
    let draft = Uuid::now_v7();
    mac.type_letter(draft, "mine").await;
    mac.save(draft).await;
    mac.settle().await;
    let original = mac.message(draft);
    mac.go_offline().await;
    mac.send(draft).await.unwrap();
    let flagging = mac
        .engine
        .set_flag(mac.mailbox, vec![original], Flag::Starred, true, None);
    flagging.await.unwrap();
    mac.save_elsewhere(original, "theirs");
    mac.go_online().await;
    mac.settle().await;

    let starred = |id: Uuid| mac.shown(id).flags.contains(&Flag::Starred);
    assert!(starred(mac.message(draft)));
    assert!(!starred(original));
}

#[tokio::test(start_paused = true)]
async fn one_that_waits_isnt_opened_to_be_written() {
    let mac = Mac::new().await;
    let draft = Uuid::now_v7();
    mac.go_offline().await;
    mac.write_and_send(draft, "hello").await;
    let message = mac.message(draft);
    let opened = mac.engine.open_draft(mac.mailbox, message).await;
    assert_eq!(opened, Err(EngineError::DraftSending));
    let body = mac.engine.body(mac.mailbox, message, false).await.unwrap();
    assert!(body.html.contains("hello"), "it can be read");
}

/// Whatever is typed into a window of it from then on is another draft, and what goes is what was
/// there as it was sent.
#[tokio::test(start_paused = true)]
async fn what_is_typed_once_it_is_sent_is_a_new_draft() {
    for online in [true, false] {
        let mac = Mac::new().await;
        let draft = Uuid::now_v7();
        if !online {
            mac.go_offline().await;
        }
        mac.write_and_send(draft, "hello").await;
        let sent = mac.message(draft);
        mac.type_letter(draft, "one more thing").await;
        mac.save(draft).await;
        assert_ne!(mac.message(draft), sent);
        assert_eq!(mac.waits(), [sent]);
        mac.engine
            .discard_draft(mac.mailbox, Uuid::now_v7())
            .await
            .unwrap();
        mac.server.set_offline(false);
        mac.settle().await;

        assert_eq!(mac.went_out(), ["hello"]);
        mac.assert_kept_as_draft("one more thing");
        assert_eq!(mac.listed(LabelRole::Sent), ["About hello"]);
    }
}

/// Should it then be refused, both texts are here.
#[tokio::test(start_paused = true)]
async fn a_send_refused_after_more_was_typed_keeps_both() {
    let mac = Mac::new().await;
    let draft = Uuid::now_v7();
    mac.go_offline().await;
    mac.write_and_send(draft, "hello").await;
    mac.type_letter(draft, "one more thing").await;
    mac.save(draft).await;
    mac.server.set_offline(false);
    mac.server.fail_next(sends, Err(support::mac::cut()));
    mac.engine.network_changed();
    tokio::time::sleep(Duration::from_millis(500)).await;
    mac.server.reject_next("sending-not-allowed");
    mac.settle().await;

    assert_eq!(mac.went_out(), [""; 0]);
    assert_eq!(mac.on_server(), ["hello", "one more thing"]);
    let refused = &mac.dropped()[0];
    assert_eq!(refused.draft.as_ref().unwrap().content, letter("hello"));
}

/// Two windows of one Message, the second opened on what the first saved.
#[tokio::test(start_paused = true)]
async fn a_second_window_never_changes_or_repeats_what_the_first_sends() {
    let mac = Mac::new().await;
    let (first, second, copy) = mac.two_windows().await;
    let write = |id, text: &'static str| mac.engine.write_draft(mac.mailbox, id, letter(text));
    write(first, "from the first").await.unwrap();
    mac.send(first).await.unwrap();
    write(second, "from the second").await.unwrap();
    mac.save(second).await;
    mac.go_online().await;
    mac.settle().await;

    assert_eq!(mac.went_out(), ["from the first"]);
    assert_eq!(mac.on_server(), ["from the second", "theirs"]);
    assert_ne!(mac.message(second), copy);
}

/// Both show the same draft, with nothing typed in the second. Sending it there too makes no second
/// message, whether the first has more typed in it or only a new `Date`.
#[tokio::test(start_paused = true)]
async fn a_draft_sent_from_two_windows_goes_once() {
    for text in ["mine", "typed since"] {
        let mac = Mac::new().await;
        let (first, second, _) = mac.two_windows_on(letter("mine")).await;
        mac.clock.sleep_through(Duration::from_secs(3600));
        mac.write_and_send(first, text).await;
        mac.send(second).await.unwrap();
        mac.go_online().await;
        mac.settle().await;

        assert_eq!(mac.went_out(), [text]);
        if text == "mine" {
            assert_eq!(mac.on_server(), ["theirs"]);
            assert_eq!(mac.dropped(), []);
        } else {
            mac.assert_kept_as_draft("mine");
            mac.assert_told(second, "mine", &DropReason::SentElsewhere);
        }
    }
}

/// Both show the same text of a draft that another Mac deleted or changed. The server keeps what the
/// first sends as a draft of its own, and the second window is on that from then on.
#[tokio::test(start_paused = true)]
async fn two_windows_with_one_text_stay_on_one_draft_when_the_server_keeps_it_as_another() {
    for (is_deleted, wait) in [(true, 0), (true, 3600), (false, 0), (false, 3600)] {
        let mac = Mac::new().await;
        let (first, second, copy) = mac.two_windows_on(letter("mine")).await;
        if is_deleted {
            mac.server.delete(mac.mailbox, copy);
        } else {
            mac.save_elsewhere(copy, "theirs too");
        }
        mac.go_online().await;
        mac.settle().await;
        mac.clock.sleep_through(Duration::from_secs(3600));
        mac.send(first).await.unwrap();
        mac.settle().await;
        assert_eq!(mac.went_out(), ["mine"]);
        mac.clock.sleep_through(Duration::from_secs(wait));
        mac.send(second).await.unwrap();
        mac.settle().await;

        println!("deleted {is_deleted}, waited {wait}");
        assert_eq!(mac.went_out(), ["mine"], "not again");
        mac.assert_kept_as_draft("mine");
        let dropped = mac.dropped();
        assert_eq!(dropped.len(), 1);
        assert!(says_sent(&dropped[0].reason), "{dropped:?}");
        assert_eq!(dropped[0].draft.as_ref().unwrap().id, second);
    }
}

/// A restore between the send's first try and its answer: the message may have gone, so the server
/// asks a person. The Device says when it first tried, on every retry.
#[tokio::test(start_paused = true)]
async fn a_send_tried_before_a_restore_never_goes_by_itself() {
    // The backup has the draft, an older text of it, or neither.
    for backup_at in ["saved", "older", "none"] {
        let mac = Mac::new().await;
        let draft = Uuid::now_v7();
        let none = mac.backup();
        mac.type_letter(draft, "older").await;
        mac.save(draft).await;
        mac.settle().await;
        let older = mac.backup();
        mac.type_letter(draft, "hello").await;
        mac.save(draft).await;
        mac.settle().await;
        let backup = match backup_at {
            "saved" => mac.backup(),
            "older" => older,
            _ => none,
        };
        let history = mac.server.history();
        mac.server.lose_next_results();
        mac.send(draft).await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        mac.server.set_offline(true);
        assert_eq!(mac.went_out(), ["hello"]);
        assert_eq!(mac.waits().len(), 1);
        mac.server.set_offline(false);
        mac.server.edit(mac.mailbox, |mailbox| mailbox.sent.clear());
        mac.restored_with(backup).await;
        mac.settle().await;

        assert_eq!(mac.went_out(), ["hello"], "{backup_at}: not again");
        assert_eq!(mac.uncertain(), ["hello"], "{backup_at}");
        let tries = mac.sent_actions();
        assert!(tries.iter().all(|(.., first)| *first == history));
        assert_eq!(mac.dropped(), []);
        assert_eq!(mac.listed(LabelRole::Sent), ["About hello"]);
        let kept: &[&str] = if backup_at == "older" {
            &["older"]
        } else {
            &[]
        };
        assert_eq!(mac.on_server(), kept, "{backup_at}: no other draft of it");
        assert_eq!(mac.unsent(), 0);
    }
}

/// One that was never tried can't have gone. The draft is saved again if need be, and then sent.
#[tokio::test(start_paused = true)]
async fn a_send_not_tried_before_a_restore_goes() {
    for backup_at in ["saved", "older", "none"] {
        let mac = Mac::new().await;
        let draft = Uuid::now_v7();
        let none = mac.backup();
        mac.type_letter(draft, "older").await;
        mac.save(draft).await;
        mac.settle().await;
        let older = mac.backup();
        mac.type_letter(draft, "hello").await;
        mac.save(draft).await;
        mac.settle().await;
        let backup = match backup_at {
            "saved" => mac.backup(),
            "older" => older,
            _ => none,
        };
        mac.go_offline().await;
        mac.send(draft).await.unwrap();
        mac.server.set_offline(false);
        // The app starts by asking who it is, so it hears of the restore first.
        mac.engine.stop().await;
        mac.server.restore();
        mac.server.edit(mac.mailbox, |mailbox| {
            mailbox.messages = backup;
            for message in &mut mailbox.messages {
                message.version = 1;
            }
            mailbox.acted.clear();
            mailbox.uploads.clear();
            mailbox.summary.version = 2;
        });
        mac.idle_after(|| mac.engine.start()).await;
        mac.settle().await;

        assert_eq!(mac.went_out(), ["hello"], "{backup_at}");
        assert_eq!(mac.uncertain(), [""; 0], "{backup_at}");
        assert_eq!(mac.dropped(), [], "{backup_at}");
        let kept: &[&str] = if backup_at == "older" {
            &["older"]
        } else {
            &[]
        };
        assert_eq!(mac.on_server(), kept, "{backup_at}");
    }
}

/// The server is restored just before the first try gets there, and refuses it. It has never had
/// the message, so that goes once the store has caught up, whichever of the two is first.
#[tokio::test(start_paused = true)]
async fn a_send_refused_for_a_restore_was_never_tried_and_goes_once() {
    for is_synced_first in [false, true] {
        for backup_at in ["saved", "older", "none"] {
            let mac = Mac::new().await;
            let none = mac.backup();
            let draft = mac.saved("older").await;
            let older = mac.backup();
            mac.type_letter(draft, "hello").await;
            mac.save(draft).await;
            mac.settle().await;
            let backup = match backup_at {
                "saved" => mac.backup(),
                "older" => older,
                _ => none,
            };
            let (sending, go_on) = mac.server.gate(sends);
            mac.send(draft).await.unwrap();
            sending.await.unwrap();
            mac.restore_server(backup);
            if is_synced_first {
                mac.engine.refresh_mailboxes();
                tokio::time::sleep(Duration::from_secs(5)).await;
                let synced = mac.store().synced_history(mac.mailbox).unwrap();
                assert_eq!(synced, Some(mac.server.history()));
            }
            go_on.send(()).unwrap();
            mac.settle().await;

            let case = format!("{backup_at}, synced first: {is_synced_first}");
            assert_eq!(mac.went_out(), ["hello"], "{case}");
            assert_eq!(mac.uncertain(), [""; 0], "{case}");
            assert_eq!(mac.dropped(), [], "{case}");
            let kept: &[&str] = if backup_at == "older" {
                &["older"]
            } else {
                &[]
            };
            assert_eq!(mac.on_server(), kept, "{case}");
            assert_eq!(mac.unsent(), 0, "{case}");
        }
    }
}

/// Each of two restores refuses a try. Then the answer to the third is lost, or it goes.
#[tokio::test(start_paused = true)]
async fn a_send_refused_for_two_restores_goes_once() {
    for is_answer_lost in [false, true] {
        let mac = Mac::new().await;
        let draft = mac.saved("hello").await;
        let backup = mac.backup();
        let (sending, go_on) = mac.server.gate(sends);
        mac.send(draft).await.unwrap();
        sending.await.unwrap();
        mac.restore_server(backup.clone());
        let (sending, go_on_again) = mac.server.gate(sends);
        go_on.send(()).unwrap();
        mac.engine.sync_now();
        sending.await.unwrap();
        mac.restore_server(backup.clone());
        if is_answer_lost {
            let (third, go) = mac.server.gate(sends);
            go_on_again.send(()).unwrap();
            mac.engine.sync_now();
            third.await.unwrap();
            let tried_in = mac.server.history();
            mac.server.lose_next_results();
            go.send(()).unwrap();
            tokio::time::sleep(Duration::from_millis(100)).await;
            mac.server.set_offline(true);
            assert_eq!(mac.went_out(), ["hello"]);
            mac.server.edit(mac.mailbox, |mailbox| mailbox.sent.clear());
            mac.server.set_offline(false);
            mac.restore_server(backup);
            mac.settle().await;
            assert_eq!(mac.uncertain(), ["hello"]);
            let tries = mac.sent_actions();
            assert!(tries.iter().all(|(.., first)| *first == tried_in));
        } else {
            go_on_again.send(()).unwrap();
            mac.settle().await;
            assert_eq!(mac.uncertain(), [""; 0]);
        }
        assert_eq!(mac.went_out(), ["hello"]);
        assert_eq!(mac.dropped(), []);
        assert_eq!(mac.on_server(), [""; 0]);
        assert_eq!(mac.unsent(), 0);
    }
}

/// The first try got no answer, so nobody can tell whether the server had it. The refusal that
/// comes next doesn't change that.
#[tokio::test(start_paused = true)]
async fn a_send_refused_for_a_restore_after_a_try_with_no_answer_is_uncertain() {
    let mac = Mac::new().await;
    let draft = mac.saved("hello").await;
    let backup = mac.backup();
    let history = mac.server.history();
    mac.server.fail_next(sends, Err(support::mac::cut()));
    mac.send(draft).await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    let (sending, go_on) = mac.server.gate(sends);
    mac.engine.network_changed();
    sending.await.unwrap();
    mac.restore_server(backup);
    go_on.send(()).unwrap();
    mac.settle().await;

    assert_eq!(mac.went_out(), [""; 0]);
    assert_eq!(mac.uncertain(), ["hello"]);
    let tries = mac.sent_actions();
    assert!(tries.iter().all(|(.., first)| *first == history));
    assert_eq!(mac.dropped(), []);
}

/// The restore lost the draft, while more had been typed than the server had. Nobody deleted it, so
/// it goes.
#[tokio::test(start_paused = true)]
async fn a_send_behind_a_save_goes_after_a_restore_that_lost_the_draft() {
    for (typed, sent) in [
        ("before", "before"),
        ("before", "after"),
        ("after", "after"),
        ("before", "after the Mailbox came back"),
    ] {
        let mac = Mac::new().await;
        let none = mac.backup();
        let draft = mac.saved("first").await;
        mac.go_offline().await;
        if typed == "before" {
            mac.type_letter(draft, "typed since").await;
        }
        if sent == "before" {
            mac.send(draft).await.unwrap();
        }
        mac.server.set_offline(false);
        if sent == "after the Mailbox came back" {
            mac.server.hide_mailbox(mac.mailbox);
            mac.idle_after(|| mac.engine.refresh_mailboxes()).await;
            mac.server.return_mailbox(mac.mailbox);
        }
        mac.restored_with(none).await;
        if sent != "before" {
            mac.write_and_send(draft, "typed since").await;
        }
        mac.settle().await;

        let case = format!("typed {typed}, sent {sent}");
        assert_eq!(mac.went_out(), ["typed since"], "{case}");
        assert_eq!(mac.uncertain(), [""; 0], "{case}");
        assert_eq!(mac.dropped(), [], "{case}");
        assert_eq!(mac.on_server(), [""; 0], "{case}");
        assert_eq!(mac.unsent(), 0, "{case}");
    }
}

/// The save's answer was lost, and then the server lost the draft and the save. Both saves go again
/// in order, and the message goes once.
#[tokio::test(start_paused = true)]
async fn a_send_behind_two_saves_goes_after_a_restore_that_lost_both() {
    let mac = Mac::new().await;
    let none = mac.backup();
    let draft = mac.saved("first").await;
    mac.server.lose_next_results();
    mac.type_letter(draft, "second").await;
    mac.save(draft).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    mac.server.set_offline(true);
    assert_eq!(mac.on_server(), ["second"]);
    mac.write_and_send(draft, "third").await;
    mac.server.set_offline(false);
    mac.restored_with(none).await;
    mac.settle().await;

    assert_eq!(mac.went_out(), ["third"]);
    assert_eq!(mac.dropped(), []);
    assert_eq!(mac.on_server(), [""; 0]);
}

/// The draft was deleted before the backup, so the server still knows that somebody did.
#[tokio::test(start_paused = true)]
async fn a_draft_deleted_before_the_backup_isnt_sent_after_the_restore() {
    let mac = Mac::new().await;
    let draft = mac.saved("first").await;
    mac.go_offline().await;
    mac.write_and_send(draft, "typed since").await;
    mac.server.delete(mac.mailbox, mac.message(draft));
    let backup = mac.backup();
    mac.server.set_offline(false);
    mac.restored_with(backup).await;
    mac.settle().await;

    assert_eq!(mac.went_out(), [""; 0]);
    mac.assert_kept_as_draft("typed since");
    mac.assert_told(draft, "typed since", &DropReason::DeletedElsewhere);
}

/// It may have gone before the restore, so a person has to look into it, though another Mac deleted
/// the draft since.
#[tokio::test(start_paused = true)]
async fn a_send_tried_before_a_restore_is_looked_into_though_the_draft_was_deleted() {
    let mac = Mac::new().await;
    let draft = mac.saved("first").await;
    let backup = mac.backup();
    mac.type_letter(draft, "hello").await;
    mac.server.fail_next(sends, Err(support::mac::cut()));
    // The save's answer has yet to sync, so the save goes again after the restore.
    let (pulled, go_on) = mac.server.gate(to("/changes"));
    mac.send(draft).await.unwrap();
    pulled.await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    mac.server.set_offline(true);
    go_on.send(()).unwrap();
    assert_eq!(mac.waits().len(), 1);
    let original = mac.message(draft);
    let (saving, go_on) = mac.server.gate(saves);
    mac.server.set_offline(false);
    let delete = async {
        saving.await.unwrap();
        mac.server.delete(mac.mailbox, original);
        go_on.send(()).unwrap();
    };
    tokio::join!(mac.restored_with(backup), delete);
    mac.settle().await;

    assert_eq!(mac.went_out(), [""; 0]);
    assert_eq!(mac.uncertain(), ["hello"]);
    assert_eq!(mac.dropped(), []);
    assert_eq!(mac.on_server(), [""; 0]);
}

/// After a restore the server doesn't look at the draft before it refuses the message, and another
/// Mac has changed that by then.
#[tokio::test(start_paused = true)]
async fn a_send_refused_after_a_restore_is_kept_beside_another_macs_text() {
    let mac = Mac::new().await;
    let draft = mac.saved("hello").await;
    let (backup, original) = (mac.backup(), mac.message(draft));
    mac.server.fail_next(sends, Err(support::mac::cut()));
    mac.send(draft).await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    mac.server.set_offline(true);
    mac.server.set_offline(false);
    let (sending, go_on) = mac.server.gate(sends);
    let change = async {
        sending.await.unwrap();
        mac.save_elsewhere(original, "theirs");
        mac.server.reject_next("from-not-allowed");
        go_on.send(()).unwrap();
    };
    tokio::join!(mac.restored_with(backup), change);
    mac.settle().await;

    assert_eq!(mac.dropped().len(), 1);
    mac.assert_kept_as_draft("hello");
    assert_eq!(mac.on_server(), ["hello", "theirs"]);
    assert_eq!(mac.went_out(), [""; 0]);
}

/// The restore lost the draft, and the server then refuses the message itself. The text is only
/// here, and becomes a draft again.
#[tokio::test(start_paused = true)]
async fn a_send_refused_after_a_restore_that_lost_the_draft_brings_it_back() {
    let mac = Mac::new().await;
    let draft = Uuid::now_v7();
    let none = mac.backup();
    mac.type_letter(draft, "hello").await;
    mac.save(draft).await;
    mac.settle().await;
    mac.server.fail_next(sends, Err(support::mac::cut()));
    mac.send(draft).await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(mac.sent_actions(), []);
    mac.server.set_offline(true);
    mac.server.set_offline(false);
    mac.server.reject_next("from-not-allowed");
    mac.restored_with(none).await;
    mac.settle().await;

    assert_eq!(mac.dropped().len(), 1);
    mac.assert_kept_as_draft("hello");
    assert_eq!(mac.went_out(), [""; 0]);
}

/// The wait the server asks for holds a send too, and a quit gives it a moment to go.
#[tokio::test(start_paused = true)]
async fn a_send_waits_as_a_save_does() {
    let mac = Mac::new().await;
    let draft = Uuid::now_v7();
    mac.type_letter(draft, "hello").await;
    mac.save(draft).await;
    mac.settle().await;
    mac.server
        .fail_next(sends, Ok(problem(503, "unavailable", Some(120))));
    mac.send(draft).await.unwrap();
    tokio::time::sleep(Duration::from_secs(100)).await;
    assert_eq!(mac.went_out(), [""; 0]);
    assert_eq!(mac.unsent(), 1);
    tokio::time::sleep(Duration::from_secs(30)).await;
    assert_eq!(mac.went_out(), ["hello"]);

    let next = Uuid::now_v7();
    mac.write_and_send(next, "last words").await;
    mac.engine.finish_saves().await;
    mac.engine.stop().await;
    assert_eq!(mac.went_out(), ["hello", "last words"]);
}

/// Called off while its upload is asked after, it isn't sent.
#[tokio::test(start_paused = true)]
async fn one_deleted_just_before_it_is_tried_isnt_sent() {
    let mac = Mac::new().await;
    let draft = Uuid::now_v7();
    mac.type_letter(draft, "hello").await;
    mac.save(draft).await;
    mac.settle().await;
    let is_head = |r: &Request| r.method == Method::Head;
    let (asked, go_on) = mac.server.gate(is_head);
    mac.send(draft).await.unwrap();
    asked.await.unwrap();
    assert_eq!(mac.trash(mac.message(draft)).await.changes.len(), 1);
    go_on.send(()).unwrap();
    mac.settle().await;

    assert_eq!(mac.went_out(), [""; 0]);
    assert_eq!(mac.listed(LabelRole::Trash), ["About hello"]);
}

/// A draft from another Mac goes with all it says, and its `Message-ID`.
#[tokio::test(start_paused = true)]
async fn a_draft_begun_on_another_mac_is_sent_whole() {
    let mac = Mac::new().await;
    let raw = letter_elsewhere("from afar");
    let drafts = mac.server.label(mac.mailbox, LabelRole::Drafts);
    let now = std::time::SystemTime::now();
    let message = mac.server.deliver_raw(mac.mailbox, &raw, now, &[drafts]);
    mac.server.edit(mac.mailbox, |mailbox| {
        mailbox.uploads.insert(message.raw.clone());
    });
    mac.settle().await;
    let opened = mac.open(message.id).await;
    mac.send(opened.id).await.unwrap();
    mac.settle().await;

    assert_eq!(mac.went_out(), ["from afar"]);
    let (sent, raw, _) = &mac.sent_actions()[0];
    assert_eq!(*sent, message.id);
    let raw = read(&String::from_utf8(mac.server.raw(raw)).unwrap());
    assert_eq!(raw.message_id, "elsewhere@example.com");
    assert_eq!(raw.bcc, "secret@example.org");
}

/// It was last changed a week ago. It goes dated when the person sends it, and is as new under
/// Sent, though it says the same and has the same `Message-ID`.
#[tokio::test(start_paused = true)]
async fn an_old_draft_is_dated_when_it_is_sent() {
    for online in [true, false] {
        let mac = Mac::new().await;
        let draft = Uuid::now_v7();
        mac.type_letter(draft, "hello").await;
        mac.save(draft).await;
        mac.settle().await;
        let (message, header) = (mac.message(draft), mac.headers());
        mac.clock.sleep_through(Duration::from_secs(7 * 86_400));
        if !online {
            mac.go_offline().await;
        }
        let since = |time: std::time::SystemTime| {
            let since = time.duration_since(std::time::SystemTime::UNIX_EPOCH);
            i64::try_from(since.unwrap().as_secs()).unwrap()
        };
        let pressed = since(mac.clock.now());
        mac.send(draft).await.unwrap();
        let shown = mac.shown(message).received_at;
        let shown = since(humantime::parse_rfc3339(&shown).unwrap());
        assert!(
            (pressed..=pressed + 2).contains(&shown),
            "{shown} {pressed}"
        );
        if !online {
            mac.clock.sleep_through(Duration::from_secs(3 * 86_400));
            mac.go_online().await;
        }
        mac.settle().await;

        assert_eq!(mac.went_out(), ["hello"]);
        let sent = mac.sent_actions();
        assert_eq!((sent.len(), sent[0].0), (1, message));
        let raw = read(&String::from_utf8(mac.server.raw(&sent[0].1)).unwrap());
        assert_eq!([raw.message_id].as_slice(), header);
        let date = raw.date;
        assert!((pressed..=pressed + 2).contains(&date), "{date} {pressed}");
        assert_eq!(mac.dropped(), []);
    }
}

/// Says which run failed, to be run again.
struct Seed(u64);

impl Drop for Seed {
    fn drop(&mut self) {
        if std::thread::panicking() {
            let Seed(seed) = *self;
            eprintln!("failed with POSTHOUSE_SEND_SEEDS={seed}..{}", seed + 1);
        }
    }
}

/// Offline, somebody sends a draft. Until the Mac is back other Devices do things to that draft,
/// the server is restored, the Mailbox goes for a while, and the Mac may sleep for months. Then the network and the app fail as
/// it catches up. The message goes once, or is a draft that they are told of, for the right reason.
/// `POSTHOUSE_SEND_SEEDS` says which runs.
#[tokio::test(start_paused = true)]
async fn whatever_becomes_of_a_draft_that_waits_it_is_sent_or_told_of() {
    let seeds = std::env::var("POSTHOUSE_SEND_SEEDS").unwrap_or("0..200".into());
    let (from, to) = seeds.split_once("..").unwrap();
    for seed in from.parse().unwrap()..to.parse().unwrap() {
        let _seed = Seed(seed);
        wait_at_random(fastrand::Rng::with_seed(seed)).await;
    }
}

async fn wait_at_random(mut random: fastrand::Rng) {
    let mut mac = Mac::new().await;
    mac.server.page_size(random.usize(1..4));
    let backup = |mac: &Mac| {
        let mut copy = None;
        let keep = |held: &mut support::FakeMailbox| copy = Some(held.clone());
        mac.server.edit(mac.mailbox, keep);
        vec![(mac.mailbox, copy.unwrap())]
    };
    let draft = Uuid::now_v7();
    let check_drafts = |mac: &Mac| {
        let state = mac.store().draft_state(mac.mailbox, draft).unwrap();
        let messages: Vec<Uuid> = state.iter().map(|state| state.message_id).collect();
        let trash = mac.server.label(mac.mailbox, LabelRole::Trash);
        check_listed(&mac.store(), mac.view(LabelRole::Drafts), trash, &messages);
    };
    // Each run has files of its own.
    let n = random.u16(..);
    // Not by its last bit, which says whether a letter keeps the subject of the original.
    let kind = ["", "", ANSWER, FORWARD][usize::from(n / 2 % 4)];
    let (first, since) = (format!("{kind}first {n}"), format!("{kind}typed since {n}"));
    let mut answered = None;
    if !kind.is_empty() {
        let original = if kind == FORWARD {
            original_with_file()
        } else {
            original()
        };
        let role = LabelRole::Inbox;
        let original = mac.server.deliver_parsed(mac.mailbox, &original, role).id;
        mac.settle().await;
        if kind == FORWARD {
            mac.forward(draft, original).await;
        } else {
            mac.reply(draft, original, ReplyTo::Sender).await;
            answered = Some(original);
        }
    }
    let mut backups = vec![backup(&mac)];
    mac.type_letter(draft, &first).await;
    mac.attach_files_for(mac.mailbox, draft, &first).await;
    mac.save(draft).await;
    mac.settle().await;
    let message = mac.message(draft);
    backups.push(backup(&mac));
    // The text sent, and whether a save of it goes first.
    let (text, mut has_save) = match random.u8(..3) {
        0 => (first.as_str(), false),
        1 => (since.as_str(), true),
        _ => {
            mac.type_letter(draft, &since).await;
            mac.attach_files_for(mac.mailbox, draft, &since).await;
            mac.save(draft).await;
            mac.settle().await;
            backups.push(backup(&mac));
            (since.as_str(), false)
        }
    };
    let there = |mac: &Mac| mac.server.drafts(mac.mailbox).contains_key(&message);
    let (mut is_changed, mut is_deleted, mut is_binned) = (false, false, false);
    let (mut is_restored, mut is_sent_elsewhere) = (false, false);

    // The Mac may hear first that another Device changed, sent or deleted it.
    let mut knew_gone = false;
    if random.bool() {
        let what = random.u8(..4);
        println!("known {what}");
        if what == 0 {
            mac.save_elsewhere(message, "theirs");
            is_changed = true;
        }
        if [1, 2].contains(&what) {
            send_elsewhere(&mac, message);
            is_sent_elsewhere = true;
        }
        if [2, 3].contains(&what) {
            mac.server.delete(mac.mailbox, message);
            (is_deleted, knew_gone, has_save) = (true, true, true);
        }
        mac.settle().await;
    }
    mac.go_offline().await;
    if random.bool() {
        mac.type_letter(draft, text).await;
        mac.attach_files_for(mac.mailbox, draft, text).await;
        mac.save(draft).await;
    }
    mac.type_letter(draft, text).await;
    if !mac
        .store()
        .draft_files(mac.mailbox, draft)
        .unwrap()
        .is_empty()
        || has_save
    {
        mac.attach_files_for(mac.mailbox, draft, text).await;
    }
    mac.send(draft).await.unwrap();
    check_drafts(&mac);

    // What the others do.
    let mut is_left_alone = true;
    for _ in 0..random.usize(..4) {
        let what = random.u8(..7);
        println!("{what}");
        is_left_alone &= what == 5;
        match what {
            0..=1 if there(&mac) => {
                mac.server.delete(mac.mailbox, message);
                is_deleted = true;
            }
            2 if there(&mac) => {
                mac.save_elsewhere(message, "theirs");
                is_changed = true;
            }
            3 if there(&mac) => {
                let trash = mac.server.label(mac.mailbox, LabelRole::Trash);
                let bin = |m: &mut Message| m.labels.push(trash);
                mac.server.change(mac.mailbox, message, bin);
                is_binned = true;
            }
            6 if there(&mac) => {
                send_elsewhere(&mac, message);
                is_sent_elsewhere = true;
            }
            4 => {
                let point = random.usize(..backups.len());
                mac.server.restore_to(vec![backups[point][0].clone()]);
                is_restored = true;
            }
            5 => backups.push(backup(&mac)),
            _ => {}
        }
    }
    let is_there = there(&mac);
    let mut is_known_deleted = false;
    mac.server.edit(mac.mailbox, |held| {
        is_known_deleted = held.deleted.iter().any(|deleted| deleted.id == message);
    });
    let is_old = random.u8(..3) == 0;
    if is_old {
        mac.clock.sleep_through(Duration::from_secs(91 * 86_400));
    }

    // And what goes wrong as the Mac comes back.
    mac.server.set_offline(false);
    let (mut is_calm, mut is_heard, mut has_lost_mailbox) = (true, true, false);
    for _ in 0..random.usize(..4) {
        let what = random.u8(..8);
        println!("trouble {what}");
        is_heard &= !matches!(what, 0 | 1 | 3);
        match what {
            0 if random.bool() => mac.server.cut_uploads_after(random.usize(..100_000)),
            0 => mac.server.cut_off_after(random.usize(..8)),
            1 => mac.server.lose_next_results(),
            2 => mac
                .server
                .slow_uploads(Duration::from_secs(random.u64(..40))),
            3 => {
                mac.killed().await;
                mac.engine.start();
            }
            4 => {
                let point = random.usize(..backups.len());
                let to = vec![backups[point][0].clone()];
                mac.server.restore_after(random.usize(..8), to);
                (is_restored, is_calm) = (true, false);
            }
            7 => {
                mac.server.hide_mailbox(mac.mailbox);
                mac.engine.refresh_mailboxes();
                tokio::time::sleep(Duration::from_secs(2)).await;
                mac.server.return_mailbox(mac.mailbox);
                mac.engine.refresh_mailboxes();
                has_lost_mailbox = true;
            }
            _ => mac.server.set_offline(false),
        }
        mac.engine.sync_now();
        let wait = [0, 3, 200, 30_000][random.usize(..4)];
        tokio::time::sleep(Duration::from_millis(wait)).await;
        check_drafts(&mac);
    }
    mac.server.calm();
    mac.settle().await;

    let mut raws: Vec<String> = Vec::new();
    for is_launched in [false, true] {
        if is_launched {
            mac.killed().await;
            mac.engine.start();
            mac.settle().await;
        } else if has_lost_mailbox {
            // The next launch saves what was given up with the Mailbox.
            continue;
        }
        check_drafts(&mac);
        assert_eq!(mac.unsent(), 0);
        assert_eq!(mac.waits(), [] as [Uuid; 0]);
        // Each has the files of its text, and none of another's.
        for raw in mac.server.drafts(mac.mailbox).into_values() {
            if posthouse_mime::parse(raw.as_bytes()).snippet == text {
                support::mac::read_with_files(raw.as_bytes());
            }
        }
        mac.server.edit(mac.mailbox, |held| {
            raws.extend(
                held.done
                    .delivered
                    .iter()
                    .chain(&held.done.uncertain)
                    .cloned(),
            );
        });
        for raw in raws.drain(..) {
            support::mac::read_with_files(&mac.server.raw(&raw));
        }
        for action in mac.server.acted(mac.mailbox) {
            if let Change::Send { answers, .. } = action.change {
                assert_eq!(answers, answered);
            }
        }
        let (went, uncertain, told) = (mac.went_out(), mac.uncertain(), mac.dropped());
        let is_send = |dropped: &DroppedAction| matches!(dropped.change, Change::Send { .. });
        let told: Vec<DroppedAction> = told.into_iter().filter(is_send).collect();
        println!("{went:?} {uncertain:?} {told:?} {:?}", mac.on_server());
        assert!(went.len() <= 1 && went.iter().chain(&uncertain).all(|said| said == text));
        // A second restore can forget that one was made.
        assert!(uncertain.len() <= 1 || !is_calm);
        assert!(!went.is_empty() || !uncertain.is_empty() || !told.is_empty());
        assert!(told.len() <= 1);
        // It may have gone too, if a try got no answer.
        let is_kept = mac.on_server().iter().any(|said| said == text);
        if let [dropped] = told.as_slice() {
            // What a restore loses from Trash or from Sent isn't brought back.
            let may_be_gone = (is_binned || is_sent_elsewhere) && is_restored;
            let subject = subject_of(text);
            let is_sent = !went.is_empty()
                || !uncertain.is_empty()
                || (is_sent_elsewhere && mac.listed(LabelRole::Sent).contains(&subject));
            assert!(is_kept || is_sent || may_be_gone);
            if is_kept {
                let listed = [LabelRole::Drafts, LabelRole::Trash].map(|role| mac.listed(role));
                assert!(listed.iter().flatten().any(|listed| *listed == subject));
                assert!(is_binned || listed[0].contains(&subject));
                // A launch forgets one that was under Sent, and a restore can make it a draft again.
                match &dropped.draft {
                    Some(open) => assert_eq!(open.content, letter(text)),
                    None => assert!(may_be_gone, "the text can be opened"),
                }
            }
            assert!(dropped.reason != DropReason::TooOld || is_old);
            assert!(dropped.reason != DropReason::DeletedElsewhere || is_deleted);
        }
        let is_told_of = |why: &DropReason| told.iter().any(|dropped| dropped.reason == *why);
        let is_untouched = !is_changed && !is_deleted && !is_binned && !is_sent_elsewhere;
        if is_old {
            let is_told_sent = is_sent_elsewhere && told.iter().any(|d| says_sent(&d.reason));
            let is_told_of_mailbox = is_told_of(&DropReason::MailboxGone);
            let is_told_why = is_told_of(&DropReason::TooOld) || is_told_sent || is_told_of_mailbox;
            assert!(is_told_why || !is_calm);
            assert!(went.is_empty() || !is_calm);
        } else if is_untouched && !has_lost_mailbox {
            assert_eq!(told, [], "a restore alone stops nothing");
        }
        if is_calm && is_heard {
            assert_eq!(uncertain, [""; 0], "every try was answered");
        }
        if !is_restored && !is_old && is_untouched && !has_lost_mailbox {
            assert_eq!((went.len(), uncertain.len()), (1, 0));
        }
        if is_sent_elsewhere && !is_restored {
            assert_eq!((went.len(), uncertain.len()), (0, 0), "it was sent already");
            assert!(is_old || has_lost_mailbox || says_sent(&told[0].reason));
        } else if knew_gone && is_left_alone && !is_restored && !is_old && !has_lost_mailbox {
            assert_eq!(told, [], "whoever sent it knew that it had gone");
            assert_eq!((went.len(), uncertain.len()), (1, 0));
        }
        let is_plain = !is_sent_elsewhere && !knew_gone && !has_lost_mailbox;
        if is_plain && has_save && is_calm && !is_old && !is_there {
            if is_known_deleted {
                assert!(is_told_of(&DropReason::DeletedElsewhere));
                assert_eq!((went.len(), uncertain.len()), (0, 0));
            } else {
                assert_eq!(told, [], "the restore lost it, whoever had deleted it");
            }
        }
    }
    // Whatever they were told, and whenever they read it, Send alone sends no second one.
    if is_sent_elsewhere && !is_restored {
        for dropped in mac.dropped() {
            let Some(open) = dropped.draft else { continue };
            let sent = mac.send(open.id).await;
            let asks = Err(EngineError::SendRefused(SendRefusal::AlreadySent));
            assert!(sent == asks || (sent.is_ok() && !says_sent(&dropped.reason)));
        }
        mac.settle().await;
        assert_eq!(mac.went_out(), [""; 0], "it was sent already");
    }
}

/// As `a_send_given_up_is_no_second_message_when_it_is_sent_from_the_notice`, but the answer that
/// says another Mac had sent it comes only once it has been sent again from the notice.
#[tokio::test(start_paused = true)]
async fn a_send_from_the_notice_goes_nowhere_when_the_answer_comes_after_it() {
    let mac = Mac::new().await;
    let draft = mac.saved("hello").await;
    let message = mac.message(draft);
    mac.server
        .fail_always(sends, Duration::ZERO, Some((500, None)));
    mac.send(draft).await.unwrap();
    tokio::time::sleep(Duration::from_secs(1)).await;
    send_elsewhere(&mac, message);
    mac.server.delete(mac.mailbox, message);
    mac.engine.sync_now();
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert_eq!(mac.waits(), [message]);
    mac.clock.sleep_through(Duration::from_secs(91 * 86_400));
    let (saving, go_on) = mac.server.gate(saves);
    mac.server.recover();
    mac.engine.sync_now();
    saving.await.unwrap();
    let dropped = mac.dropped();
    assert_eq!(dropped.len(), 1);
    assert_eq!(dropped[0].reason, DropReason::TooOld);
    let open = dropped[0].draft.clone().unwrap();
    mac.send(open.id).await.unwrap();
    go_on.send(()).unwrap();
    mac.settle().await;
    let dropped = mac.dropped();
    assert_eq!(mac.went_out(), [""; 0]);
    assert_eq!(dropped.len(), 1);
    assert!(says_sent(&dropped[0].reason), "{dropped:?}");
    mac.assert_kept_as_draft("hello");
}

/// A send given up for its age, of a draft that another Mac sent and deleted. The person reads the
/// notice while the save that would find that out has no answer yet. Returns the draft the notice
/// opens, and what lets the answer come.
async fn notice_before_the_answer(
    mac: &Mac,
    draft: Uuid,
) -> (Uuid, tokio::sync::oneshot::Sender<()>) {
    let message = mac.message(draft);
    mac.server
        .fail_always(sends, Duration::ZERO, Some((500, None)));
    mac.send(draft).await.unwrap();
    tokio::time::sleep(Duration::from_secs(1)).await;
    send_elsewhere(mac, message);
    mac.server.delete(mac.mailbox, message);
    mac.clock.sleep_through(Duration::from_secs(91 * 86_400));
    let (saving, go_on) = mac.server.gate(saves);
    mac.server.recover();
    mac.engine.sync_now();
    saving.await.unwrap();
    let dropped = mac.dropped();
    assert_eq!(dropped.len(), 1);
    assert_eq!(dropped[0].reason, DropReason::TooOld);
    (dropped[0].draft.clone().unwrap().id, go_on)
}

/// The person reads that a message wasn't sent, and opens it. Only then does the answer say that
/// another Mac had sent it, which makes the text a draft of its own. So nothing but this Mac can
/// know that Send, in the window that is open already, would send it twice.
#[tokio::test(start_paused = true)]
async fn a_notice_read_before_the_answer_sends_no_second_message() {
    for since in ["nothing", "typed", "killed", "killed first", "restored"] {
        println!("{since}");
        let mut mac = Mac::new().await;
        let none = mac.backup();
        let draft = mac.saved("hello").await;
        let (open, go_on) = notice_before_the_answer(&mac, draft).await;
        if since == "killed first" {
            mac.killed().await;
            mac.engine.start();
        }
        // The one killed has let go of its request.
        let _ = go_on.send(());
        mac.settle().await;
        let mut text = "hello";
        match since {
            "typed" => {
                text = "typed since";
                mac.type_letter(open, text).await;
                mac.save(open).await;
                mac.settle().await;
            }
            "killed" => {
                mac.killed().await;
                mac.engine.start();
                mac.settle().await;
            }
            "restored" => {
                // The server forgets that it was sent, and the draft too.
                mac.server.edit(mac.mailbox, |mailbox| {
                    mailbox.sent.clear();
                    mailbox.deleted.clear();
                });
                mac.restored_with(none).await;
                mac.settle().await;
            }
            _ => {}
        }
        assert_eq!(mac.dropped()[0].reason, DropReason::SentElsewhere);
        mac.assert_asks_before_a_second_copy(open, text).await;
    }
}

/// The same for a reply and a forward, with files, which go whole once the person says yes.
#[tokio::test(start_paused = true)]
async fn a_reply_or_a_forward_isnt_sent_twice_from_a_notice_read_too_soon() {
    for (kind, original) in [(ANSWER, original()), (FORWARD, original_with_file())] {
        let mac = Mac::new().await;
        let role = LabelRole::Inbox;
        let original = mac.server.deliver_parsed(mac.mailbox, &original, role).id;
        mac.settle().await;
        let draft = Uuid::now_v7();
        if kind == FORWARD {
            mac.forward(draft, original).await;
        } else {
            mac.reply(draft, original, ReplyTo::Sender).await;
        }
        // One whose text goes with files.
        let mut texts = (0..).map(|n| format!("{kind}{n}"));
        let text = texts
            .find(|text| !support::mac::files_for(text).is_empty())
            .unwrap();
        mac.type_letter(draft, &text).await;
        mac.attach_files_for(mac.mailbox, draft, &text).await;
        mac.save(draft).await;
        mac.settle().await;
        let (open, go_on) = notice_before_the_answer(&mac, draft).await;
        go_on.send(()).unwrap();
        mac.settle().await;

        assert_eq!(mac.dropped()[0].reason, DropReason::SentElsewhere);
        mac.assert_asks_before_a_second_copy(open, &text).await;
        let mut raws = Vec::new();
        mac.server
            .edit(mac.mailbox, |mailbox| raws = mailbox.done.delivered.clone());
        support::mac::read_with_files(&mac.server.raw(&raws[0]));
    }
}

/// Another Mac sends a draft that is open here, and what is typed here is saved before anyone
/// presses Send. So no send is given up, and nobody is told anything.
#[tokio::test(start_paused = true)]
async fn a_draft_saved_after_another_mac_sent_it_asks_before_it_is_sent() {
    let mac = Mac::new().await;
    let draft = mac.saved("hello").await;
    send_elsewhere(&mac, mac.message(draft));
    mac.type_letter(draft, "typed since").await;
    mac.save(draft).await;
    mac.settle().await;

    assert_eq!(mac.dropped(), []);
    mac.assert_asks_before_a_second_copy(draft, "typed since")
        .await;
}

/// A second window that says the same goes along to the copy, and asks too.
#[tokio::test(start_paused = true)]
async fn a_second_window_on_a_draft_sent_elsewhere_asks_too() {
    let mac = Mac::new().await;
    let (first, second, copy) = mac.two_windows_on(letter("hello")).await;
    send_elsewhere(&mac, copy);
    mac.type_letter(first, "typed since").await;
    mac.type_letter(second, "typed since").await;
    mac.save(first).await;
    mac.go_online().await;
    mac.settle().await;

    assert_eq!(mac.message(first), mac.message(second));
    let asks = Err(EngineError::SendRefused(SendRefusal::AlreadySent));
    assert_eq!(mac.send(first).await, asks);
    mac.assert_asks_before_a_second_copy(second, "typed since")
        .await;
}

/// The server refuses it since another Mac had sent it, which makes the text another draft. A
/// second press of Send, by someone yet to be told, sends nothing.
#[tokio::test(start_paused = true)]
async fn a_second_press_after_already_sent_asks_first() {
    let mac = Mac::new().await;
    let draft = mac.saved("hello").await;
    send_elsewhere(&mac, mac.message(draft));
    mac.send(draft).await.unwrap();
    mac.settle().await;

    let dropped = mac.dropped();
    assert_eq!(dropped.len(), 1);
    assert!(matches!(dropped[0].reason, DropReason::Rejected(_)));
    mac.assert_asks_before_a_second_copy(draft, "hello").await;
}

/// The server need not know any more after 90 days that it took a send. One that old is given up
/// before it is tried, though the pass that does the same is held up.
#[tokio::test(start_paused = true)]
async fn a_send_over_90_days_old_isnt_tried_while_a_pass_is_held_up() {
    let mac = Mac::new().await;
    let draft = mac.saved("hello").await;
    let message = mac.message(draft);
    mac.server
        .fail_always(sends, Duration::ZERO, Some((500, None)));
    mac.send(draft).await.unwrap();
    tokio::time::sleep(Duration::from_secs(1)).await;
    mac.clock.sleep_through(Duration::from_secs(91 * 86_400));
    let (asking, go_on) = mac.server.gate(to("/me"));
    mac.engine.refresh_mailboxes();
    asking.await.unwrap();
    mac.server.recover();
    mac.engine.sync_now();
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert_eq!(mac.went_out(), [""; 0]);
    assert_eq!(mac.message(draft), message);
    mac.assert_told(draft, "hello", &DropReason::TooOld);
    go_on.send(()).unwrap();
    mac.settle().await;

    assert_eq!(mac.sent_actions(), []);
    mac.assert_kept_as_draft("hello");
}

/// An app from before this kept the notice, and not that Send is to ask.
#[tokio::test(start_paused = true)]
async fn a_draft_told_of_as_sent_by_an_older_app_asks_too() {
    for has_save in [true, false] {
        let mut mac = Mac::new().await;
        let draft = mac.saved("hello").await;
        send_elsewhere(&mac, mac.message(draft));
        if has_save {
            mac.type_letter(draft, "typed since").await;
        }
        mac.send(draft).await.unwrap();
        mac.settle().await;
        assert!(says_sent(&mac.dropped()[0].reason));
        let path = mac.dir.path().join("engine/store.sqlite");
        let elsewhere = tempfile::tempdir().unwrap();
        mac.engine = support::mac::open(&mac.server, elsewhere.path(), &mac.clock).0;
        let conn = rusqlite::Connection::open(path).unwrap();
        conn.execute_batch(
            "ALTER TABLE drafts DROP COLUMN was_sent;
             ALTER TABLE drafts DROP COLUMN may_repeat;
             ALTER TABLE messages DROP COLUMN was_sent;
             ALTER TABLE mailboxes DROP COLUMN name;
             PRAGMA user_version = 18;",
        )
        .unwrap();
        drop(conn);
        mac.killed().await;
        mac.engine.start();
        mac.settle().await;

        let text = if has_save { "typed since" } else { "hello" };
        mac.assert_asks_before_a_second_copy(draft, text).await;
    }
}

/// The order that failed on slow machines. The send is due again before the pass has given it up for
/// its age, and another Mac has sent the draft and deleted it. Were it tried, the server would say
/// `already-sent`, but only as long as it remembers. So it is given up, and its save finds out.
#[tokio::test(start_paused = true)]
async fn an_old_send_of_a_draft_sent_elsewhere_isnt_tried_before_a_pass_gives_it_up() {
    let mac = Mac::new().await;
    let draft = mac.saved("hello").await;
    let message = mac.message(draft);
    mac.server
        .fail_always(sends, Duration::ZERO, Some((500, None)));
    mac.send(draft).await.unwrap();
    tokio::time::sleep(Duration::from_secs(1)).await;
    send_elsewhere(&mac, message);
    mac.server.delete(mac.mailbox, message);
    mac.clock.sleep_through(Duration::from_secs(91 * 86_400));
    let (asking, go_on) = mac.server.gate(to("/me"));
    mac.engine.refresh_mailboxes();
    asking.await.unwrap();
    mac.server.recover();
    mac.engine.sync_now();
    tokio::time::sleep(Duration::from_secs(5)).await;
    go_on.send(()).unwrap();
    mac.settle().await;

    assert_eq!(mac.sent_actions(), [], "it was never tried again");
    mac.assert_told(draft, "hello", &DropReason::SentElsewhere);
    mac.assert_asks_before_a_second_copy(draft, "hello").await;
}

/// What holds a send up once its age has been looked at.
#[derive(Clone, Copy, Debug, PartialEq)]
enum HeldUpBy {
    /// The server says that it has the raw message already.
    Asking,
    Upload,
    /// The server refuses the access token, and the send goes again with a new one.
    Refresh,
}

/// It is under 90 days old as its turn comes, and over by the time that it could be posted. The
/// server need not know by then that it took it before, so it isn't posted.
#[tokio::test(start_paused = true)]
async fn a_send_that_comes_of_age_just_before_it_is_posted_isnt() {
    for by in [HeldUpBy::Asking, HeldUpBy::Upload, HeldUpBy::Refresh] {
        println!("{by:?}");
        let mac = Mac::new().await;
        let draft = mac.saved("hello").await;
        mac.server
            .fail_always(sends, Duration::ZERO, Some((500, None)));
        mac.send(draft).await.unwrap();
        tokio::time::sleep(Duration::from_secs(1)).await;
        mac.clock.sleep_through(Duration::from_secs(89 * 86_400));
        // No pass gives it up meanwhile.
        let (asking, let_pass) = mac.server.gate(to("/me"));
        mac.engine.refresh_mailboxes();
        asking.await.unwrap();
        mac.server.recover();
        let (held, go_on) = match by {
            HeldUpBy::Asking => mac.server.gate_answer(|r| r.method == Method::Head),
            HeldUpBy::Upload => {
                mac.server
                    .edit(mac.mailbox, |mailbox| mailbox.uploads.clear());
                mac.server.gate_answer(|r| r.method == Method::Put)
            }
            HeldUpBy::Refresh => {
                let (posting, refuse) = mac.server.gate(sends);
                mac.engine.sync_now();
                posting.await.unwrap();
                mac.server.expire_access_tokens();
                let held = mac.server.gate(to("/auth/refresh"));
                refuse.send(()).unwrap();
                held
            }
        };
        mac.engine.sync_now();
        held.await.unwrap();
        mac.clock.sleep_through(Duration::from_secs(2 * 86_400));
        go_on.send(()).unwrap();
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert_eq!(mac.went_out(), [""; 0]);
        mac.assert_told(draft, "hello", &DropReason::TooOld);
        let_pass.send(()).unwrap();
        mac.settle().await;

        assert_eq!(mac.sent_actions(), []);
        mac.assert_kept_as_draft("hello");
        mac.send(draft).await.unwrap();
        mac.settle().await;
        assert_eq!(mac.went_out(), ["hello"], "it can still go");
    }
}

/// The same for what a pass posts.
#[tokio::test(start_paused = true)]
async fn a_change_that_comes_of_age_just_before_it_is_posted_isnt() {
    let mac = Mac::new().await;
    let message = mac.message(mac.saved("hello").await);
    let before = mac.server.acted(mac.mailbox).len();
    mac.go_offline().await;
    let starring = mac
        .engine
        .set_flag(mac.mailbox, vec![message], Flag::Starred, true, None);
    starring.await.unwrap();
    mac.clock.sleep_through(Duration::from_secs(89 * 86_400));
    let (posting, refuse) = mac.server.gate(to("/actions"));
    mac.server.set_offline(false);
    mac.engine.sync_now();
    posting.await.unwrap();
    mac.server.expire_access_tokens();
    let (refreshing, go_on) = mac.server.gate(to("/auth/refresh"));
    refuse.send(()).unwrap();
    refreshing.await.unwrap();
    mac.clock.sleep_through(Duration::from_secs(2 * 86_400));
    go_on.send(()).unwrap();
    mac.settle().await;

    assert_eq!(mac.server.acted(mac.mailbox).len(), before);
    let dropped = mac.dropped();
    assert_eq!(dropped.len(), 1);
    assert_eq!(dropped[0].reason, DropReason::TooOld);
    assert_eq!(mac.unsent(), 0);
}

/// The server says that sending this is sending a message twice, and nothing has changed.
async fn assert_asks(mac: &Mac, draft: Uuid) {
    let asks = Err(EngineError::SendRefused(SendRefusal::AlreadySent));
    assert_eq!(mac.send(draft).await, asks);
    assert_eq!(mac.waits(), [] as [Uuid; 0]);
}

async fn say_yes(mac: &Mac, draft: Uuid) {
    let sending = mac.engine.send_draft_again(mac.mailbox, draft);
    sending.await.unwrap();
}

/// A Mac whose draft "hello" was sent elsewhere before it saved "typed since", two more on the same
/// server, and the draft that text became, which all three have.
async fn kept_beside_what_went() -> ([Mac; 3], Uuid) {
    let mac = Mac::new().await;
    let draft = mac.saved("hello").await;
    send_elsewhere(&mac, mac.message(draft));
    mac.type_letter(draft, "typed since").await;
    mac.save(draft).await;
    mac.settle().await;
    let copy = mac.message(draft);
    let second = Mac::on(&mac.server, mac.mailbox).await;
    let third = Mac::on(&mac.server, mac.mailbox).await;
    ([mac, second, third], copy)
}

/// Whether the server has the draft as one whose message went already.
fn is_marked(mac: &Mac, message: Uuid) -> bool {
    let mut is_marked = false;
    let see = |mailbox: &mut support::FakeMailbox| is_marked = mailbox.is_marked(message);
    mac.server.edit(mac.mailbox, see);
    is_marked
}

/// Has the server refuse the next `send`, for this reason, once `sending` has queued it.
async fn refuse_send(mac: &Mac, name: &'static str, sending: impl Future<Output = ()>) {
    let (asked, go_on) = mac.server.gate(sends);
    sending.await;
    mac.engine.sync_now();
    asked.await.unwrap();
    mac.server.reject_next(name);
    go_on.send(()).unwrap();
    mac.settle().await;
}

/// Only the first Mac was told that the message went. The others have the draft from the server.
#[tokio::test(start_paused = true)]
async fn every_mac_asks_before_a_message_that_went_already_goes_again() {
    let ([first, mut second, third], copy) = kept_beside_what_went().await;
    let there = second.open(copy).await.id;
    assert_asks(&second, there).await;

    second.type_letter(there, "more").await;
    second.save(there).await;
    second.settle().await;
    assert_asks(&second, there).await;
    second.killed().await;
    second.engine.start();
    second.settle().await;
    let there = second.open(copy).await.id;
    assert_asks(&second, there).await;
    second.go_offline().await;
    assert_asks(&second, there).await;
    assert_eq!(first.went_out(), [""; 0]);

    say_yes(&second, there).await;
    second.go_online().await;
    second.settle().await;

    assert_eq!(first.went_out(), ["more"]);
    for mac in [&first, &second, &third] {
        mac.settle().await;
        assert_eq!(mac.listed(LabelRole::Drafts), [""; 0]);
        assert_eq!(mac.unsent(), 0);
    }
}

/// What may become of a send that somebody said yes to, but for going.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Ends {
    Refused,
    CalledOff,
    TooOld,
    DeletedElsewhere,
    SaveRefused,
}

#[tokio::test(start_paused = true)]
async fn once_somebody_said_yes_no_mac_asks_again_however_that_send_ends() {
    let ends = [
        Ends::Refused,
        Ends::CalledOff,
        Ends::TooOld,
        Ends::DeletedElsewhere,
        Ends::SaveRefused,
    ];
    for (end, who) in ends
        .into_iter()
        .flat_map(|end| [0, 1, 2].map(|who| (end, who)))
    {
        println!("{end:?} {who}");
        let (macs, copy) = kept_beside_what_went().await;
        let second = &macs[1];
        let there = second.open(copy).await.id;
        // In a window that was open already.
        macs[0].open(copy).await;
        if end == Ends::Refused {
            refuse_send(second, "sending-not-allowed", say_yes(second, there)).await;
        } else {
            second.go_offline().await;
            say_yes(second, there).await;
            match end {
                Ends::CalledOff => {
                    assert_eq!(second.trash(copy).await.changes.len(), 1);
                }
                Ends::TooOld => second.clock.sleep_through(Duration::from_secs(91 * 86_400)),
                Ends::DeletedElsewhere => second.server.delete(second.mailbox, copy),
                Ends::SaveRefused => second.server.reject_next("bad-request"),
                Ends::Refused => unreachable!("it was sent above"),
            }
            second.go_online().await;
        }
        second.settle().await;
        let draft = second.message(there);
        if end == Ends::CalledOff {
            let trash = second.server.label(second.mailbox, LabelRole::Trash);
            second.server.change(second.mailbox, draft, |message| {
                message.labels.retain(|label| *label != trash);
            });
        }
        if end == Ends::SaveRefused {
            second.save(there).await;
            second.settle().await;
        }
        assert_eq!(second.went_out(), [""; 0]);
        assert!(!is_marked(second, draft));

        let mac = &macs[who];
        mac.settle().await;
        let open = mac.open(draft).await.id;
        mac.send(open).await.unwrap();
        mac.settle().await;
        assert_eq!(mac.went_out(), ["typed since"]);
    }
}

/// The yes was for the message that had gone by then. Another goes before the server hears of it.
#[tokio::test(start_paused = true)]
async fn a_yes_isnt_for_a_message_that_went_since() {
    for has_typed in [true, false] {
        let ([_first, second, third], copy) = kept_beside_what_went().await;
        let there = second.open(copy).await.id;
        second.go_offline().await;
        if has_typed {
            second.type_letter(there, "more").await;
        }
        say_yes(&second, there).await;
        send_elsewhere(&second, copy);
        second.go_online().await;
        second.settle().await;

        assert!(says_sent(&second.dropped()[0].reason));
        assert_eq!(second.went_out(), [""; 0]);
        assert_asks(&second, there).await;
        third.settle().await;
        let there = third.open(second.message(there)).await.id;
        assert_asks(&third, there).await;
    }
}

/// The server refused the send, so it is the Mac that makes a draft of the text.
#[tokio::test(start_paused = true)]
async fn the_draft_kept_of_a_send_refused_as_sent_already_asks_on_every_mac() {
    let mac = Mac::new().await;
    let other = Mac::on(&mac.server, mac.mailbox).await;
    let draft = mac.saved("hello").await;
    send_elsewhere(&mac, mac.message(draft));
    mac.send(draft).await.unwrap();
    mac.settle().await;
    assert!(matches!(mac.dropped()[0].reason, DropReason::Rejected(_)));

    other.settle().await;
    let there = other.open(mac.message(draft)).await.id;
    other.assert_asks_before_a_second_copy(there, "hello").await;
}

/// A restore loses the draft, that the first was sent, and that anything was deleted. A Mac that
/// has it, though only from the server, brings it back for the rest.
#[tokio::test(start_paused = true)]
async fn a_draft_that_a_restore_lost_asks_on_every_mac_once_one_has_saved_it_again() {
    for who in [0, 1] {
        for has_agreed in [false, true] {
            let (macs, copy) = kept_beside_what_went().await;
            let (mac, third) = (&macs[who], &macs[2]);
            let open = mac.open(copy).await.id;
            if has_agreed {
                refuse_send(mac, "sending-not-allowed", say_yes(mac, open)).await;
            }
            mac.restore_server(Vec::new());
            mac.server.edit(mac.mailbox, |mailbox| {
                mailbox.sent.clear();
                mailbox.deleted.clear();
                mailbox.deleted_marked.clear();
            });
            mac.idle_after(|| mac.engine.refresh_mailboxes()).await;
            mac.settle().await;
            assert_eq!(mac.on_server(), ["typed since"]);

            third.idle_after(|| third.engine.refresh_mailboxes()).await;
            third.settle().await;
            let there = third.open(mac.message(open)).await.id;
            for (mac, open) in [(mac, open), (third, there)] {
                if has_agreed {
                    continue;
                }
                assert_asks(mac, open).await;
            }
            if has_agreed {
                third.send(there).await.unwrap();
                third.settle().await;
                assert_eq!(third.went_out(), ["typed since"]);
            }
        }
    }
}

/// Another Mac has the draft, says yes and is refused, all before the answer that made the draft is
/// here. What a sync has brought by then is newer.
#[tokio::test(start_paused = true)]
async fn an_answer_later_than_somebodys_yes_doesnt_ask_again() {
    let mac = Mac::new().await;
    let other = Mac::on(&mac.server, mac.mailbox).await;
    let draft = mac.saved("hello").await;
    let sent = mac.message(draft);
    send_elsewhere(&mac, sent);
    let (answering, go_on) = mac.server.gate_answer(saves);
    mac.type_letter(draft, "typed since").await;
    mac.save(draft).await;
    answering.await.unwrap();
    let copy = *mac.server.drafts(mac.mailbox).keys().next().unwrap();
    assert!(is_marked(&mac, copy));

    other.settle().await;
    let there = other.open(copy).await.id;
    refuse_send(&other, "sending-not-allowed", say_yes(&other, there)).await;
    mac.engine.sync_now();
    let store = mac.store();
    let has_it = || {
        let thread = store.thread(mac.mailbox, copy).unwrap();
        thread.iter().any(|message| message.was_sent == Some(false))
    };
    mac.recorder.until(has_it).await;
    go_on.send(()).unwrap();
    mac.settle().await;

    assert_eq!(mac.message(draft), copy);
    mac.send(draft).await.unwrap();
    mac.settle().await;
    assert_eq!(mac.went_out(), ["typed since"]);
}

/// A server from before this says nothing of any draft. The Mac that it told asks all the same,
/// until somebody there says yes, and no other can know.
#[tokio::test(start_paused = true)]
async fn with_an_older_server_the_mac_it_told_asks() {
    let mut mac = Mac::new().await;
    let forget = |mailbox: &mut support::FakeMailbox| mailbox.knows_no_marks = true;
    mac.server.edit(mac.mailbox, forget);
    let other = Mac::on(&mac.server, mac.mailbox).await;
    let draft = mac.saved("hello").await;
    send_elsewhere(&mac, mac.message(draft));
    mac.type_letter(draft, "typed since").await;
    mac.save(draft).await;
    mac.settle().await;
    let copy = mac.message(draft);
    assert_asks(&mac, draft).await;
    // Any sync may bring the draft again.
    mac.server.mark_read(mac.mailbox, copy);
    mac.settle().await;
    mac.killed().await;
    mac.engine.start();
    mac.settle().await;
    assert_asks(&mac, draft).await;

    refuse_send(&mac, "sending-not-allowed", say_yes(&mac, draft)).await;
    mac.server.mark_read(mac.mailbox, copy);
    mac.settle().await;
    assert_eq!(mac.shown(copy).was_sent, None);
    other.settle().await;
    let there = other.open(copy).await.id;
    refuse_send(&other, "sending-not-allowed", async {
        other.send(there).await.unwrap();
    })
    .await;
    mac.send(draft).await.unwrap();
    mac.settle().await;
    assert_eq!(mac.went_out(), ["typed since"]);
}

/// Three Macs that have the draft "hello", whose message never went as far as any knows.
async fn on_three_macs() -> ([Mac; 3], Uuid) {
    let mac = Mac::new().await;
    let draft = mac.saved("hello").await;
    let message = mac.message(draft);
    let second = Mac::on(&mac.server, mac.mailbox).await;
    let third = Mac::on(&mac.server, mac.mailbox).await;
    ([mac, second, third], message)
}

/// The server comes to know that the draft's message went already, as when a save that it kept so
/// is asked for again once the draft it was for has been sent.
fn mark(mac: &Mac, message: Uuid) {
    let set = |message: &mut Message| message.was_sent = Some(true);
    mac.server.change(mac.mailbox, message, set);
}

/// The person is told that this wasn't sent, since nobody was asked.
fn assert_told_nobody_agreed(mac: &Mac, draft: Uuid, text: &str) {
    let dropped = mac.dropped();
    let DropReason::Rejected(problem) = &dropped[0].reason else {
        panic!("{dropped:?}")
    };
    assert_eq!(problem.name(), Some("repeat-not-agreed"));
    mac.assert_told(draft, text, &dropped[0].reason);
}

/// What becomes of the save before a send that the server refuses for want of a yes.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Saves {
    /// There is none.
    Nothing,
    Taken,
    Changed,
    Deleted,
    /// This Mac knew that the draft had gone, and not that its message had.
    KnownDeleted,
}

/// Nobody could be asked as this was sent: the server alone knew, and the Mac was offline. It is
/// refused, and from then on Send asks, on every Mac, until somebody says yes.
#[tokio::test(start_paused = true)]
async fn a_send_queued_before_the_server_said_that_it_went_already_is_refused_and_asks() {
    for saves in [
        Saves::Nothing,
        Saves::Taken,
        Saves::Changed,
        Saves::Deleted,
        Saves::KnownDeleted,
    ] {
        println!("{saves:?}");
        let ([_first, second, third], message) = on_three_macs().await;
        let there = second.open(message).await.id;
        second.go_offline().await;
        if saves == Saves::KnownDeleted {
            mark(&second, message);
            second.server.delete(second.mailbox, message);
            second.go_online().await;
            second.settle().await;
            second.go_offline().await;
        }
        let mut text = "hello";
        if saves != Saves::Nothing {
            text = "more";
            second.type_letter(there, text).await;
        }
        second.send(there).await.unwrap();
        if saves != Saves::KnownDeleted {
            mark(&second, message);
        }
        match saves {
            Saves::Changed => second.save_elsewhere(message, "theirs"),
            Saves::Deleted => second.server.delete(second.mailbox, message),
            _ => {}
        }
        second.go_online().await;
        second.settle().await;

        assert_eq!(second.went_out(), [""; 0]);
        second.assert_kept_as_draft(text);
        let kept = second.message(there);
        let is_same = matches!(saves, Saves::Nothing | Saves::Taken);
        assert_eq!(kept == message, is_same);
        if saves == Saves::Deleted {
            assert_eq!(second.dropped()[0].reason, DropReason::DeletedElsewhere);
        } else {
            assert_told_nobody_agreed(&second, there, text);
        }
        assert_asks(&second, there).await;
        third.settle().await;
        let on_third = third.open(kept).await.id;
        assert_asks(&third, on_third).await;

        refuse_send(&second, "sending-not-allowed", say_yes(&second, there)).await;
        third.settle().await;
        third.send(on_third).await.unwrap();
        third.settle().await;
        assert_eq!(third.went_out(), [text]);
        second.settle().await;
        assert_eq!(second.waits(), [] as [Uuid; 0]);
    }
}

/// The mark is noted with the refusal, so Send asks before any sync, offline and after a launch.
#[tokio::test(start_paused = true)]
async fn a_refusal_for_want_of_a_yes_is_enough_to_ask_from_then_on() {
    let ([_first, mut second, _third], message) = on_three_macs().await;
    let there = second.open(message).await.id;
    second.go_offline().await;
    second.send(there).await.unwrap();
    mark(&second, message);
    // No sync gets through.
    let is_sync = |request: &Request| request.path.ends_with("/changes");
    second
        .server
        .fail_always(is_sync, Duration::ZERO, Some((500, None)));
    second.server.set_offline(false);
    second.engine.sync_now();
    let store = second.store();
    let is_told = || !store.dropped_actions().unwrap().is_empty();
    second.recorder.until(is_told).await;

    assert_told_nobody_agreed(&second, there, "hello");
    assert_asks(&second, there).await;
    second.server.set_offline(true);
    second.killed().await;
    second.engine.start();
    assert_asks(&second, there).await;
}

/// Somebody agreed before the server said it, whether that comes before the save or between it and
/// the send.
#[tokio::test(start_paused = true)]
async fn a_yes_queued_before_the_server_said_that_it_went_already_holds() {
    for after_save in [false, true] {
        for is_refused in [false, true] {
            println!("{after_save} {is_refused}");
            let ([_first, second, third], message) = on_three_macs().await;
            let there = second.open(message).await.id;
            second.go_offline().await;
            say_yes(&second, there).await;
            if !after_save {
                mark(&second, message);
            }
            let (sending, go_on) = second.server.gate(sends);
            second.server.set_offline(false);
            second.engine.sync_now();
            sending.await.unwrap();
            if after_save {
                mark(&second, message);
            }
            if is_refused {
                second.server.reject_next("sending-not-allowed");
            }
            go_on.send(()).unwrap();
            second.settle().await;
            if is_refused && !after_save {
                third.settle().await;
                let there = third.open(message).await.id;
                third.send(there).await.unwrap();
                third.settle().await;
            }
            let went: &[&str] = if is_refused && after_save {
                &[]
            } else {
                &["hello"]
            };
            assert_eq!(second.went_out(), went);
        }
    }
}

/// The yes ends with what it was for, so it isn't there for a mark that comes long after.
#[tokio::test(start_paused = true)]
async fn a_yes_that_nothing_needed_isnt_kept() {
    let ([_first, second, _third], message) = on_three_macs().await;
    let there = second.open(message).await.id;
    refuse_send(&second, "sending-not-allowed", say_yes(&second, there)).await;
    mark(&second, message);
    second.settle().await;
    assert_asks(&second, there).await;
}

/// The answer to the refused send is lost. Another Mac says yes and is refused too, and the answer
/// that then comes is the first one. What a sync has brought by then is newer.
#[tokio::test(start_paused = true)]
async fn a_refusal_heard_later_than_somebodys_yes_doesnt_ask_again() {
    let ([_first, second, third], message) = on_three_macs().await;
    let there = second.open(message).await.id;
    second.go_offline().await;
    second.send(there).await.unwrap();
    mark(&second, message);
    let (answering, go_on) = second.server.gate_answer(sends);
    second.server.set_offline(false);
    second.engine.sync_now();
    answering.await.unwrap();
    third.settle().await;
    let on_third = third.open(message).await.id;
    refuse_send(&third, "sending-not-allowed", say_yes(&third, on_third)).await;
    assert!(!is_marked(&second, message));
    second.engine.sync_now();
    let store = second.store();
    let has_it = || {
        let thread = store.thread_of(second.mailbox, message).unwrap().unwrap();
        let thread = store.thread(second.mailbox, thread).unwrap();
        thread
            .iter()
            .any(|m| m.was_sent == Some(false) && m.version > 0)
            && store.synced_version(second.mailbox).unwrap()
                == Some(second.server.version(second.mailbox))
    };
    second.recorder.until(has_it).await;
    go_on.send(()).unwrap();
    second.settle().await;

    assert_told_nobody_agreed(&second, there, "hello");
    second.send(there).await.unwrap();
    second.settle().await;
    assert_eq!(second.went_out(), ["hello"]);
}

/// The same Action goes again once its answer was lost, and gets that answer, whether it was taken
/// or refused.
#[tokio::test(start_paused = true)]
async fn a_send_whose_answer_was_lost_gets_the_same_one() {
    for is_marked in [false, true] {
        let ([_first, second, _third], message) = on_three_macs().await;
        let there = second.open(message).await.id;
        second.go_offline().await;
        second.send(there).await.unwrap();
        if is_marked {
            mark(&second, message);
        }
        let (sending, go_on) = second.server.gate(sends);
        second.server.set_offline(false);
        second.engine.sync_now();
        sending.await.unwrap();
        second.server.lose_next_results();
        go_on.send(()).unwrap();
        second.settle().await;

        assert_eq!(second.sent_actions().len(), 1);
        if is_marked {
            assert_eq!(second.went_out(), [""; 0]);
            assert_told_nobody_agreed(&second, there, "hello");
            assert_asks(&second, there).await;
        } else {
            assert_eq!(second.went_out(), ["hello"]);
            assert_eq!(second.dropped(), []);
        }
    }
}

/// An app from before this queued it, and said nothing of whether anybody was asked. Taken for one
/// that nobody was asked about, it can't go twice without a question.
#[tokio::test(start_paused = true)]
async fn a_send_that_an_older_app_queued_is_refused_too() {
    let ([_first, mut second, _third], message) = on_three_macs().await;
    let there = second.open(message).await.id;
    second.go_offline().await;
    second.send(there).await.unwrap();
    let path = second.dir.path().join("engine/store.sqlite");
    let elsewhere = tempfile::tempdir().unwrap();
    second.engine = support::mac::open(&second.server, elsewhere.path(), &second.clock).0;
    let conn = rusqlite::Connection::open(path).unwrap();
    conn.execute_batch(
        "UPDATE outbox SET action = json_remove(action, '$.may_repeat');
         ALTER TABLE drafts DROP COLUMN may_repeat;
         ALTER TABLE messages DROP COLUMN was_sent;
         ALTER TABLE mailboxes DROP COLUMN name;
         PRAGMA user_version = 19;",
    )
    .unwrap();
    drop(conn);
    mark(&second, message);
    second.server.set_offline(false);
    second.killed().await;
    second.engine.start();
    second.settle().await;

    assert_eq!(second.went_out(), [""; 0]);
    assert_told_nobody_agreed(&second, there, "hello");
    assert_asks(&second, there).await;
}
