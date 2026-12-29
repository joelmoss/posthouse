//! Replies (docs/engine.md, "Replies"), against the fake server.

mod support;

use std::time::Duration;

use posthouse_engine::engine::EngineError;
use posthouse_engine::store::{DraftContent, DraftPlace, FileSource, OpenDraft, ReplyTo};
use posthouse_mime::{build_draft, read_draft_and_files};
use posthouse_protocol::{Change, Flag, LabelRole, Message};
use support::mac::{LOGO, Mac, assert_quotes, is_put, original, server};
use uuid::Uuid;

/// A Mac that has a message to answer.
async fn with_original() -> (Mac, Message) {
    let (server, mailbox) = server();
    let message = server.deliver_parsed(mailbox, &original(), LabelRole::Inbox);
    (Mac::on(&server, mailbox).await, message)
}

fn with_text(begun: &OpenDraft, text: &str) -> DraftContent {
    DraftContent {
        text: text.into(),
        ..begun.content.clone()
    }
}

trait Replies {
    async fn put(&self, id: Uuid, content: DraftContent);
    async fn settle(&self);
    fn raws(&self) -> Vec<String>;
    fn answers(&self) -> Vec<Option<Uuid>>;
    fn thread_of(&self, message: Uuid) -> Uuid;
}

impl Replies for Mac {
    async fn put(&self, id: Uuid, content: DraftContent) {
        let writing = self.engine.write_draft(self.mailbox, id, content);
        writing.await.unwrap();
    }

    /// Everything that waits has been answered, and what that did is here.
    async fn settle(&self) {
        for _ in 0..5 {
            self.engine.sync_now();
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
        assert_eq!(self.unsent(), 0);
    }

    /// The raw message of each draft on the server.
    fn raws(&self) -> Vec<String> {
        self.server.drafts(self.mailbox).into_values().collect()
    }

    /// The Message that each `send` named.
    fn answers(&self) -> Vec<Option<Uuid>> {
        let acted = self.server.acted(self.mailbox).into_iter();
        let answers = acted.filter_map(|action| match action.change {
            Change::Send { answers, .. } => Some(answers),
            _ => None,
        });
        answers.collect()
    }

    fn thread_of(&self, message: Uuid) -> Uuid {
        let thread = self.store().thread_of(self.mailbox, message).unwrap();
        thread.unwrap()
    }
}

#[tokio::test(start_paused = true)]
async fn a_reply_begins_with_whom_it_goes_to_and_the_original_under_it() {
    let (mac, message) = with_original().await;
    let id = Uuid::now_v7();
    let begun = mac.reply(id, message.id, ReplyTo::Sender).await;
    assert_eq!(begun.id, id);
    let expected = DraftContent {
        to: "Grace Hopper <grace@example.org>".into(),
        subject: "Re: Lunch".into(),
        ..DraftContent::default()
    };
    assert_eq!(begun.content, expected);
    assert_eq!(begun.files, []);
    let quote = begun.quote.unwrap();
    let line = "On 28 Dec 2026 at 10:04, Grace Hopper <grace@example.org> wrote:";
    assert_eq!(quote.attribution, line);
    assert!(!quote.has_remote_content);
    assert!(quote.html.contains("<p style=\"color:red\">On Friday?</p>"));
    let picture = format!("<img src=\"posthouse-part://{id}/1\">");
    assert!(quote.html.contains(&picture), "{}", quote.html);
    assert!(!quote.html.contains("wrote:"));

    let part = mac.engine.part(mac.mailbox, id, "1".into()).await.unwrap();
    assert_eq!((&*part.content_type, &*part.bytes), ("image/png", LOGO));
    for none in ["2", "0", "1.1", "-1", "x", ""] {
        let part = mac.engine.part(mac.mailbox, id, none.into()).await;
        assert_eq!(part, Err(EngineError::NotFound), "{none}");
    }
    let elsewhere = mac.engine.part(Uuid::now_v7(), id, "1".into()).await;
    assert_eq!(elsewhere, Err(EngineError::NotFound));
}

#[tokio::test(start_paused = true)]
async fn an_untouched_reply_leaves_nothing() {
    let (mut mac, message) = with_original().await;
    let id = Uuid::now_v7();
    let begun = mac.reply(id, message.id, ReplyTo::Sender).await;
    mac.put(id, begun.content.clone()).await;
    mac.save(id).await;
    assert_eq!(mac.store().draft_state(mac.mailbox, id).unwrap(), None);
    assert_eq!(mac.unsent(), 0);
    assert_eq!(mac.store().stranded_drafts().unwrap(), []);
    assert_eq!(mac.kept_files(), 1);
    // Its window closes.
    mac.engine
        .delete_emptied_draft(mac.mailbox, id)
        .await
        .unwrap();
    mac.engine.forget_removed_files(id).await.unwrap();
    assert_eq!(mac.kept_files(), 0);
    mac.settle().await;
    assert_eq!((mac.raws(), mac.rows(LabelRole::Drafts).len()), (vec![], 0));

    // Or the app is killed.
    mac.reply(id, message.id, ReplyTo::Sender).await;
    assert_eq!(mac.kept_files(), 1);
    mac.killed().await;
    assert_eq!(mac.kept_files(), 0);
    assert_eq!(mac.store().draft_state(mac.mailbox, id).unwrap(), None);
}

#[tokio::test(start_paused = true)]
async fn any_change_makes_it_a_draft_with_its_quote() {
    let (mac, message) = with_original().await;
    let recipients = Uuid::now_v7();
    let begun = mac.reply(recipients, message.id, ReplyTo::Sender).await;
    // It is still one however often the Mac hears whose it is and what it may open.
    mac.idle_after(|| mac.engine.refresh_mailboxes()).await;
    let to = String::new();
    mac.put(
        recipients,
        DraftContent {
            to,
            ..begun.content
        },
    )
    .await;
    mac.save(recipients).await;

    let file = Uuid::now_v7();
    mac.reply(file, message.id, ReplyTo::Sender).await;
    let holds = FileSource::Bytes(b"menu".to_vec());
    let kind = "text/plain".to_owned();
    let attaching = mac
        .engine
        .attach_file(mac.mailbox, file, "menu.txt".into(), kind, holds);
    let attached = attaching.await.unwrap();
    mac.save(file).await;
    // The quote's picture is no attachment, here or as the server has it.
    let message_id = mac.message(file);
    let shown = mac.shown(message_id).attachments;
    assert_eq!(shown.len(), 1);
    assert_eq!(
        (shown[0].filename.as_deref(), shown[0].size),
        (Some("menu.txt"), 4)
    );
    assert_eq!(
        mac.store().draft_files(mac.mailbox, file).unwrap(),
        [attached]
    );
    mac.settle().await;
    let raws = mac.raws();
    assert_eq!(raws.len(), 2);
    let files: usize = raws
        .iter()
        .map(|raw| assert_quotes(raw.as_bytes()).len())
        .sum();
    assert_eq!(files, 1);
    assert_eq!(mac.shown(message_id).attachments, shown);
    // How long it is counts the picture too.
    let state = mac.store().draft_state(mac.mailbox, file).unwrap().unwrap();
    assert!(raws.iter().any(|raw| raw.len() as u64 == state.length));
}

#[tokio::test(start_paused = true)]
async fn it_shows_in_the_thread_it_answers_before_the_server_has_it_and_after() {
    let (mac, message) = with_original().await;
    mac.engine
        .body(mac.mailbox, message.id, false)
        .await
        .unwrap();
    mac.go_offline().await;
    let id = Uuid::now_v7();
    let begun = mac.reply(id, message.id, ReplyTo::Sender).await;
    mac.put(id, with_text(&begun, "Yes.")).await;
    mac.save(id).await;
    let draft = mac.message(id);
    let check = |mac: &Mac| {
        assert_eq!(mac.thread_of(draft), message.thread_id);
        let thread = mac.store().thread(mac.mailbox, message.thread_id).unwrap();
        let ids: Vec<Uuid> = thread.iter().map(|m| m.id).collect();
        assert_eq!(ids, [message.id, draft]);
        assert!(thread.iter().all(|m| m.thread_id == message.thread_id));
        let drafts = mac.rows(LabelRole::Drafts);
        assert_eq!(drafts.len(), 1);
        assert_eq!(
            (drafts[0].thread_id, drafts[0].message_count),
            (message.thread_id, 2)
        );
        assert_eq!(mac.rows(LabelRole::Inbox).len(), 1);
        let listed = mac
            .store()
            .listed_message(mac.view(LabelRole::Drafts), message.thread_id);
        assert_eq!(listed.unwrap(), Some(draft));
        assert_eq!(mac.store().thread(mac.mailbox, draft).unwrap(), []);
    };
    check(&mac);
    // What is done to it meanwhile shows there too.
    let starring = mac
        .engine
        .set_flag(mac.mailbox, vec![draft], Flag::Starred, true, None);
    starring.await.unwrap();
    assert!(mac.rows(LabelRole::Drafts)[0].starred);
    mac.go_online().await;
    mac.settle().await;
    check(&mac);

    // As it waits to be sent, and once it has been.
    mac.engine.send_draft(mac.mailbox, id).await.unwrap();
    assert!(mac.rows(LabelRole::Inbox)[0].is_sending);
    mac.settle().await;
    let sent = mac.rows(LabelRole::Sent);
    assert_eq!((sent.len(), sent[0].thread_id), (1, message.thread_id));
    assert_eq!(mac.rows(LabelRole::Drafts).len(), 0);
}

#[tokio::test(start_paused = true)]
async fn one_that_the_server_puts_in_no_thread_shows_in_its_own() {
    for (role, subject) in [(LabelRole::Junk, "Re: Lunch"), (LabelRole::Inbox, "Dinner")] {
        let (server, mailbox) = server();
        let message = server.deliver_parsed(mailbox, &original(), role);
        let mac = Mac::on(&server, mailbox).await;
        let id = Uuid::now_v7();
        let begun = mac.reply(id, message.id, ReplyTo::Sender).await;
        mac.go_offline().await;
        let subject = subject.to_owned();
        mac.put(
            id,
            DraftContent {
                subject,
                ..with_text(&begun, "Yes.")
            },
        )
        .await;
        mac.save(id).await;
        let draft = mac.message(id);
        assert_eq!(mac.thread_of(draft), draft);
        assert_eq!(mac.rows(LabelRole::Drafts)[0].thread_id, draft);
    }
}

#[tokio::test(start_paused = true)]
async fn it_shows_alone_once_what_it_answers_has_gone() {
    let (mac, message) = with_original().await;
    let id = Uuid::now_v7();
    let begun = mac.reply(id, message.id, ReplyTo::Sender).await;
    mac.server.fail_always(is_put, Duration::ZERO, None);
    mac.put(id, with_text(&begun, "Yes.")).await;
    mac.save(id).await;
    let draft = mac.message(id);
    assert_eq!(mac.thread_of(draft), message.thread_id);
    mac.server.delete(mac.mailbox, message.id);
    mac.engine.sync_now();
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(mac.rows(LabelRole::Inbox).len(), 0);
    assert_eq!(mac.thread_of(draft), draft);
    assert_eq!(mac.rows(LabelRole::Drafts)[0].thread_id, draft);
    assert_eq!(mac.rows(LabelRole::Drafts)[0].message_count, 1);
}

#[tokio::test(start_paused = true)]
async fn it_opens_again_here_and_on_another_mac_and_names_what_it_answers() {
    let (mut mac, message) = with_original().await;
    let id = Uuid::now_v7();
    let begun = mac.reply(id, message.id, ReplyTo::Sender).await;
    mac.put(id, with_text(&begun, "Yes.")).await;
    mac.save(id).await;
    mac.settle().await;
    mac.killed().await;
    mac.idle_after(|| mac.engine.start()).await;
    let draft = mac.message(id);
    let opened = mac.open(draft).await;
    assert_eq!((opened.id, &opened.quote), (id, &begun.quote));
    assert_eq!(opened.content, with_text(&begun, "Yes."));

    let other = Mac::on(&mac.server, mac.mailbox).await;
    let theirs = other.open(draft).await;
    assert_eq!(theirs.content, opened.content);
    let (quote, own) = (theirs.quote.unwrap(), begun.quote.unwrap());
    assert_eq!(quote.attribution, own.attribution);
    let html = own.html.replace(&id.to_string(), &theirs.id.to_string());
    assert_eq!(quote.html, html);
    let part = other
        .engine
        .part(other.mailbox, theirs.id, "1".into())
        .await;
    assert_eq!(part.unwrap().bytes, LOGO);

    other
        .put(theirs.id, with_text(&opened, "Yes, at noon."))
        .await;
    other.save(theirs.id).await;
    other.settle().await;
    let [raw] = &other.raws()[..] else {
        panic!("one draft");
    };
    assert_quotes(raw.as_bytes());
    other
        .engine
        .send_draft(other.mailbox, theirs.id)
        .await
        .unwrap();
    other.settle().await;
    assert_eq!(other.answers(), [Some(message.id)]);
    mac.settle().await;
    assert!(mac.shown(message.id).flags.contains(&Flag::Answered));
}

#[tokio::test(start_paused = true)]
async fn sending_it_with_nothing_typed_sends_the_quote() {
    let (mac, message) = with_original().await;
    let id = Uuid::now_v7();
    mac.reply(id, message.id, ReplyTo::Sender).await;
    mac.engine.send_draft(mac.mailbox, id).await.unwrap();
    mac.settle().await;
    assert_eq!(mac.answers(), [Some(message.id)]);
    let mut sent = Vec::new();
    mac.server
        .edit(mac.mailbox, |held| sent = held.done.delivered.clone());
    assert_quotes(&mac.server.raw(&sent[0]));
}

#[tokio::test(start_paused = true)]
async fn one_that_answers_nothing_here_still_goes() {
    let (mac, message) = with_original().await;
    let id = Uuid::now_v7();
    let begun = mac.reply(id, message.id, ReplyTo::Sender).await;
    mac.put(id, with_text(&begun, "Yes.")).await;
    mac.save(id).await;
    mac.settle().await;
    let draft = mac.message(id);
    mac.server.delete(mac.mailbox, message.id);
    let other = Mac::on(&mac.server, mac.mailbox).await;
    let theirs = other.open(draft).await.id;
    other
        .engine
        .send_draft(other.mailbox, theirs)
        .await
        .unwrap();
    other.settle().await;
    assert_eq!(other.answers(), [None]);
}

/// Another Mac opens a reply and sends it, with a second Message here that has the `Message-ID` of
/// the original. Returns the original, that one, and what the `send` named.
async fn answered_among_two(same_thread: bool, moved: bool) -> (Message, Message, Option<Uuid>) {
    let (mac, message) = with_original().await;
    let other = mac
        .server
        .deliver_parsed(mac.mailbox, &original(), LabelRole::Archive);
    // Neither how old it is nor how new says which of them is meant.
    let long_ago = "2020-01-01T00:00:00Z".to_owned();
    mac.server
        .change(mac.mailbox, other.id, |m| m.received_at = long_ago);
    if same_thread {
        let thread_id = message.thread_id;
        mac.server
            .change(mac.mailbox, other.id, |m| m.thread_id = thread_id);
    }
    mac.settle().await;
    let id = Uuid::now_v7();
    let begun = mac.reply(id, message.id, ReplyTo::Sender).await;
    mac.put(id, with_text(&begun, "Yes.")).await;
    mac.save(id).await;
    mac.settle().await;
    let draft = mac.message(id);
    let thread_id = if moved {
        Uuid::now_v7()
    } else {
        message.thread_id
    };
    mac.server
        .change(mac.mailbox, draft, |m| m.thread_id = thread_id);
    let phone = Mac::on(&mac.server, mac.mailbox).await;
    let theirs = phone.open(draft).await.id;
    phone
        .engine
        .send_draft(phone.mailbox, theirs)
        .await
        .unwrap();
    phone.settle().await;
    let answers = phone.answers();
    assert_eq!(answers.len(), 1);
    (message, other, answers[0])
}

#[tokio::test(start_paused = true)]
async fn of_two_with_its_message_id_another_mac_names_the_one_in_its_thread() {
    let (message, _, answers) = answered_among_two(false, false).await;
    assert_eq!(answers, Some(message.id));
}

#[tokio::test(start_paused = true)]
async fn another_mac_that_cant_tell_which_it_answers_names_none() {
    // Both are in its Thread, or neither is.
    for (same_thread, moved) in [(true, false), (false, true)] {
        let (.., answers) = answered_among_two(same_thread, moved).await;
        assert_eq!(answers, None, "{same_thread} {moved}");
    }
}

/// It knows still once it has opened what another Mac made of the reply.
#[tokio::test(start_paused = true)]
async fn the_mac_that_began_it_knows_after_another_has_changed_it() {
    let (mac, message) = with_original().await;
    let role = LabelRole::Archive;
    let other = mac.server.deliver_parsed(mac.mailbox, &original(), role);
    let thread_id = message.thread_id;
    mac.server
        .change(mac.mailbox, other.id, |m| m.thread_id = thread_id);
    mac.settle().await;
    let id = Uuid::now_v7();
    let begun = mac.reply(id, message.id, ReplyTo::Sender).await;
    mac.put(id, with_text(&begun, "Yes.")).await;
    mac.save(id).await;
    mac.settle().await;
    let draft = mac.message(id);
    let phone = Mac::on(&mac.server, mac.mailbox).await;
    let theirs = phone.open(draft).await;
    phone
        .put(theirs.id, with_text(&begun, "Yes, at noon."))
        .await;
    phone.save(theirs.id).await;
    phone.settle().await;
    mac.settle().await;

    let opened = mac.open(draft).await;
    assert_eq!(opened.content.text, "Yes, at noon.");
    assert_ne!(opened.id, id);
    mac.engine.send_draft(mac.mailbox, opened.id).await.unwrap();
    mac.settle().await;
    assert_eq!(mac.answers(), [Some(message.id)]);
}

/// Each draft under Drafts is in one Thread, where all that lists it finds it.
fn assert_listed_once(mac: &Mac, draft: Uuid, thread: Uuid, subject: &str) {
    let rows = mac.rows(LabelRole::Drafts);
    let threads: Vec<Uuid> = rows.iter().map(|row| row.thread_id).collect();
    assert_eq!(threads, [thread]);
    let shown = mac.store().thread(mac.mailbox, thread).unwrap();
    let shown: Vec<&str> = shown
        .iter()
        .filter(|m| m.id == draft)
        .map(|m| &*m.subject)
        .collect();
    assert_eq!(shown, [subject]);
    assert_eq!(mac.thread_of(draft), thread);
    let listed = mac
        .store()
        .listed_message(mac.view(LabelRole::Drafts), thread);
    assert_eq!(listed.unwrap(), Some(draft));
}

fn about(begun: &OpenDraft, subject: &str) -> DraftContent {
    DraftContent {
        subject: subject.into(),
        ..with_text(begun, subject)
    }
}

/// The first save is what the server makes the draft from. One that hasn't been tried is
/// replaced, and one that has is what counts, whatever comes after.
#[tokio::test(start_paused = true)]
async fn a_reply_whose_subject_changes_shows_in_the_thread_the_server_gives_it() {
    for is_tried in [false, true] {
        for (first, second) in [("Re: Lunch", "Dinner"), ("Dinner", "Re: Lunch")] {
            let (mac, message) = with_original().await;
            let id = Uuid::now_v7();
            let begun = mac.reply(id, message.id, ReplyTo::Sender).await;
            if is_tried {
                // It is on its way, and no answer comes.
                mac.server.fail_always(support::saves, Duration::ZERO, None);
            } else {
                mac.engine.stop().await;
            }
            mac.put(id, about(&begun, first)).await;
            mac.save(id).await;
            tokio::time::sleep(Duration::from_secs(2)).await;
            let draft = mac.message(id);
            let thread_of = |subject| match subject {
                "Dinner" => draft,
                _ => message.thread_id,
            };
            assert_listed_once(&mac, draft, thread_of(first), first);
            mac.put(id, about(&begun, second)).await;
            mac.save(id).await;
            let given = thread_of(if is_tried { first } else { second });
            assert_listed_once(&mac, draft, given, second);
            // As it waits to be sent too.
            mac.engine.send_draft(mac.mailbox, id).await.unwrap();
            assert_listed_once(&mac, draft, given, second);
            let sending = mac
                .store()
                .rows(mac.view(LabelRole::Drafts), 0, 10)
                .unwrap();
            assert!(sending[0].is_sending);
            mac.server.recover();
            mac.engine.start();
            mac.engine.network_changed();
            mac.settle().await;
            assert_eq!(mac.thread_of(draft), given, "{is_tried} {first}");
        }
    }
}

/// With no `Message-ID` to name, the server can't tell that it is a reply.
#[tokio::test(start_paused = true)]
async fn a_reply_to_a_message_with_no_id_has_a_thread_of_its_own() {
    let (server, mailbox) = server();
    let raw = String::from_utf8(original()).unwrap();
    let raw = raw.replace("Message-ID: <lunch@example.org>\r\n", "");
    let message = server.deliver_parsed(mailbox, raw.as_bytes(), LabelRole::Inbox);
    let mac = Mac::on(&server, mailbox).await;
    let id = Uuid::now_v7();
    let begun = mac.reply(id, message.id, ReplyTo::Sender).await;
    mac.put(id, with_text(&begun, "Yes.")).await;
    mac.go_offline().await;
    mac.save(id).await;
    let draft = mac.message(id);
    assert_listed_once(&mac, draft, draft, "Re: Lunch");
    mac.go_online().await;
    mac.settle().await;
    assert_listed_once(&mac, draft, draft, "Re: Lunch");
    mac.engine.send_draft(mac.mailbox, id).await.unwrap();
    mac.settle().await;
    assert_eq!(mac.answers(), [Some(message.id)]);
}

/// As a restore that finds it again does.
#[tokio::test(start_paused = true)]
async fn it_is_in_one_thread_once_what_it_answers_has_come_back() {
    let (mac, message) = with_original().await;
    let id = Uuid::now_v7();
    let begun = mac.reply(id, message.id, ReplyTo::Sender).await;
    mac.server.fail_always(is_put, Duration::ZERO, None);
    mac.put(id, with_text(&begun, "Yes.")).await;
    mac.save(id).await;
    let draft = mac.message(id);
    let backup = mac.backup();
    let sync = async || {
        mac.engine.sync_now();
        tokio::time::sleep(Duration::from_secs(2)).await;
    };
    mac.server.delete(mac.mailbox, message.id);
    sync().await;
    assert_listed_once(&mac, draft, draft, "Re: Lunch");
    mac.restore_server(backup);
    mac.engine.refresh_mailboxes();
    sync().await;
    assert_listed_once(&mac, draft, message.thread_id, "Re: Lunch");
}

/// The one that began it knows, whatever else has that `Message-ID`, and names no other even if
/// that has gone.
#[tokio::test(start_paused = true)]
async fn the_mac_that_began_it_names_the_very_message() {
    for is_gone in [false, true] {
        let (mac, message) = with_original().await;
        let role = LabelRole::Archive;
        let other = mac.server.deliver_parsed(mac.mailbox, &original(), role);
        let thread_id = message.thread_id;
        mac.server
            .change(mac.mailbox, other.id, |m| m.thread_id = thread_id);
        mac.settle().await;
        let id = Uuid::now_v7();
        mac.reply(id, message.id, ReplyTo::Sender).await;
        if is_gone {
            mac.server.delete(mac.mailbox, message.id);
            mac.settle().await;
        }
        mac.engine.send_draft(mac.mailbox, id).await.unwrap();
        mac.settle().await;
        assert_eq!(mac.answers(), [Some(message.id)]);
        assert!(!mac.shown(other.id).flags.contains(&Flag::Answered));
    }
}

/// It is told as the reply begins, and whenever it is opened again here.
#[tokio::test(start_paused = true)]
async fn a_quote_that_left_something_out_for_its_size_says_so() {
    for (size, is_shortened) in [(1_000, false), (28_000_000, true)] {
        let (server, mailbox) = server();
        let raw = String::from_utf8(original()).unwrap();
        let raw = raw.replace("YSBsb2dv", &"QUJD".repeat(size / 4));
        let message = server.deliver_parsed(mailbox, raw.as_bytes(), LabelRole::Inbox);
        let mut mac = Mac::on(&server, mailbox).await;
        let id = Uuid::now_v7();
        let begun = mac.reply(id, message.id, ReplyTo::Sender).await;
        let says = |draft: &OpenDraft| draft.quote.as_ref().unwrap().is_shortened;
        assert_eq!(says(&begun), is_shortened);
        mac.put(id, with_text(&begun, "Yes.")).await;
        mac.save(id).await;
        mac.settle().await;
        let draft = mac.message(id);
        assert_eq!(says(&mac.open(draft).await), is_shortened);
        mac.killed().await;
        mac.idle_after(|| mac.engine.start()).await;
        assert_eq!(says(&mac.open(draft).await), is_shortened);
        // What is typed once it waits to be sent is a draft of its own, and the one sent keeps it.
        mac.go_offline().await;
        mac.engine.send_draft(mailbox, id).await.unwrap();
        mac.put(id, with_text(&begun, "And bring Ada.")).await;
        mac.save(id).await;
        assert_eq!(says(&mac.open(mac.message(id)).await), is_shortened);
        mac.server.reject_next("some-later-reason");
        // Nothing in the message says so, so another Mac can't know.
        mac.go_online().await;
        mac.settle().await;
        // The one that was being sent is refused, and is as it was.
        let dropped = mac.store().dropped_actions().unwrap();
        let refused = dropped.iter().find_map(|dropped| dropped.draft.as_ref());
        assert_eq!(refused.unwrap().content.text, "Yes.");
        assert_eq!(says(refused.unwrap()), is_shortened);
        let other = Mac::on(&server, mailbox).await;
        assert!(!says(&other.open(mac.message(id)).await));
    }
}

#[tokio::test(start_paused = true)]
async fn two_macs_that_edit_one_reply_keep_both_with_their_quotes() {
    let (mac, message) = with_original().await;
    let id = Uuid::now_v7();
    let begun = mac.reply(id, message.id, ReplyTo::Sender).await;
    mac.put(id, with_text(&begun, "Yes.")).await;
    mac.save(id).await;
    mac.settle().await;
    let other = Mac::on(&mac.server, mac.mailbox).await;
    let theirs = other.open(mac.message(id)).await;
    mac.put(id, with_text(&begun, "Mine")).await;
    other.put(theirs.id, with_text(&begun, "Theirs")).await;
    mac.save(id).await;
    mac.settle().await;
    other.save(theirs.id).await;
    other.settle().await;
    let raws = mac.raws();
    let mut texts = Vec::new();
    for raw in &raws {
        assert_quotes(raw.as_bytes());
        texts.push(read_draft_and_files(raw.as_bytes()).unwrap().0.text);
    }
    texts.sort();
    assert_eq!(texts, ["Mine", "Theirs"]);
    // The copy goes on as a message of its own, and answers the same.
    other
        .put(theirs.id, with_text(&begun, "Theirs again"))
        .await;
    other
        .engine
        .send_draft(other.mailbox, theirs.id)
        .await
        .unwrap();
    mac.engine.send_draft(mac.mailbox, id).await.unwrap();
    other.settle().await;
    mac.settle().await;
    assert_eq!(mac.answers(), [Some(message.id); 2]);
    let mut sent = Vec::new();
    mac.server
        .edit(mac.mailbox, |held| sent = held.done.delivered.clone());
    let headers = sent.iter().map(|raw| {
        let raw = mac.server.raw(raw);
        assert_quotes(&raw);
        read_draft_and_files(&raw).unwrap().0.message_id
    });
    let headers: std::collections::HashSet<String> = headers.collect();
    assert_eq!(headers.len(), 2);
}

#[tokio::test(start_paused = true)]
async fn what_is_typed_after_it_was_sent_or_let_go_is_a_reply_too() {
    let (mac, message) = with_original().await;
    let id = Uuid::now_v7();
    let begun = mac.reply(id, message.id, ReplyTo::Sender).await;
    mac.put(id, with_text(&begun, "Yes.")).await;
    mac.go_offline().await;
    mac.engine.send_draft(mac.mailbox, id).await.unwrap();
    // As it waits.
    mac.put(id, with_text(&begun, "And bring Ada.")).await;
    mac.save(id).await;
    mac.go_online().await;
    mac.settle().await;
    assert_eq!(mac.raws().len(), 1);
    assert_quotes(mac.raws()[0].as_bytes());
    // Once it has gone.
    mac.engine.send_draft(mac.mailbox, id).await.unwrap();
    mac.settle().await;
    mac.put(id, with_text(&begun, "And cake.")).await;
    mac.save(id).await;
    mac.settle().await;
    assert_quotes(mac.raws()[0].as_bytes());
    // Once it was emptied, or discarded.
    mac.engine
        .delete_emptied_draft(mac.mailbox, id)
        .await
        .unwrap();
    mac.put(id, with_text(&begun, "Still here.")).await;
    mac.engine.discard_draft(mac.mailbox, id).await.unwrap();
    mac.put(id, with_text(&begun, "Still here.")).await;
    mac.save(id).await;
    mac.settle().await;
    assert_eq!(mac.raws().len(), 1);
    assert_quotes(mac.raws()[0].as_bytes());
    assert_eq!(mac.answers(), [Some(message.id); 2]);
}

#[tokio::test(start_paused = true)]
async fn a_restore_that_lost_it_brings_it_back_whole() {
    let (mac, message) = with_original().await;
    let before = mac.backup();
    let id = Uuid::now_v7();
    let begun = mac.reply(id, message.id, ReplyTo::Sender).await;
    mac.put(id, with_text(&begun, "Yes.")).await;
    mac.save(id).await;
    mac.settle().await;
    mac.restored_with(before).await;
    mac.settle().await;
    assert_quotes(mac.raws()[0].as_bytes());
    assert_eq!(mac.place(id), (DraftPlace::Server, true));
}

#[tokio::test(start_paused = true)]
async fn what_cant_be_replied_to_is_refused() {
    let (mac, message) = with_original().await;
    let begin = async |mac: &Mac, message: Uuid| {
        let id = Uuid::now_v7();
        let begun = mac
            .engine
            .begin_reply(mac.mailbox, id, message, ReplyTo::Sender, 0);
        begun.await.map(|_| ()).unwrap_err()
    };
    assert_eq!(begin(&mac, Uuid::now_v7()).await, EngineError::NotFound);
    let draft = Uuid::now_v7();
    mac.write_and_save(draft, "a draft").await;
    assert_eq!(begin(&mac, mac.message(draft)).await, EngineError::NotFound);
    // One that waits to be sent.
    mac.go_offline().await;
    let waiting = Uuid::now_v7();
    mac.reply(waiting, message.id, ReplyTo::Sender).await;
    mac.engine.send_draft(mac.mailbox, waiting).await.unwrap();
    assert_eq!(
        begin(&mac, mac.message(waiting)).await,
        EngineError::NotFound
    );
    mac.label(message.id, LabelRole::Trash).await;
    assert_eq!(begin(&mac, message.id).await, EngineError::NotFound);
    let everyone = mac.store().can_reply_to_everyone(mac.mailbox, message.id);
    assert!(!everyone.unwrap());
}

#[tokio::test(start_paused = true)]
async fn an_original_that_isnt_here_cant_be_answered_offline() {
    let (server, mailbox) = server();
    let mac = Mac::on(&server, mailbox).await;
    // Older than what is downloaded unasked.
    let message = server.deliver_parsed(mailbox, &original(), LabelRole::Inbox);
    let long_ago = "2020-01-01T00:00:00Z".to_owned();
    server.change(mailbox, message.id, |m| m.received_at = long_ago);
    mac.idle_after(|| mac.engine.sync_now()).await;
    mac.go_offline().await;
    let id = Uuid::now_v7();
    let begun = mac
        .engine
        .begin_reply(mailbox, id, message.id, ReplyTo::Sender, 0);
    assert_eq!(begun.await.map(|_| ()), Err(EngineError::Offline));
    mac.go_online().await;
    mac.reply(id, message.id, ReplyTo::Sender).await;
}

#[tokio::test(start_paused = true)]
async fn reply_all_leaves_out_every_address_of_the_mailbox() {
    let (server, mailbox) = server();
    server.edit(mailbox, |held| {
        held.summary.primary_address = Some("joel@example.com".into());
        held.summary.addresses = vec!["joel@example.com".into(), "shop@example.com".into()];
    });
    let raw = String::from_utf8(original()).unwrap();
    let more = "To: Joel <JOEL@example.com>, Ada <ada@example.org>, Shop@Example.com\r\n\
                Cc: ada@example.org, joel+news@example.com, bob@example.org\r\n\
                Bcc: secret@example.org\r\n";
    let to_many = raw.replace("To: joel@example.com\r\n", more);
    let to_many = server.deliver_parsed(mailbox, to_many.as_bytes(), LabelRole::Inbox);
    let to_us = server.deliver_parsed(mailbox, raw.as_bytes(), LabelRole::Inbox);
    let mac = Mac::on(&server, mailbox).await;
    let can = |message: &Message| {
        let store = mac.store();
        store.can_reply_to_everyone(mailbox, message.id).unwrap()
    };
    assert!(can(&to_many) && !can(&to_us));
    let begun = mac
        .reply(Uuid::now_v7(), to_many.id, ReplyTo::Everyone)
        .await;
    assert_eq!(
        begun.content.to,
        "Grace Hopper <grace@example.org>, Ada <ada@example.org>"
    );
    assert_eq!(begun.content.cc, "bob@example.org");
    assert_eq!(begun.content.bcc, "");
    assert!(!begun.quote.unwrap().html.contains("secret"));
}

/// What the server lists as an attachment, but the HTML shows, is fetched before it is quoted.
#[tokio::test(start_paused = true)]
async fn a_picture_left_out_of_a_large_message_is_fetched() {
    let (server, mailbox) = server();
    let large = "QUJD".repeat(500_000);
    let raw = String::from_utf8(original()).unwrap();
    let raw = raw.replace("YSBsb2dv", &large);
    let message = server.deliver_parsed(mailbox, raw.as_bytes(), LabelRole::Inbox);
    let span =
        &posthouse_mime::parse(raw.replace("cid:logo", "cid:x").as_bytes()).attachment_spans[0];
    let without = [&raw[..span.start as usize], &raw[span.end as usize..]].concat();
    server.serve_shown(&message.raw, without.as_bytes());
    server.change(mailbox, message.id, |m| {
        m.attachments =
            posthouse_mime::parse(raw.replace("cid:logo", "cid:x").as_bytes()).attachments;
    });
    let mac = Mac::on(&server, mailbox).await;
    let id = Uuid::now_v7();
    mac.reply(id, message.id, ReplyTo::Sender).await;
    let part = mac.engine.part(mailbox, id, "1".into()).await.unwrap();
    assert_eq!(part.bytes.len(), 1_500_000);
}

#[tokio::test(start_paused = true)]
async fn a_draft_that_answers_but_quotes_nothing_keeps_what_it_answers() {
    let (mac, message) = with_original().await;
    let raw = build_draft(&posthouse_mime::Draft {
        from: "joel@example.com".into(),
        to: "grace@example.org".into(),
        text: "Yes.".into(),
        message_id: "elsewhere@example.com".into(),
        in_reply_to: "lunch@example.org".into(),
        ..posthouse_mime::Draft::default()
    });
    let draft = Uuid::now_v7();
    mac.write_and_save(draft, "to be replaced").await;
    let held = mac.message(draft);
    mac.server.save_elsewhere(mac.mailbox, held, &raw);
    mac.settle().await;
    let opened = mac.open(held).await;
    assert_eq!(opened.quote, None);
    mac.put(opened.id, with_text(&opened, "Yes!")).await;
    mac.engine.send_draft(mac.mailbox, opened.id).await.unwrap();
    mac.settle().await;
    assert_eq!(mac.answers(), [Some(message.id)]);
}
