//! Drafts: what is typed is kept here at once, saved to the server after, and never lost
//! (docs/engine.md, "Drafts").

mod support;

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use posthouse_engine::engine::{EngineError, SignedOutReason, SyncStatus};
use posthouse_engine::store::{
    DraftContent, DraftPlace, DraftState, DropReason, FlagDone, GivenUp, LabelChange, LabelsDone,
    Position, ReplyTo, SendRefusal, Unwanted, View,
};
use posthouse_engine::sync::transport::{Method, Request, TransportError};
use posthouse_mime::{Draft, build_draft, read_draft};
use posthouse_protocol::{
    Action, ActionOutcome, Change, Flag, Label, LabelRole, Message, SavedBecause,
};
use support::mac::{
    ANSWER, FORWARD, Mac, check_listed, elsewhere, is_put, original, original_with_file, read,
    read_with_files, server, typed,
};
use support::{Backup, FakeMailbox, FakeServer, Past, problem, saves, to};
use uuid::Uuid;

#[tokio::test(start_paused = true)]
async fn what_was_typed_outlives_the_app_being_killed_and_reaches_the_server() {
    let mut mac = Mac::new().await;
    let draft = Uuid::now_v7();
    mac.write(draft, "half a thought").await;
    assert_eq!(mac.on_server(), [""; 0], "not before it is saved");
    assert_eq!(mac.unsent(), 1);

    mac.killed().await;
    mac.idle_after(|| mac.engine.start()).await;

    assert_eq!(mac.on_server(), ["half a thought"]);
    assert_eq!(mac.listed(LabelRole::Drafts), ["About half a thought"]);
    assert_eq!(mac.unsent(), 0);
}

#[tokio::test(start_paused = true)]
async fn the_outbox_holds_only_the_last_save_of_each_draft() {
    let mac = Mac::new().await;
    mac.go_offline().await;
    let (one, two) = (Uuid::now_v7(), Uuid::now_v7());
    for text in ["o", "on", "one"] {
        mac.write(one, text).await;
        mac.save(one).await;
        mac.write(two, &format!("{text} two")).await;
        mac.save(two).await;
    }
    mac.save(one).await;
    assert_eq!(mac.unsent(), 2);
    assert_eq!(
        mac.listed(LabelRole::Drafts),
        ["About one", "About one two"]
    );

    mac.go_online().await;

    assert_eq!(mac.on_server(), ["one", "one two"]);
    assert_eq!(mac.saves().len(), 2);
    assert_eq!(mac.uploads(Method::Put), 2);
}

/// Nor is a conflict made, whatever the server has done with the first.
#[tokio::test(start_paused = true)]
async fn a_save_on_its_way_is_never_replaced() {
    let mac = Mac::new().await;
    let draft = Uuid::now_v7();
    let (arrived, release) = mac.server.gate(to("/actions"));
    mac.write(draft, "first").await;
    mac.save(draft).await;
    arrived.await.unwrap();
    // Two more while it is on its way: the last takes the place of the one between.
    for text in ["second", "third"] {
        mac.write(draft, text).await;
        mac.save(draft).await;
    }
    assert_eq!(mac.unsent(), 2);
    mac.idle_after(|| release.send(()).unwrap()).await;

    let saves = mac.saves();
    assert_eq!(saves.len(), 2);
    assert_eq!(saves[1].1.as_ref(), Some(&saves[0].2), "from the first");
    assert_eq!(mac.on_server(), ["third"]);
    assert_eq!(mac.message(draft), saves[0].0);
}

/// The answer to a save was lost, so nobody here knows whether the server has it.
#[tokio::test(start_paused = true)]
async fn a_save_whose_answer_was_lost_is_not_replaced_either() {
    let mut mac = Mac::new().await;
    let draft = Uuid::now_v7();
    mac.server.lose_next_results();
    mac.write(draft, "first").await;
    let failed = mac.recorder.count(false);
    mac.save(draft).await;
    let recorder = &mac.recorder;
    recorder.until(|| recorder.count(false) > failed).await;
    mac.write(draft, "second").await;
    mac.save(draft).await;
    assert_eq!(mac.unsent(), 2);

    mac.killed().await;
    mac.idle_after(|| mac.engine.start()).await;

    assert_eq!(mac.on_server(), ["second"]);
    assert_eq!(mac.saves().len(), 2);
}

#[tokio::test(start_paused = true)]
async fn an_upload_the_server_holds_is_skipped_and_one_it_lost_is_sent_again() {
    let mac = Mac::new().await;
    let draft = Uuid::now_v7();
    mac.server
        .fail_next(to("/actions"), Ok(problem(503, "unavailable", Some(1))));
    mac.write_and_save(draft, "first").await;
    let asked = (mac.uploads(Method::Head), mac.uploads(Method::Put));
    assert_eq!(asked, (2, 1));

    // Gone between the upload and the Action.
    mac.server.reject_next("raw-not-uploaded");
    mac.write_and_save(draft, "second").await;
    let acted = mac.server.acted(mac.mailbox);
    let [_, refused, again] = &acted[..] else {
        panic!("{acted:?}");
    };
    assert_ne!(refused.id, again.id);
    assert_eq!(refused.change, again.change);
    assert_eq!(mac.on_server(), ["second"]);
    assert_eq!(*mac.recorder.dropped.lock().unwrap(), 0);
    assert_eq!(mac.uploads(Method::Put), 3, "the lost one twice");
}

#[tokio::test(start_paused = true)]
async fn after_a_conflict_later_saves_go_to_the_copy_the_server_kept() {
    let mac = Mac::new().await;
    let draft = Uuid::now_v7();
    mac.write_and_save(draft, "start").await;
    let original = mac.message(draft);
    mac.save_elsewhere(original, "theirs");

    mac.write_and_save(draft, "mine").await;

    let copy = mac.message(draft);
    assert_ne!(copy, original);
    assert_eq!(mac.on_server(), ["mine", "theirs"]);
    let both = ["About mine", "About theirs"];
    assert_eq!(mac.listed(LabelRole::Drafts), both);
    mac.write_and_save(draft, "mine, longer").await;
    assert_eq!(mac.on_server(), ["mine, longer", "theirs"]);
    // Opening the other one opens the other's text, in a draft of its own.
    let theirs = mac.engine.open_draft(mac.mailbox, original).await.unwrap();
    assert_eq!(theirs.content.text, "theirs");
    assert_ne!(theirs.id, draft);
    let mine = mac.engine.open_draft(mac.mailbox, copy).await.unwrap();
    assert_eq!(mine.id, draft);
    // The two are different messages, should both be sent.
    let headers = mac.headers();
    assert_ne!(headers[0], headers[1]);
}

/// Everything done to the draft while the save was on its way is for the copy it became.
#[tokio::test(start_paused = true)]
async fn what_waits_behind_a_conflict_follows_the_copy() {
    let mac = Mac::new().await;
    let draft = Uuid::now_v7();
    mac.write_and_save(draft, "start").await;
    let original = mac.message(draft);
    mac.go_offline().await;
    mac.save_elsewhere(original, "theirs");
    mac.write(draft, "mine").await;
    mac.save(draft).await;
    let ids = vec![original];
    let starred = mac
        .engine
        .set_flag(mac.mailbox, ids, Flag::Starred, true, None);
    starred.await.unwrap();
    mac.label(original, LabelRole::Trash).await;

    mac.go_online().await;

    let copy = mac.message(draft);
    let trash = mac.server.label(mac.mailbox, LabelRole::Trash);
    let labels = |id| mac.server.labels(mac.mailbox, id);
    assert!(labels(copy).contains(&trash));
    assert!(!labels(original).contains(&trash), "theirs isn't deleted");
    assert_eq!(
        mac.server.flags(mac.mailbox, copy),
        [Flag::Read, Flag::Starred]
    );
    assert_eq!(mac.listed(LabelRole::Drafts), ["About theirs"]);
}

/// As the app does when a draft begun in a window is emptied and closed: the empty text is saved,
/// then deleted. Another Mac has gone on with the draft, and this one hasn't heard.
#[tokio::test(start_paused = true)]
async fn a_draft_emptied_and_deleted_takes_nothing_of_another_macs() {
    for is_offline in [true, false] {
        let mac = Mac::new().await;
        let draft = Uuid::now_v7();
        mac.write_and_save(draft, "start").await;
        let original = mac.message(draft);
        if is_offline {
            mac.go_offline().await;
        }
        mac.save_elsewhere(original, "theirs");
        let nothing = DraftContent::default();
        let written = mac.engine.write_draft(mac.mailbox, draft, nothing);
        written.await.unwrap();
        let moved = mac
            .engine
            .trash_draft(mac.mailbox, draft, None)
            .await
            .unwrap();
        assert_eq!(moved.changes.len(), 1);
        let discarded = mac.engine.discard_draft(mac.mailbox, draft);
        discarded.await.unwrap();

        if is_offline {
            mac.go_online().await;
        } else {
            mac.idle_after(|| mac.engine.sync_now()).await;
        }
        tokio::time::sleep(Duration::from_secs(5)).await;

        let trash = mac.server.label(mac.mailbox, LabelRole::Trash);
        assert!(!mac.server.labels(mac.mailbox, original).contains(&trash));
        assert_eq!(mac.on_server(), ["", "theirs"]);
        assert_eq!(mac.listed(LabelRole::Drafts), ["About theirs"]);
        assert_eq!(mac.listed(LabelRole::Trash), [""]);
    }
}

/// The server has said that it kept the draft as another Message by the time that it is deleted.
#[tokio::test(start_paused = true)]
async fn a_draft_is_deleted_as_what_it_has_become() {
    let mac = Mac::new().await;
    let draft = Uuid::now_v7();
    mac.write_and_save(draft, "start").await;
    let original = mac.message(draft);
    mac.save_elsewhere(original, "theirs");
    mac.write_and_save(draft, "mine").await;
    let copy = mac.message(draft);
    assert_ne!(copy, original);
    mac.write(draft, "mine, longer").await;

    let moved = mac
        .engine
        .trash_draft(mac.mailbox, draft, None)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_secs(5)).await;

    assert_eq!(moved.changes[0].message_ids, [copy]);
    assert_eq!(mac.on_server(), ["mine, longer", "theirs"]);
    assert_eq!(mac.listed(LabelRole::Drafts), ["About theirs"]);
    assert_eq!(mac.listed(LabelRole::Trash), ["About mine, longer"]);
    // It is there already, so nothing is done.
    let again = mac
        .engine
        .trash_draft(mac.mailbox, draft, None)
        .await
        .unwrap();
    assert_eq!(again, LabelsDone::default());
}

#[tokio::test(start_paused = true)]
async fn deleting_a_draft_is_not_undone_by_a_save_on_its_way() {
    let mac = Mac::new().await;
    let draft = Uuid::now_v7();
    let (arrived, release) = mac.server.gate(to("/actions"));
    mac.write(draft, "first").await;
    mac.save(draft).await;
    arrived.await.unwrap();
    mac.write(draft, "second").await;
    mac.save(draft).await;
    mac.label(mac.message(draft), LabelRole::Trash).await;
    let gone = || {
        assert_eq!(mac.listed(LabelRole::Drafts), [""; 0]);
        assert_eq!(mac.listed(LabelRole::Trash), ["About second"]);
    };
    gone();

    mac.idle_after(|| release.send(()).unwrap()).await;

    gone();
    let trash = mac.server.label(mac.mailbox, LabelRole::Trash);
    let message = mac.message(draft);
    assert!(mac.server.labels(mac.mailbox, message).contains(&trash));
    assert_eq!(mac.on_server(), ["second"], "one draft, in Trash");
}

/// Archive isn't offered for one. The rest treat a draft as they do any Message, before the server
/// has heard of it and after, and it stays a draft.
#[tokio::test(start_paused = true)]
async fn a_draft_nobody_has_sent_yet_takes_flags_and_labels() {
    let mac = Mac::new().await;
    mac.go_offline().await;
    let work = mac.engine.create_label(mac.mailbox, "Work".into());
    let work = work.await.unwrap();
    let draft = Uuid::now_v7();
    mac.write(draft, "new").await;
    mac.save(draft).await;
    let message = mac.message(draft);
    let shown = mac.shown(message);
    assert_eq!(shown.flags, [Flag::Read]);
    assert_eq!(shown.snippet, "new");
    let ids = || vec![message];
    let starred = mac
        .engine
        .set_flag(mac.mailbox, ids(), Flag::Starred, true, None);
    assert_eq!(starred.await.unwrap().message_ids, [message]);
    let change = LabelChange {
        message_ids: ids(),
        add: vec![work],
        remove: vec![],
    };
    let labelled = mac.engine.change_labels(mac.mailbox, vec![change], None);
    assert_eq!(labelled.await.unwrap().changes.len(), 1);
    let check = || {
        let shown = mac.shown(message);
        assert_eq!(shown.flags, [Flag::Read, Flag::Starred]);
        let drafts = mac.server.label(mac.mailbox, LabelRole::Drafts);
        assert_eq!(shown.labels, [drafts, work]);
        let row = mac.rows(LabelRole::Drafts).remove(0);
        assert!(row.starred && !row.unread);
        let listed = mac
            .store()
            .listed_message(mac.view(LabelRole::Drafts), row.thread_id);
        assert_eq!(listed.unwrap(), Some(message));
    };
    check();
    let thread = mac.shown(message).thread_id;

    mac.go_online().await;

    check();
    assert_eq!(mac.shown(message).thread_id, thread, "the same Thread");
    assert!(mac.server.labels(mac.mailbox, message).contains(&work));
    // Saving again keeps them.
    mac.write_and_save(draft, "newer").await;
    check();
    assert_eq!(mac.saves().len(), 2, "and no conflict");
}

#[tokio::test(start_paused = true)]
async fn a_restore_that_loses_a_draft_brings_it_back() {
    let mac = Mac::new().await;
    let (kept, waiting) = (Uuid::now_v7(), Uuid::now_v7());
    let binned = Uuid::now_v7();
    mac.write_and_save(kept, "kept").await;
    mac.write_and_save(waiting, "was saved").await;
    mac.write_and_save(binned, "binned").await;
    let idles = mac.recorder.count(true);
    mac.label(mac.message(binned), LabelRole::Trash).await;
    let recorder = &mac.recorder;
    recorder.until(|| recorder.count(true) > idles).await;
    mac.go_offline().await;
    mac.write(waiting, "typed since").await;
    mac.save(waiting).await;

    mac.server.restore();
    mac.server.edit(mac.mailbox, |mailbox| {
        mailbox.messages.clear();
        mailbox.acted.clear();
        mailbox.uploads.clear();
        mailbox.summary.version = 2;
    });
    mac.go_online().await;

    assert_eq!(mac.on_server(), ["kept", "typed since"]);
    let listed = ["About kept", "About typed since"];
    assert_eq!(mac.listed(LabelRole::Drafts), listed);
    assert_eq!(mac.unsent(), 0);
}

#[tokio::test(start_paused = true)]
async fn a_save_that_waited_over_90_days_is_sent_as_a_new_action() {
    let mac = Mac::new().await;
    let draft = Uuid::now_v7();
    mac.go_offline().await;
    mac.write(draft, "patient").await;
    mac.save(draft).await;
    let store = mac.dir.path().join("engine").join("store.sqlite");
    let store = rusqlite::Connection::open(store).unwrap();
    let queued = "SELECT action FROM outbox";
    let before: String = store.query_row(queued, [], |row| row.get(0)).unwrap();
    let before: Action = serde_json::from_str(&before).unwrap();

    mac.clock.sleep_through(Duration::from_secs(100 * 86_400));
    mac.go_online().await;

    assert_eq!(mac.on_server(), ["patient"]);
    let sent = mac.server.acted(mac.mailbox).remove(0);
    assert_ne!(sent.id, before.id);
    assert_eq!(sent.change, before.change);
    assert_eq!(*mac.recorder.dropped.lock().unwrap(), 0);
}

#[tokio::test(start_paused = true)]
async fn a_save_the_server_rejects_is_told_of_and_its_text_kept() {
    let mut mac = Mac::new().await;
    let draft = Uuid::now_v7();
    mac.server.reject_next("too-large");
    mac.write_and_save(draft, "refused").await;

    let dropped = mac.store().dropped_actions().unwrap();
    assert!(matches!(dropped[0].reason, DropReason::Rejected(_)));
    assert_eq!(dropped[0].subject.as_deref(), Some("About refused"));
    assert_eq!(mac.unsent(), 1, "still to be saved");
    mac.killed().await;
    mac.idle_after(|| mac.engine.start()).await;
    assert_eq!(mac.on_server(), ["refused"]);
}

#[tokio::test(start_paused = true)]
async fn a_draft_too_large_for_the_server_stays_here() {
    let mut mac = Mac::new().await;
    let draft = Uuid::now_v7();
    let huge = "x".repeat(25 * 1024 * 1024);
    mac.write(draft, &huge).await;
    let refused = mac.engine.save_draft(mac.mailbox, draft).await;
    assert_eq!(refused, Err(EngineError::DraftTooLarge));

    mac.killed().await;
    mac.idle_after(|| mac.engine.start()).await;

    assert_eq!(mac.unsent(), 1);
    mac.write_and_save(draft, "shorter").await;
    assert_eq!(mac.on_server(), ["shorter"]);
}

#[tokio::test(start_paused = true)]
async fn drafts_count_among_what_a_sign_in_that_ends_loses() {
    let mac = Mac::new().await;
    mac.go_offline().await;
    let (typed, saved) = (Uuid::now_v7(), Uuid::now_v7());
    mac.write(typed, "only typed").await;
    mac.write(saved, "saved").await;
    mac.save(saved).await;
    mac.write(saved, "saved and typed").await;
    assert_eq!(mac.unsent(), 2, "each once");

    mac.server.revoke();
    mac.server.set_offline(false);
    mac.engine.network_changed();
    let ended = || *mac.recorder.signed_out.lock().unwrap();
    mac.recorder.until(|| ended().is_some()).await;

    let reason = SignedOutReason::DeviceRevoked { lost: Some(2) };
    assert_eq!(ended(), Some(reason));
}

/// A Device chooses a draft's ID, so nothing may take it for the Message of that ID elsewhere.
#[tokio::test(start_paused = true)]
async fn two_mailboxes_can_hold_a_draft_with_the_same_id() {
    let (server, _) = server();
    let second = server.add_mailbox();
    server.add_drafts(second);
    let mailboxes: Vec<Uuid> = {
        let mac = Mac::on(&server, second).await;
        let store = mac.store();
        store.mailboxes().unwrap().iter().map(|m| m.id).collect()
    };
    let [first, second] = mailboxes[..] else {
        panic!("{mailboxes:?}");
    };
    let id = Uuid::now_v7();
    let raw = |text: &str| {
        let mut draft = read_draft(&elsewhere(text)).unwrap();
        draft.bcc = format!("{text}@example.org");
        build_draft(&draft)
    };
    for (mailbox, text) in [(first, "one"), (second, "two")] {
        let drafts = server.label(mailbox, LabelRole::Drafts);
        let now = std::time::SystemTime::now();
        server.deliver_raw(mailbox, &raw(text), now, &[drafts]);
        server.edit(mailbox, |mailbox| {
            let message = mailbox.messages.last_mut().unwrap();
            (message.id, message.thread_id) = (id, id);
        });
    }
    let mac = Mac::on(&server, second).await;

    let mut opened = Vec::new();
    for (mailbox, text) in [(first, "one"), (second, "two")] {
        let body = mac.engine.body(mailbox, id, false).await.unwrap();
        assert!(body.html.contains(text), "{}", body.html);
        let part = mac.engine.part(mailbox, id, "1".into()).await.unwrap();
        assert!(part.bytes.starts_with(text.as_bytes()));
        let draft = mac.engine.open_draft(mailbox, id).await.unwrap();
        assert_eq!(draft.content.text, text);
        assert_eq!(draft.content.bcc, format!("{text}@example.org"));
        opened.push(draft);
    }
    assert_ne!(opened[0].id, opened[1].id);
    for (mailbox, draft) in [(first, &opened[0]), (second, &opened[1])] {
        let found = mac.store().draft_of(mailbox, id).unwrap();
        assert_eq!(found, Some(draft.id), "each its own window");
    }

    mac.write_and_save(opened[1].id, "two, edited").await;

    let text = |mailbox| {
        let drafts = server.drafts(mailbox);
        read_draft(drafts[&id].as_bytes()).unwrap().text
    };
    assert_eq!(
        (text(first).as_str(), text(second).as_str()),
        ("one", "two, edited")
    );
    assert!(server.acted(first).is_empty());
    mac.label(id, LabelRole::Trash).await;
    let trash = server.label(first, LabelRole::Trash);
    let other = mac.store().thread(first, id).unwrap().remove(0);
    assert!(!other.labels.contains(&trash));
}

#[tokio::test(start_paused = true)]
async fn a_draft_opens_on_another_mac_with_its_bcc() {
    let mac = Mac::new().await;
    let draft = Uuid::now_v7();
    mac.write_and_save(draft, "日本語と café").await;
    let message = mac.message(draft);

    let other = Mac::on(&mac.server, mac.mailbox).await;
    let opened = other.engine.open_draft(mac.mailbox, message).await.unwrap();
    assert_eq!(opened.content, typed("日本語と café"));
    other.write_and_save(opened.id, "edited there").await;
    assert_eq!(mac.on_server(), ["edited there"]);

    // Back here, the text of the last save is what opens.
    mac.idle_after(|| mac.engine.sync_now()).await;
    let again = mac.engine.open_draft(mac.mailbox, message).await.unwrap();
    assert_eq!(again.content.text, "edited there");
}

/// The draft open here isn't written over by what comes, and what is typed next is kept beside it.
#[tokio::test(start_paused = true)]
async fn a_draft_being_written_is_not_changed_by_a_sync() {
    let mac = Mac::new().await;
    let draft = Uuid::now_v7();
    mac.write_and_save(draft, "start").await;
    let original = mac.message(draft);
    mac.write(draft, "start, and more").await;
    mac.save_elsewhere(original, "theirs");
    mac.idle_after(|| mac.engine.sync_now()).await;

    let open = mac.engine.open_draft(mac.mailbox, original).await.unwrap();
    assert_eq!((open.id, &*open.content.text), (draft, "start, and more"));
    mac.go_offline().await;
    mac.save(draft).await;
    mac.go_online().await;
    assert_eq!(mac.on_server(), ["start, and more", "theirs"]);
}

#[tokio::test(start_paused = true)]
async fn a_draft_written_here_reads_with_no_network() {
    let mac = Mac::new().await;
    let draft = Uuid::now_v7();
    mac.write_and_save(draft, "saved").await;
    mac.go_offline().await;
    let message = mac.message(draft);
    let read = async || {
        let body = mac.engine.body(mac.mailbox, message, false).await;
        body.unwrap().html
    };
    assert!(read().await.contains("saved"));
    mac.write(draft, "not sent").await;
    mac.save(draft).await;
    assert!(read().await.contains("not sent"));
    assert_eq!(mac.shown(message).snippet, "not sent");
}

#[tokio::test(start_paused = true)]
async fn an_empty_draft_is_not_begun_and_one_that_did_not_change_is_not_saved() {
    let mac = Mac::new().await;
    let (empty, draft) = (Uuid::now_v7(), Uuid::now_v7());
    let nothing = DraftContent::default();
    let write = mac.engine.write_draft(mac.mailbox, empty, nothing);
    write.await.unwrap();
    mac.save(empty).await;
    assert_eq!(mac.store().draft_state(mac.mailbox, empty).unwrap(), None);
    mac.write_and_save(draft, "same").await;
    mac.clock.sleep_through(Duration::from_secs(60));
    mac.write(draft, "same").await;
    mac.save(draft).await;
    assert_eq!(mac.unsent(), 0);
    assert_eq!(mac.saves().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_draft_with_more_than_plain_text_is_not_opened_to_be_written() {
    let mac = Mac::new().await;
    let drafts = mac.server.label(mac.mailbox, LabelRole::Drafts);
    let raw = b"From: a@example.org\r\nContent-Type: text/html\r\n\r\n<b>Hi</b>\r\n";
    let now = std::time::SystemTime::now();
    let message = mac.server.deliver_raw(mac.mailbox, raw, now, &[drafts]);
    mac.idle_after(|| mac.engine.sync_now()).await;
    let opened = mac.engine.open_draft(mac.mailbox, message.id).await;
    assert_eq!(opened, Err(EngineError::DraftNotPlain));
}

#[tokio::test(start_paused = true)]
async fn what_was_typed_outlasts_losing_its_mailbox() {
    let mac = Mac::new().await;
    let draft = Uuid::now_v7();
    mac.go_offline().await;
    mac.write(draft, "stay").await;
    mac.save(draft).await;
    mac.server.set_offline(false);
    let other = mac.server.add_mailbox();
    mac.server.remove_mailbox(mac.mailbox);
    mac.idle_after(|| mac.engine.refresh_mailboxes()).await;
    assert_ne!(other, mac.mailbox);
    assert_eq!(mac.unsent(), 1);
    assert_eq!(*mac.recorder.dropped.lock().unwrap(), 1, "and it is told");
    mac.write(draft, "stay, and more").await;
}

#[tokio::test(start_paused = true)]
async fn nothing_of_a_draft_is_logged() {
    let mac = Mac::new().await;
    let draft = Uuid::now_v7();
    mac.write_and_save(draft, "Xylophone").await;
    mac.server.reject_next("too-large");
    mac.write_and_save(draft, "Xylophone again").await;
    let logs = mac.recorder.logs.lock().unwrap().join("\n");
    for text in ["Xylophone", "ada@", "secret@"] {
        assert!(!logs.contains(text), "{logs}");
    }
}

/// The restored server lists the draft as it was before this Mac's last save.
#[tokio::test(start_paused = true)]
async fn a_restore_to_an_older_text_keeps_the_newer_beside_it() {
    let mac = Mac::new().await;
    let draft = Uuid::now_v7();
    mac.write_and_save(draft, "first").await;
    let mut backup = Vec::new();
    mac.server
        .edit(mac.mailbox, |mailbox| backup = mailbox.messages.clone());
    mac.write_and_save(draft, "second").await;

    mac.restored_with(backup).await;

    assert_eq!(mac.on_server(), ["first", "second"]);
    let message = mac.message(draft);
    let opened = mac.engine.open_draft(mac.mailbox, message).await.unwrap();
    assert_eq!((opened.id, &*opened.content.text), (draft, "second"));
}

/// What this Mac last saved was replaced from another, so that is the draft now.
#[tokio::test(start_paused = true)]
async fn an_outdated_copy_never_takes_a_drafts_id_after_a_restore() {
    let mac = Mac::new().await;
    let (lost, listed) = (Uuid::now_v7(), Uuid::now_v7());
    for draft in [lost, listed] {
        mac.write_and_save(draft, "mine").await;
        mac.save_elsewhere(mac.message(draft), "theirs");
        mac.idle_after(|| mac.engine.sync_now()).await;
    }
    let (original, other) = (mac.message(lost), mac.message(listed));
    let mut backup = Vec::new();
    mac.server
        .edit(mac.mailbox, |mailbox| backup = mailbox.messages.clone());
    backup.retain(|message| message.id == other);

    mac.restored_with(backup).await;

    let drafts = mac.server.drafts(mac.mailbox);
    assert!(!drafts.contains_key(&original), "left for the other Mac");
    assert_eq!(read(&drafts[&other]).text, "theirs");
    assert_eq!(mac.on_server(), ["theirs"], "which typed over this one");
    assert!(mac.saves().is_empty());
}

/// The save after the one that conflicts was built before anyone knew of the copy.
#[tokio::test(start_paused = true)]
async fn a_save_waiting_behind_a_conflict_gets_a_message_id_of_its_own() {
    let mac = Mac::new().await;
    let draft = Uuid::now_v7();
    mac.write_and_save(draft, "start").await;
    mac.save_elsewhere(mac.message(draft), "theirs");
    let (arrived, release) = mac.server.gate(to("/actions"));
    mac.write(draft, "mine").await;
    mac.save(draft).await;
    arrived.await.unwrap();
    mac.write(draft, "mine, longer").await;
    mac.save(draft).await;
    mac.idle_after(|| release.send(()).unwrap()).await;

    assert_eq!(mac.on_server(), ["mine, longer", "theirs"]);
    let headers = mac.headers();
    assert_ne!(headers[0], headers[1]);
    let drafts = mac.server.drafts(mac.mailbox);
    let hidden = drafts.values().map(|raw| read(raw).bcc);
    assert!(hidden.into_iter().all(|bcc| bcc == "secret@example.org"));
    // And it is the one held here, so nothing more is to be saved.
    mac.save(draft).await;
    assert_eq!((mac.unsent(), mac.saves().len()), (0, 3));
}

#[tokio::test(start_paused = true)]
async fn no_later_save_takes_the_place_of_one_that_is_uploading() {
    let mac = Mac::new().await;
    let draft = Uuid::now_v7();
    let (arrived, release) = mac.server.gate(is_put);
    mac.write(draft, "first").await;
    mac.save(draft).await;
    arrived.await.unwrap();
    mac.write(draft, "second").await;
    mac.save(draft).await;
    mac.idle_after(|| release.send(()).unwrap()).await;

    assert_eq!(mac.on_server(), ["second"]);
    assert_eq!(mac.saves().len(), 2);
    assert_eq!(mac.uploads(Method::Put), 2);
}

#[tokio::test(start_paused = true)]
async fn a_draft_that_cant_be_saved_holds_up_no_other_at_launch() {
    let mut mac = Mac::new().await;
    let (huge, small) = (Uuid::now_v7(), Uuid::now_v7());
    mac.write(huge, &"x".repeat(25 * 1024 * 1024)).await;
    mac.write(small, "small").await;

    mac.killed().await;
    mac.idle_after(|| mac.engine.start()).await;

    assert_eq!(mac.on_server(), ["small"]);
}

#[tokio::test(start_paused = true)]
async fn an_edit_the_server_rejects_is_written_from_what_it_holds() {
    let mac = Mac::new().await;
    let draft = Uuid::now_v7();
    mac.write_and_save(draft, "first").await;
    mac.server.reject_next("too-large");
    mac.write_and_save(draft, "refused").await;
    assert_eq!(mac.place(draft), (DraftPlace::Here, true));

    mac.write_and_save(draft, "third").await;

    let saves = mac.saves();
    assert_eq!(saves[2].1.as_ref(), Some(&saves[0].2), "from the first");
    assert_eq!(mac.on_server(), ["third"], "and no copy");
}

/// Whether it is on its way or going nowhere, and whether it can be found again.
#[tokio::test(start_paused = true)]
async fn a_draft_says_where_its_text_is() {
    let mac = Mac::new().await;
    let (draft, huge) = (Uuid::now_v7(), Uuid::now_v7());
    mac.write(draft, "new").await;
    assert_eq!(mac.place(draft), (DraftPlace::Here, false));
    mac.go_offline().await;
    mac.save(draft).await;
    assert_eq!(mac.place(draft), (DraftPlace::Waiting, true));
    mac.go_online().await;
    assert_eq!(mac.place(draft), (DraftPlace::Server, true));
    // One the server has, and can't take any more.
    for (id, listed) in [(draft, true), (huge, false)] {
        mac.write(id, &"x".repeat(25 * 1024 * 1024)).await;
        assert!(mac.engine.save_draft(mac.mailbox, id).await.is_err());
        assert_eq!(mac.place(id), (DraftPlace::Here, listed));
    }

    // What nobody can find again can be let go, and then loses nothing at a sign-out.
    let discarded = mac.engine.discard_draft(mac.mailbox, huge).await;
    discarded.unwrap();
    assert_eq!(mac.store().draft_state(mac.mailbox, huge).unwrap(), None);
    assert_eq!(mac.unsent(), 1);

    let lost = mac.server.add_mailbox();
    mac.server.remove_mailbox(mac.mailbox);
    mac.idle_after(|| mac.engine.refresh_mailboxes()).await;
    assert_ne!(lost, mac.mailbox);
    assert_eq!(mac.place(draft), (DraftPlace::Here, false));
}

#[tokio::test(start_paused = true)]
async fn stopping_cuts_an_upload_off() {
    let mut mac = Mac::new().await;
    let draft = Uuid::now_v7();
    let (arrived, _release) = mac.server.gate(is_put);
    mac.write(draft, "slow").await;
    mac.save(draft).await;
    arrived.await.unwrap();

    let stopped = tokio::time::timeout(Duration::from_secs(1), mac.engine.stop()).await;

    assert!(stopped.is_ok(), "it waited for the upload");
    mac.killed().await;
    mac.idle_after(|| mac.engine.start()).await;
    assert_eq!(mac.on_server(), ["slow"]);
}

#[tokio::test(start_paused = true)]
async fn an_upload_that_fails_holds_back_nothing_queued_before_it() {
    let mac = Mac::new().await;
    let inbox = mac.server.label(mac.mailbox, LabelRole::Inbox);
    let mail = mac
        .server
        .deliver(mac.mailbox, "Hello", "ann@example.org", &[inbox]);
    mac.idle_after(|| mac.engine.sync_now()).await;
    mac.go_offline().await;
    let starred = mac
        .engine
        .set_flag(mac.mailbox, vec![mail.id], Flag::Starred, true, None);
    starred.await.unwrap();
    mac.write_and_save_offline("text").await;
    mac.server
        .fail_next(is_put, Ok(problem(503, "unavailable", Some(3600))));
    mac.server.set_offline(false);
    mac.after(false, || mac.engine.network_changed()).await;

    let flags = mac.server.flags(mac.mailbox, mail.id);
    assert_eq!(flags, [Flag::Starred]);
    assert_eq!(mac.on_server(), [""; 0]);
}

#[tokio::test(start_paused = true)]
async fn new_mail_comes_though_an_upload_is_refused() {
    let mac = Mac::new().await;
    let inbox = mac.server.label(mac.mailbox, LabelRole::Inbox);
    mac.server
        .deliver(mac.mailbox, "News", "ann@example.org", &[inbox]);
    mac.server
        .fail_next(is_put, Ok(problem(422, "hash-mismatch", None)));
    let draft = Uuid::now_v7();
    mac.write(draft, "text").await;
    let failed = mac.recorder.count(false);
    mac.save(draft).await;
    let recorder = &mac.recorder;
    recorder.until(|| recorder.count(false) > failed).await;

    assert_eq!(mac.listed(LabelRole::Inbox), ["News"]);
}

/// As when the app quits.
#[tokio::test(start_paused = true)]
async fn the_last_save_goes_before_the_engine_stops_if_that_is_quick() {
    let mac = Mac::new().await;
    let draft = Uuid::now_v7();
    mac.write(draft, "last words").await;
    mac.save(draft).await;
    mac.engine.finish_saves().await;
    assert_eq!(mac.on_server(), ["last words"]);

    // One that is slow is left for the next launch.
    let (arrived, _release) = mac.server.gate(is_put);
    mac.write(draft, "slower").await;
    mac.save(draft).await;
    arrived.await.unwrap();
    let began = tokio::time::Instant::now();
    mac.engine.finish_saves().await;
    assert_eq!(began.elapsed().as_secs(), 3);
    mac.engine.stop().await;

    // And nothing waits for a server that can't be reached.
    let mac = Mac::new().await;
    mac.go_offline().await;
    mac.write_and_save_offline("offline").await;
    let began = tokio::time::Instant::now();
    mac.engine.finish_saves().await;
    assert_eq!(began.elapsed().as_secs(), 0);
}

#[tokio::test(start_paused = true)]
async fn a_draft_deleted_while_it_downloads_is_not_opened() {
    let mac = Mac::new().await;
    let drafts = mac.server.label(mac.mailbox, LabelRole::Drafts);
    let raw = elsewhere("theirs");
    let now = std::time::SystemTime::now();
    let message = mac.server.deliver_raw(mac.mailbox, &raw, now, &[drafts]);
    // Too far down for the prefetch to have it by now.
    let (arrived, release) = mac
        .server
        .gate(|r| r.method == Method::Get && r.path.contains("/raw/"));
    mac.idle_after(|| mac.engine.sync_now()).await;
    arrived.await.unwrap();
    let open = mac.engine.open_draft(mac.mailbox, message.id);
    let delete = async {
        mac.label(message.id, LabelRole::Trash).await;
        release.send(()).unwrap();
    };
    let (opened, ()) = tokio::join!(open, delete);
    assert_eq!(opened, Err(EngineError::NotFound));
}

/// What is typed after the draft was sent from another Mac is kept as another, and what was sent
/// isn't touched.
#[tokio::test(start_paused = true)]
async fn a_draft_sent_elsewhere_is_gone_on_with_as_another() {
    let mac = Mac::new().await;
    let draft = Uuid::now_v7();
    mac.write_and_save(draft, "sent").await;
    let original = mac.message(draft);
    let sent = mac.server.add_label(mac.mailbox, "Sent mail");
    mac.server.edit(mac.mailbox, |mailbox| {
        mailbox.sent.insert(original, String::new());
    });
    mac.server
        .change(mac.mailbox, original, |message| message.labels = vec![sent]);

    mac.write_and_save(draft, "typed since").await;

    assert_ne!(mac.message(draft), original);
    assert_eq!(mac.on_server(), ["typed since"]);
    assert_eq!(mac.listed(LabelRole::Drafts), ["About typed since"]);
}

/// A restore the Mac learns of in two pages, with this draft on the first or on neither, and the
/// second held.
struct HalfRestored {
    mac: Mac,
    draft: Uuid,
    original: Uuid,
    release: tokio::sync::oneshot::Sender<()>,
}

impl HalfRestored {
    async fn new(is_listed: bool) -> HalfRestored {
        let mac = Mac::new().await;
        let inbox = mac.server.label(mac.mailbox, LabelRole::Inbox);
        for subject in ["Older", "Oldest"] {
            mac.server
                .deliver(mac.mailbox, subject, "ann@example.org", &[inbox]);
        }
        let draft = Uuid::now_v7();
        mac.write_and_save(draft, "first").await;
        let original = mac.message(draft);
        let mut backup = Vec::new();
        mac.server
            .edit(mac.mailbox, |mailbox| backup = mailbox.messages.clone());
        backup.retain(|message| is_listed || message.id != original);
        for message in &mut backup {
            // The draft is the newest, so it comes first.
            if message.id != original {
                message.received_at = "2020-01-01T00:00:00Z".into();
            }
        }
        mac.write_and_save(draft, "second").await;
        mac.server.page_size(1);
        let (arrived, release) = mac.hold_page_two();
        mac.server.restore();
        mac.server.edit(mac.mailbox, |mailbox| {
            mailbox.messages = backup;
            mailbox.acted.clear();
            mailbox.uploads.clear();
            mailbox.summary.version = 2;
        });
        mac.engine.refresh_mailboxes();
        arrived.await.unwrap();
        HalfRestored {
            mac,
            draft,
            original,
            release,
        }
    }

    async fn assert_opens_the_newer(&self) {
        // Its Message is the copy's once the server has that.
        let message = self.mac.message(self.draft);
        let opened = self.mac.engine.open_draft(self.mac.mailbox, message).await;
        let opened = opened.unwrap();
        assert_eq!((opened.id, &*opened.content.text), (self.draft, "second"));
    }
}

impl Mac {
    fn hold_page_two(
        &self,
    ) -> (
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        self.server.gate(|request| {
            request.path.ends_with("/messages") && request.query.iter().any(|(k, _)| k == "cursor")
        })
    }
}

#[tokio::test(start_paused = true)]
async fn a_draft_opened_part_way_through_a_restore_keeps_its_newer_text() {
    for (is_listed, texts) in [(true, vec!["first", "second"]), (false, vec!["second"])] {
        let half = HalfRestored::new(is_listed).await;
        half.assert_opens_the_newer().await;
        let HalfRestored { mac, release, .. } = half;
        mac.idle_after(|| release.send(()).unwrap()).await;

        assert_eq!(mac.on_server(), texts);
        assert_eq!(mac.unsent(), 0);
    }
}

/// The Resync starts again from its first page, and what that found is kept once.
#[tokio::test(start_paused = true)]
async fn a_restore_cut_off_by_a_quit_keeps_a_drafts_newer_text_once() {
    for (is_listed, texts) in [(true, vec!["first", "second"]), (false, vec!["second"])] {
        for opens_between in [true, false] {
            let mut half = HalfRestored::new(is_listed).await;
            half.mac.killed().await;
            let (arrived, release) = half.mac.hold_page_two();
            half.mac.engine.start();
            arrived.await.unwrap();
            if opens_between {
                half.assert_opens_the_newer().await;
            }
            half.mac.idle_after(|| release.send(()).unwrap()).await;

            half.assert_opens_the_newer().await;
            assert_eq!(half.mac.on_server(), texts);
            assert_eq!(half.mac.unsent(), 0);
            let drafts = half.mac.server.drafts(half.mac.mailbox);
            let first = drafts.get(&half.original).map(|raw| read(raw).text);
            assert_eq!(
                first.as_deref(),
                Some(texts[0]),
                "the one there keeps its ID"
            );
        }
    }
}

/// The save that keeps the newer text beside the older is itself given up.
#[tokio::test(start_paused = true)]
async fn a_text_a_restore_lost_is_kept_though_its_save_is_rejected() {
    let mac = Mac::new().await;
    let draft = Uuid::now_v7();
    mac.write_and_save(draft, "first").await;
    let (original, backup) = (mac.message(draft), mac.backup());
    mac.write_and_save(draft, "second").await;
    mac.server.reject_next("too-large");

    mac.restored_with(backup).await;

    assert_eq!(mac.place(draft).0, DraftPlace::Here);
    let opened = mac.open(original).await;
    assert_eq!((opened.id, &*opened.content.text), (draft, "second"));
    let idles = mac.recorder.count(true);
    mac.save(draft).await;
    let recorder = &mac.recorder;
    recorder.until(|| recorder.count(true) > idles).await;
    assert_eq!(mac.on_server(), ["first", "second"]);
}

#[tokio::test(start_paused = true)]
async fn a_draft_opened_in_a_first_sync_that_is_cut_off_is_not_copied() {
    let mac = Mac::new().await;
    let draft = Uuid::now_v7();
    let inbox = mac.server.label(mac.mailbox, LabelRole::Inbox);
    let old = mac
        .server
        .deliver(mac.mailbox, "Old", "ann@example.org", &[inbox]);
    mac.server.change(mac.mailbox, old.id, |message| {
        message.received_at = "2020-01-01T00:00:00Z".into();
    });
    mac.write_and_save(draft, "first").await;
    let original = mac.message(draft);
    mac.server.page_size(1);
    let new = Mac::signed_in(&mac.server, mac.mailbox);
    let (arrived, release) = new.hold_page_two();
    new.engine.start();
    arrived.await.unwrap();
    assert_eq!(new.open(original).await.content.text, "first");
    new.after(false, || {
        new.server.set_offline(true);
        release.send(()).unwrap();
    })
    .await;
    mac.save_elsewhere(original, "theirs");

    new.go_online().await;

    assert_eq!(new.on_server(), ["theirs"]);
    assert_eq!(new.unsent(), 0);
}

/// This Mac's text was replaced from another, until a restore made it the draft's again.
#[tokio::test(start_paused = true)]
async fn a_second_restore_loses_nothing_the_first_brought_back() {
    let mac = Mac::new().await;
    let draft = Uuid::now_v7();
    let before = mac.backup();
    mac.write_and_save(draft, "mine").await;
    let (original, backup) = (mac.message(draft), mac.backup());
    mac.save_elsewhere(original, "theirs");
    mac.idle_after(|| mac.engine.sync_now()).await;
    mac.restored_with(backup).await;
    assert_eq!(mac.place(draft), (DraftPlace::Server, true));

    mac.restored_with(before).await;

    assert_eq!(mac.on_server(), ["mine"]);
    assert!(mac.server.drafts(mac.mailbox).contains_key(&original));
}

/// The first page of changes says that another Mac has saved it, and the second never comes.
#[tokio::test(start_paused = true)]
async fn what_another_mac_replaced_is_known_from_the_page_that_says_so() {
    let mac = Mac::new().await;
    let draft = Uuid::now_v7();
    mac.write_and_save(draft, "older").await;
    let (original, backup) = (mac.message(draft), mac.backup());
    mac.write_and_save(draft, "mine").await;
    mac.save_elsewhere(original, "theirs");
    let inbox = mac.server.label(mac.mailbox, LabelRole::Inbox);
    mac.server
        .deliver(mac.mailbox, "News", "ann@example.org", &[inbox]);
    mac.server.page_size(1);
    let (arrived, release) = mac.server.gate(|request| {
        request.path.ends_with("/changes") && request.query.iter().any(|(k, _)| k == "cursor")
    });
    mac.engine.sync_now();
    arrived.await.unwrap();
    mac.after(false, || {
        mac.server.set_offline(true);
        release.send(()).unwrap();
    })
    .await;
    mac.server.set_offline(false);

    mac.restored_with(backup).await;

    // The other Mac brings back what it typed over this.
    assert_eq!(mac.on_server(), ["older"]);
    assert_eq!(mac.place(draft).0, DraftPlace::Replaced);
}

/// Its text was read, then a restore put an older one in its place.
#[tokio::test(start_paused = true)]
async fn a_draft_replaced_as_it_opens_opens_as_it_is_now() {
    let mac = Mac::new().await;
    let draft = Uuid::now_v7();
    mac.write_and_save(draft, "first").await;
    let (original, backup) = (mac.message(draft), mac.backup());
    mac.save_elsewhere(original, "theirs");
    // The prefetch asks for it too, and the two share one download.
    let (arrived, release) = mac
        .server
        .gate(|r| r.method == Method::Get && r.path.contains("/raw/"));
    mac.idle_after(|| mac.engine.sync_now()).await;
    arrived.await.unwrap();
    let open = mac.engine.open_draft(mac.mailbox, original);
    let restore = async {
        mac.restored_with(backup).await;
        release.send(()).unwrap();
    };
    let (opened, ()) = tokio::join!(open, restore);

    assert_eq!(opened.unwrap().content.text, "first");
    assert_eq!(mac.on_server(), ["first"]);
}

/// Nobody could find it in the Mailbox again, so the app shows it.
#[tokio::test(start_paused = true)]
async fn a_draft_that_shows_nowhere_is_named_until_it_is_let_go() {
    let mut mac = Mac::new().await;
    let (deleted, new) = (Uuid::now_v7(), Uuid::now_v7());
    mac.write_and_save(deleted, "small").await;
    let huge = "x".repeat(25 * 1024 * 1024);
    for id in [deleted, new] {
        mac.write(id, &huge).await;
        assert!(mac.engine.save_draft(mac.mailbox, id).await.is_err());
    }
    let stranded = |mac: &Mac| {
        let mut ids: Vec<Uuid> = mac
            .store()
            .stranded_drafts()
            .unwrap()
            .iter()
            .map(|(_, d)| d.id)
            .collect();
        ids.sort();
        ids
    };
    assert_eq!(stranded(&mac), [new]);
    mac.server.delete(mac.mailbox, mac.message(deleted));
    mac.idle_after(|| mac.engine.sync_now()).await;
    mac.killed().await;
    mac.idle_after(|| mac.engine.start()).await;

    assert_eq!(stranded(&mac), [deleted, new]);
    assert_eq!(mac.unsent(), 2);
    for id in [deleted, new] {
        mac.engine.discard_draft(mac.mailbox, id).await.unwrap();
    }
    assert_eq!((stranded(&mac).len(), mac.unsent()), (0, 0));
}

/// A draft a person has open on one of the Macs, or had.
struct Desk {
    mac: usize,
    mailbox: Uuid,
    id: Uuid,
    /// What it says there. Each `text` is typed once.
    content: DraftContent,
    is_open: bool,
    /// All it has said there, if it was begun there.
    begun: Option<Vec<String>>,
    /// The files it began with there, as a forward does.
    first_files: Vec<Uuid>,
}

/// Each with other recipients, and some with no subject.
fn typed_at_random(random: &mut fastrand::Rng, text: String) -> DraftContent {
    let mut people = |most: usize| {
        let some = (0..random.usize(..=most)).map(|_| format!("p{}@example.org", random.u8(..)));
        some.collect::<Vec<_>>().join(", ")
    };
    let (to, cc, bcc) = (people(2), people(1), people(1));
    let subject = if text.starts_with(ANSWER) && random.bool() {
        // Then it is in the Thread of what it answers.
        "Re: Lunch".into()
    } else if text.starts_with(FORWARD) && random.bool() {
        // Then it is still in one of its own.
        "Fwd: Lunch".into()
    } else if random.bool() {
        format!("About {text}")
    } else {
        String::new()
    };
    DraftContent {
        to,
        cc,
        bcc,
        subject,
        text,
    }
}

fn content(raw: &[u8]) -> DraftContent {
    if raw == original() || raw == original_with_file() {
        return DraftContent {
            text: "what the replies answer and the forwards forward".into(),
            ..DraftContent::default()
        };
    }
    let Draft {
        to,
        cc,
        bcc,
        subject,
        text,
        ..
    } = read_with_files(raw);
    DraftContent {
        to,
        cc,
        bcc,
        subject,
        text,
    }
}

/// Says which run failed, to be run again.
struct Seed(u64);

impl Drop for Seed {
    fn drop(&mut self) {
        if std::thread::panicking() {
            eprintln!(
                "failed with POSTHOUSE_DRAFT_SEEDS={}..{}",
                self.0,
                self.0 + 1
            );
        }
    }
}

/// People write on two or three Macs while syncs are cut off, answers are lost, apps are killed and
/// the server is restored. Once all have synced, no text is lost.
#[tokio::test(start_paused = true)]
async fn no_text_is_lost_whatever_happens() {
    let seeds = std::env::var("POSTHOUSE_DRAFT_SEEDS").unwrap_or("0..40".into());
    let (from, to) = seeds.split_once("..").unwrap();
    for seed in from.parse().unwrap()..to.parse().unwrap() {
        let _seed = Seed(seed);
        write_at_random(fastrand::Rng::with_seed(seed)).await;
    }
}

/// What the people of one run did.
struct Office {
    server: FakeServer,
    mailboxes: [Uuid; 2],
    macs: Vec<Mac>,
    desks: Vec<Desk>,
    /// Each text that was typed over. Whoever did knew what it said, so it asks for no copy.
    superseded: HashSet<String>,
    /// Those that were put in Trash on some Mac, from where nothing is brought back.
    trashed: HashSet<String>,
    /// Those the server has ever lost otherwise than by a restore, though one may have brought them
    /// back since.
    ever_gone: HashSet<String>,
    /// What each Mac showed of a draft as it deleted that, by the Mac.
    deleted: HashSet<(usize, String)>,
    /// What a person saw as they deleted it for good, or had typed in a draft they then emptied.
    unwanted: HashSet<String>,
    /// What was typed in a draft that emptying doesn't delete: it was in Trash, where someone put
    /// it, or its Mailbox was gone from that Mac.
    left_alone: HashSet<String>,
    /// Each text that somebody sent, with the Mac they were at. They read all of it as they did.
    asked: Vec<(usize, DraftContent)>,
    /// How many saves of each of those the server had by then kept as another draft, since theirs
    /// had been deleted for good.
    too_late_before: HashMap<String, usize>,
    /// What was typed over what on each Mac: the Mac, what was there, and what is now.
    typed_over: Vec<(usize, String, String)>,
    /// Those of the two that the last restore brought back. Once a Mac knows, they must stay.
    returned: HashSet<String>,
    /// The server's, when that was last noted.
    history: Uuid,
    /// What each raw message the server ever had says.
    raws: HashMap<String, DraftContent>,
}

fn copy_of(server: &FakeServer, mailbox: Uuid) -> FakeMailbox {
    let mut copy: Option<FakeMailbox> = None;
    server.edit(mailbox, |mailbox| copy = Some(mailbox.clone()));
    copy.unwrap()
}

/// How many saves of this text came once their draft had been deleted for good.
fn saved_too_late(server: &FakeServer, mailboxes: &[Uuid], text: &str) -> usize {
    let saved = mailboxes.iter();
    let saved = saved.flat_map(|mailbox| copy_of(server, *mailbox).done.saved_too_late);
    saved
        .filter(|raw| content(&server.raw(raw)).text == text)
        .count()
}

impl Office {
    fn backup(&self) -> Backup {
        let copy = |id: Uuid| (id, copy_of(&self.server, id));
        self.mailboxes.map(copy).to_vec()
    }

    /// What each draft on the server says.
    fn held(&self) -> Vec<DraftContent> {
        let drafts = self.mailboxes.map(|mailbox| self.server.drafts(mailbox));
        let raws = drafts.iter().flat_map(|drafts| drafts.values());
        raws.map(|raw| content(raw.as_bytes())).collect()
    }

    fn state(&self, desk: &Desk) -> Option<DraftState> {
        let store = self.macs[desk.mac].store();
        store.draft_state(desk.mailbox, desk.id).unwrap()
    }

    /// Learns what the server has had, and says which texts it has lost otherwise than by a
    /// restore.
    fn learn(&mut self) -> (Past, HashSet<String>) {
        let past = self.server.past();
        for (_, raw) in &past.held {
            if !self.raws.contains_key(raw) {
                let said = content(&self.server.raw(raw));
                self.raws.insert(raw.clone(), said);
            }
        }
        let gone = past.gone.iter().chain(&past.trashed);
        let gone: HashSet<String> = gone.map(|raw| self.raws[raw].text.clone()).collect();
        self.ever_gone.extend(gone.iter().cloned());
        (past, gone)
    }

    /// Nothing was moved to Trash but what a Mac showed as it deleted that, or what was typed over
    /// that on the same Mac. If the save of what it showed was rejected, the draft is what that was
    /// typed over again, and that goes. What somebody deleted for good may be moved there first.
    fn check_trash(&mut self) {
        self.learn();
        let mut may_be = self.deleted.clone();
        let kept = self.kept_by_a_rejection();
        for (mac, before, after) in self.typed_over.iter().rev() {
            if kept.contains(before) && may_be.contains(&(*mac, after.clone())) {
                may_be.insert((*mac, before.clone()));
            }
        }
        for (mac, before, after) in &self.typed_over {
            if may_be.contains(&(*mac, before.clone())) {
                may_be.insert((*mac, after.clone()));
            }
        }
        for mailbox in self.mailboxes {
            for raw in copy_of(&self.server, mailbox).done.binned {
                let text = &self.raws[&raw].text;
                let is_meant =
                    may_be.iter().any(|(_, may)| may == text) || self.unwanted.contains(text);
                assert!(is_meant, "nobody deleted {text}: {:?}", self.deleted);
            }
            for raw in copy_of(&self.server, mailbox).done.destroyed {
                let text = &self.raws[&raw].text;
                assert!(self.unwanted.contains(text), "nobody saw {text} go");
            }
        }
    }

    /// Notes which texts the last restore brought back.
    fn note_returned(&mut self) {
        let (past, gone) = self.learn();
        if self.history != past.history {
            self.history = past.history;
            let now = past.now.iter().map(|raw| self.raws[raw].text.clone());
            self.returned = now.collect();
        }
        // Done again since.
        self.returned.retain(|text| !gone.contains(text));
    }

    /// The texts whose saves a Mac gave up as their Mailbox went, not knowing whether the server
    /// had taken them. Only those that the server has had.
    fn dropped_with_a_mailbox(&self) -> HashSet<String> {
        let dropped = self.macs.iter();
        dropped
            .flat_map(|mac| mac.store().dropped_actions().unwrap())
            .filter(|dropped| dropped.reason == DropReason::MailboxGone)
            .filter_map(|dropped| match dropped.change {
                Change::SaveDraft { raw, .. } => self.raws.get(&raw),
                _ => None,
            })
            .map(|said| said.text.clone())
            .collect()
    }

    /// The texts of the drafts that a Mac gave up moving to Trash or deleting for good.
    fn deletes_given_up(&self) -> HashSet<String> {
        let dropped = self.macs.iter();
        dropped
            .flat_map(|mac| mac.store().dropped_actions().unwrap())
            .flat_map(|dropped| match dropped.change {
                Change::ChangeLabels { drafts, .. } | Change::DeleteForever { drafts, .. } => {
                    drafts.into_values().collect()
                }
                _ => Vec::new(),
            })
            .filter_map(|raw| self.raws.get(&raw))
            .map(|said| said.text.clone())
            .collect()
    }

    /// The texts that a rejected save was to take the place of. The server keeps those, though the
    /// draft was then emptied: that delete is for what was typed last.
    fn kept_by_a_rejection(&self) -> HashSet<String> {
        let dropped = self.macs.iter();
        dropped
            .flat_map(|mac| mac.store().dropped_actions().unwrap())
            .filter_map(|dropped| match dropped.change {
                Change::SaveDraft { base_raw, .. } => self.raws.get(&base_raw?),
                _ => None,
            })
            .map(|said| said.text.clone())
            .collect()
    }

    /// Each raw message that the server said had been sent already, by its Mailbox. The person is told,
    /// and the text is a draft of its own from then on.
    fn said_sent(&self) -> Vec<(FakeMailbox, String)> {
        let mut said = Vec::new();
        for mailbox in self.mailboxes {
            let copy = copy_of(&self.server, mailbox);
            for (action, result) in &copy.acted {
                let outcome = match &result.outcome {
                    ActionOutcome::Duplicate { original } => &original.outcome,
                    outcome => outcome,
                };
                let is_said = match outcome {
                    ActionOutcome::Applied { saved, .. } => {
                        saved.is_some_and(|saved| saved.saved_because == SavedBecause::Sent)
                    }
                    ActionOutcome::Rejected { problem } => problem.name() == Some("already-sent"),
                    ActionOutcome::Duplicate { .. } => false,
                };
                if let Change::SaveDraft { raw, .. } | Change::Send { raw, .. } = &action.change
                    && is_said
                {
                    said.push((copy.clone(), raw.clone()));
                }
            }
        }
        said
    }

    /// The texts in Trash that the server had kept as another draft, since theirs had been sent. That
    /// answer can come between the move to Trash and the delete, which is then for the first draft.
    fn binned_since_sent(&self) -> HashSet<String> {
        let said = self.said_sent().into_iter();
        said.filter(|(copy, raw)| copy.done.binned.contains(raw))
            .map(|(_, raw)| content(&self.server.raw(&raw)).text)
            .collect()
    }

    /// Restores the server, or has it restored after some requests.
    fn restore(&mut self, backup: Backup, after: Option<usize>) {
        match after {
            Some(requests) => self.server.restore_after(requests, backup),
            None => self.server.restore_to(backup),
        }
    }

    /// No Mac says that a text is safe, or that another Device replaced it, when that isn't so.
    fn check_places(&mut self) {
        let (past, gone) = self.learn();
        let sent = self.sent_texts();
        for desk in &self.desks {
            // A write may be under way on a thread of its own, so all are read as of one moment.
            let store = self.macs[desk.mac].store();
            let read = || {
                let last = store.last_me().unwrap().unwrap();
                let synced = store.synced_history(desk.mailbox).unwrap();
                (last, synced, self.state(desk))
            };
            let ((last, synced, state), unsent) = loop {
                let before = read();
                let unsent = store.unsent_actions().unwrap();
                if read() == before {
                    break (before, unsent);
                }
            };
            let Some(state) = state else {
                continue;
            };
            let text = &desk.content.text;
            // The window's own, unless a later one of the Message has taken its row since.
            self.macs[desk.mac].check_files(desk.mailbox, desk.id, text);
            let says = |raw: &String| self.raws[raw] == desk.content;
            match state.place {
                DraftPlace::Server => {
                    let mut held = past.held.iter();
                    let had = held.any(|(history, raw)| *history == last.history && says(raw));
                    assert!(had, "Mac {} says the server has {text}", desk.mac);
                    // It is back, and this Mac knows, so what was done before is no excuse now.
                    if last.history == past.history && self.returned.remove(text) {
                        self.superseded.remove(text);
                        self.trashed.remove(text);
                    }
                }
                DraftPlace::Replaced => {
                    // Until it has synced the Mailbox since a restore, it knows only what was so
                    // before, though it may have heard that there was one.
                    let has_heard = synced == Some(past.history);
                    // One that was sent is no draft any more, though a restore has lost it since.
                    let is_gone = gone.contains(text)
                        || sent.contains(text)
                        // It was put in Trash here, so after a restore only another Mac brings it
                        // back, which this one may have yet to hear of.
                        || self.deleted.contains(&(desk.mac, text.clone()))
                        || (!has_heard && self.ever_gone.contains(text))
                        || self.trashed.contains(text)
                        || self.superseded.contains(text);
                    assert!(is_gone, "Mac {} says {text} was replaced", desk.mac);
                }
                DraftPlace::Here | DraftPlace::Waiting => {
                    assert!(unsent > 0, "{text} is counted");
                }
            }
            if state.in_trash {
                self.trashed.insert(text.clone());
            }
        }
    }

    fn times_asked(&self, text: &str) -> usize {
        self.asked
            .iter()
            .filter(|(_, said)| said.text == text)
            .count()
    }

    /// What each message says that the server let go out, and then those that may have gone.
    fn deliveries(&self) -> [Vec<DraftContent>; 2] {
        let [mut delivered, mut uncertain] = [Vec::new(), Vec::new()];
        for mailbox in self.mailboxes {
            let done = copy_of(&self.server, mailbox).done;
            let said = |raw: &String| content(&self.server.raw(raw));
            delivered.extend(done.delivered.iter().map(said));
            uncertain.extend(done.uncertain.iter().map(said));
        }
        [delivered, uncertain]
    }

    /// The texts that somebody has been sent, or may have been.
    fn sent_texts(&self) -> HashSet<String> {
        let sent = self.deliveries().into_iter().flatten();
        sent.map(|said| said.text).collect()
    }

    /// What Drafts lists on each Mac is what is there.
    fn check_lists(&self) {
        for (at, mac) in self.macs.iter().enumerate() {
            for mailbox_id in self.mailboxes {
                let label = |role| self.server.label(mailbox_id, role);
                let drafts = View {
                    mailbox_id,
                    label_id: label(LabelRole::Drafts),
                };
                let desks = self.desks.iter();
                let desks = desks.filter(|desk| desk.mac == at && desk.mailbox == mailbox_id);
                let messages = desks.filter_map(|desk| Some(self.state(desk)?.message_id));
                let messages: Vec<Uuid> = messages.collect();
                check_listed(&mac.store(), drafts, label(LabelRole::Trash), &messages);
            }
        }
    }

    /// Nothing has gone out but what somebody sent, as they read it, and none of it twice, unless a
    /// restore made the server forget it and somebody at another Mac sent it too.
    fn check_sent(&self, is_restored: bool) {
        let [delivered, uncertain] = self.deliveries();
        for said in delivered.iter().chain(&uncertain) {
            let is_asked = self.asked.iter().any(|(_, asked)| asked == said);
            assert!(is_asked, "nobody sent {said:?}");
        }
        let said_sent: Vec<String> = self
            .said_sent()
            .iter()
            .map(|(_, raw)| content(&self.server.raw(raw)).text)
            .collect();
        for said in &delivered {
            let times = delivered.iter().filter(|other| *other == said).count();
            // Once the server has said that it went, it is another draft, and is sent as one.
            let again = said_sent.iter().filter(|text| **text == said.text).count();
            let most = if is_restored {
                self.times_asked(&said.text)
            } else {
                self.times_asked(&said.text).min(1 + again)
            };
            assert!(times <= most, "{said:?} went out {times} times");
        }
        self.check_sent_none_deleted(&delivered, is_restored);
    }

    /// What was sent before the server heard of its last save, and had been deleted for good on
    /// another Device by then, doesn't go out. Nobody is told so of anything else.
    fn check_sent_none_deleted(&self, delivered: &[DraftContent], is_restored: bool) {
        let times_out = |text: &str| delivered.iter().filter(|said| said.text == text).count();
        for (text, before) in &self.too_late_before {
            let is_too_late = saved_too_late(&self.server, &self.mailboxes, text) > *before;
            // Before a restore the server may have had another answer. And whoever deletes it at
            // their own Mac, and then sends it, means to.
            let is_plain = !is_restored && !self.unwanted.contains(text);
            if is_too_late && is_plain && self.times_asked(text) == 1 {
                assert_eq!(times_out(text), 0, "{text} went out though it was deleted");
            }
        }
        let copies = self.mailboxes.map(|mailbox| copy_of(&self.server, mailbox));
        let is_any_deleted = copies.iter().any(|copy| !copy.done.deleted.is_empty());
        let mut told: HashMap<String, usize> = HashMap::new();
        for mac in &self.macs {
            for dropped in mac.store().dropped_actions().unwrap() {
                if dropped.reason != DropReason::DeletedElsewhere {
                    continue;
                }
                assert!(is_any_deleted, "nobody deleted a draft: {dropped:?}");
                if let Some(draft) = dropped.draft {
                    *told.entry(draft.content.text).or_default() += 1;
                }
            }
        }
        for (text, times) in told {
            // Its window may have been typed in since.
            let asked = self.times_asked(&text);
            assert!(
                asked == 0 || times + times_out(&text) <= asked,
                "{text} went out, and somebody is told that it didn't"
            );
        }
    }

    /// Whatever somebody sent has gone out, or is a draft, and then they are told, unless they or
    /// another then deleted it.
    fn check_asked(&mut self, is_restored: bool) {
        let sent = self.sent_texts();
        let held = self.held();
        let (_, gone) = self.learn();
        let mut told = HashSet::new();
        for mac in &self.macs {
            for dropped in mac.store().dropped_actions().unwrap() {
                if let Change::Send { raw, .. } = &dropped.change {
                    // The server may never have had it.
                    told.extend(self.raws.get(raw).map(|said| said.text.clone()));
                    told.extend(dropped.draft.map(|draft| draft.content.text));
                }
            }
        }
        for (mac, said) in &self.asked {
            let text = &said.text;
            if sent.contains(text) {
                continue;
            }
            let is_excused = gone.contains(text)
                || self.ever_gone.contains(text)
                || self.trashed.contains(text)
                || self.superseded.contains(text);
            let is_called_off = self.deleted.iter().any(|(_, deleted)| deleted == text);
            // What a restore loses from Trash isn't brought back.
            let is_excused = is_excused || (is_called_off && is_restored);
            assert!(
                held.contains(said) || is_excused,
                "{said:?} is lost: {held:?}"
            );
            assert!(
                told.contains(text) || is_called_off || is_excused,
                "nobody at Mac {mac} hears that {said:?} wasn't sent"
            );
        }
    }

    /// Each text is on the server once, or known to be here alone. By the end it is on the server.
    fn check_texts(&mut self, is_over: bool) {
        let held = self.held();
        let (_, gone) = self.learn();
        let sent = self.sent_texts();
        for desk in &self.desks {
            let Desk { mac, content, .. } = desk;
            let text = &content.text;
            let is_excused = gone.contains(text)
                || self.trashed.contains(text)
                || self.superseded.contains(text);
            let is_excused = is_excused || sent.contains(text);
            let copies = held.iter().filter(|held| *held == content).count();
            let place = self.state(desk).map(|state| state.place);
            let is_here = place == Some(DraftPlace::Here);
            // One whose sending was refused, since another Mac's went, may be a draft of its own.
            let most = 1 + self.times_asked(text);
            assert!(
                (1..=most).contains(&copies)
                    || (copies == 0 && (is_excused || (is_here && !is_over))),
                "{content:?} of Mac {mac}, {place:?}: {held:?}"
            );
        }
    }
}

async fn write_at_random(mut random: fastrand::Rng) {
    let (server, mailbox) = server();
    let mailboxes = [mailbox, server.add_mailbox()];
    server.add_drafts(mailboxes[1]);
    server.page_size(random.usize(1..4));
    // In some runs every draft is a reply, and in some a forward.
    let kind = ["text ", "text ", ANSWER, FORWARD][random.usize(..4)];
    let is_quoting = kind != "text ";
    let originals = mailboxes.map(|mailbox| {
        let raw = if kind == FORWARD {
            original_with_file()
        } else {
            original()
        };
        is_quoting.then(|| server.deliver_parsed(mailbox, &raw, LabelRole::Inbox).id)
    });
    let mut macs = Vec::new();
    for _ in 0..random.usize(2..4) {
        macs.push(Mac::on(&server, mailbox).await);
    }
    for mac in &macs {
        for (mailbox, original) in mailboxes.into_iter().zip(originals) {
            if let Some(original) = original {
                mac.engine.body(mailbox, original, false).await.unwrap();
            }
        }
    }
    let mut office = Office {
        server: server.clone(),
        mailboxes,
        macs,
        desks: Vec::new(),
        superseded: HashSet::new(),
        trashed: HashSet::new(),
        ever_gone: HashSet::new(),
        deleted: HashSet::new(),
        unwanted: HashSet::new(),
        left_alone: HashSet::new(),
        asked: Vec::new(),
        too_late_before: HashMap::new(),
        typed_over: Vec::new(),
        returned: HashSet::new(),
        history: server.past().history,
        raws: HashMap::new(),
    };
    let mut backups = vec![office.backup()];
    let mut texts = 0;
    let mut hidden: HashSet<Uuid> = HashSet::new();
    let mut is_restored = false;
    for _ in 0..random.usize(10..45) {
        let at = random.usize(..office.macs.len());
        let mut open: Vec<usize> = (0..office.desks.len())
            .filter(|&n| office.desks[n].mac == at && office.desks[n].is_open)
            .collect();
        random.shuffle(&mut open);
        let mut what = (random.u8(..40), open.first().copied());
        // Most replies are written while a few of them wait, or none shows beside another.
        if is_quoting && what.0 >= 20 && random.bool() {
            what.0 = if open.is_empty() { 0 } else { random.u8(2..14) };
        }
        let mailbox = mailboxes[usize::from(random.u8(..3) == 0)];
        let held = office.held();
        // Shown only if the run fails.
        println!(
            "Mac {at}: {what:?}, text {:?}, drafts {:?}",
            what.1.map(|n| &office.desks[n].content.text),
            held.iter().map(|held| &held.text).collect::<Vec<_>>()
        );
        let Office {
            macs,
            desks,
            superseded,
            deleted,
            unwanted,
            left_alone,
            trashed,
            typed_over,
            returned,
            asked,
            too_late_before,
            ..
        } = &mut office;
        let mac = &macs[at];
        let has = |mailbox: Uuid| {
            let stored = macs[at].store().mailboxes().unwrap();
            stored.iter().any(|stored| stored.id == mailbox)
        };
        match what {
            (0..=1, _) => {
                texts += 1;
                let id = Uuid::now_v7();
                let at_mailbox = mailboxes.iter().position(|one| *one == mailbox).unwrap();
                let mut first_files = Vec::new();
                if let Some(original) = originals[at_mailbox] {
                    let to = ReplyTo::Everyone;
                    let begun = if kind == FORWARD {
                        mac.engine.begin_forward(mailbox, id, original, 0).await
                    } else {
                        mac.engine.begin_reply(mailbox, id, original, to, 0).await
                    };
                    // Its Mailbox may have gone from this Mac, or its raw message with that.
                    match begun {
                        Ok(begun) => first_files.extend(begun.files.iter().map(|file| file.id)),
                        Err(EngineError::NotFound | EngineError::Offline) => continue,
                        Err(other) => panic!("{other:?}"),
                    }
                }
                let content = typed_at_random(&mut random, format!("{kind}{texts}"));
                let writing = mac.engine.write_draft(mailbox, id, content.clone());
                writing.await.unwrap();
                mac.attach_files_for(mailbox, id, &content.text).await;
                desks.push(Desk {
                    mac: at,
                    mailbox,
                    id,
                    begun: Some(vec![content.text.clone()]),
                    first_files,
                    content,
                    is_open: true,
                });
            }
            (2..=5, Some(n)) => {
                texts += 1;
                let content = typed_at_random(&mut random, format!("{kind}{texts}"));
                let desk = &mut desks[n];
                let writing = mac
                    .engine
                    .write_draft(desk.mailbox, desk.id, content.clone());
                writing.await.unwrap();
                mac.attach_files_for(desk.mailbox, desk.id, &content.text)
                    .await;
                let before = std::mem::replace(&mut desk.content, content);
                returned.remove(&before.text);
                let after = desk.content.text.clone();
                if let Some(begun) = &mut desk.begun {
                    begun.push(after.clone());
                }
                typed_over.push((at, before.text.clone(), after));
                superseded.insert(before.text);
            }
            (6..=9, Some(n)) => {
                let has_mailbox = has(desks[n].mailbox);
                let saved = mac.engine.save_draft(desks[n].mailbox, desks[n].id).await;
                // The Mailbox may have gone while that was asked.
                let is_there = has_mailbox && has(desks[n].mailbox);
                assert!(saved.is_ok() || !is_there, "{saved:?}");
                desks[n].is_open = what.0 != 9;
            }
            (2..=6, None) | (10..=12 | 26, _) if has(mailbox) => {
                let view = View {
                    mailbox_id: mailbox,
                    label_id: server.label(mailbox, LabelRole::Drafts),
                };
                // Nothing is listed between the Mailbox and its Labels.
                let rows = mac.store().rows(view, 0, 10).unwrap_or_default();
                let Some(row) = random.choice(&rows) else {
                    continue;
                };
                let message = mac.store().listed_message(view, row.thread_id);
                // A sync may have changed the list since.
                let Ok(Some(message)) = message else { continue };
                if [12, 26].contains(&what.0) {
                    // A sync may change what it says from here on, and then this isn't for it.
                    let chosen = mac.store().outbox_position().unwrap();
                    let thread = mac.store().thread(mailbox, row.thread_id).unwrap();
                    let Some(shown) = thread.into_iter().find(|shown| shown.id == message) else {
                        continue;
                    };
                    deleted.insert((at, shown.snippet));
                    let change = LabelChange {
                        message_ids: vec![message],
                        add: vec![server.label(mailbox, LabelRole::Trash)],
                        remove: vec![],
                    };
                    let changing = mac
                        .engine
                        .change_labels(mailbox, vec![change], Some(chosen));
                    let _ = changing.await;
                } else if let Ok(opened) = mac.engine.open_draft(mailbox, message).await {
                    mac.check_files(mailbox, opened.id, &opened.content.text);
                    let desk = desks.iter_mut().find(|d| d.mac == at && d.id == opened.id);
                    if let Some(desk) = desk {
                        assert_eq!(opened.content, desk.content, "as it was left");
                        desk.is_open = true;
                    } else {
                        desks.push(Desk {
                            mac: at,
                            mailbox,
                            id: opened.id,
                            content: opened.content,
                            is_open: true,
                            begun: None,
                            first_files: Vec::new(),
                        });
                    }
                }
            }
            (13, _) => {
                server.cut_off_after(random.usize(..8));
            }
            (14, _) => {
                server.lose_next_results();
            }
            (15, _) => {
                let reasons = [
                    "too-large",
                    "sending-not-allowed",
                    "already-sent",
                    "draft-changed",
                    "raw-not-uploaded",
                    "some-later-reason",
                ];
                server.reject_next(reasons[random.usize(..reasons.len())]);
            }
            // Its window closes, unless something is typed after all.
            (35..=39, Some(n)) => {
                let desk = &mut desks[n];
                let too_late = saved_too_late(&server, &mailboxes, &desk.content.text);
                let was = mac.store().draft_state(desk.mailbox, desk.id).unwrap();
                let mut sent = mac.engine.send_draft(desk.mailbox, desk.id).await;
                if sent == Err(EngineError::SendRefused(SendRefusal::AlreadySent)) {
                    sent = mac.engine.send_draft_again(desk.mailbox, desk.id).await;
                }
                if sent.is_err() {
                    let has_nobody = [&desk.content.to, &desk.content.cc, &desk.content.bcc]
                        .iter()
                        .all(|people| people.is_empty());
                    let state = mac.store().draft_state(desk.mailbox, desk.id).unwrap();
                    let is_in_trash = state.is_some_and(|state| state.in_trash);
                    let is_there = has(desk.mailbox);
                    assert!(has_nobody || is_in_trash || !is_there, "{sent:?}");
                    continue;
                }
                asked.push((at, desk.content.clone()));
                // Whoever's Mac had heard that it was deleted means to send it all the same.
                let synced = mac.store().synced_version(desk.mailbox).unwrap();
                let deleted = copy_of(&server, desk.mailbox).deleted;
                let knew_gone = was.is_some_and(|was| {
                    // A Resync leaves no marker, but the Message isn't there.
                    let is_missing = was.is_replaced && !was.is_listed;
                    let mut markers = deleted.iter().filter(|gone| gone.id == was.message_id);
                    is_missing || markers.any(|gone| synced.is_some_and(|now| gone.version <= now))
                });
                if !knew_gone {
                    too_late_before.insert(desk.content.text.clone(), too_late);
                }
                if what.0 == 39 {
                    texts += 1;
                    let content = typed_at_random(&mut random, format!("{kind}{texts}"));
                    let writing = mac
                        .engine
                        .write_draft(desk.mailbox, desk.id, content.clone());
                    writing.await.unwrap();
                    mac.attach_files_for(desk.mailbox, desk.id, &content.text)
                        .await;
                    let before = std::mem::replace(&mut desk.content, content).text;
                    // Had it been given up by then, it was a draft again, and was typed over.
                    let dropped = mac.store().dropped_actions().unwrap();
                    let refused = dropped.into_iter().filter_map(|dropped| dropped.draft);
                    if refused.into_iter().any(|draft| draft.id == desk.id) {
                        typed_over.push((at, before.clone(), desk.content.text.clone()));
                        superseded.insert(before);
                    }
                    // Emptying it is no wish to lose what was sent.
                    desk.begun = Some(vec![desk.content.text.clone()]);
                } else {
                    desk.is_open = false;
                }
            }
            (16, _) => {
                if random.bool() {
                    macs[at].engine.stop().await;
                }
                macs[at].killed().await;
                macs[at].engine.start();
                // Its windows went with it.
                for desk in desks.iter_mut().filter(|desk| desk.mac == at) {
                    desk.is_open = false;
                }
            }
            (17, _) => backups.push(office.backup()),
            // Some come part way through a Resync.
            (18, _) if random.bool() && !server.is_restoring() => {
                let point = random.usize(..backups.len());
                backups.truncate(point + 1);
                office.restore(backups[point].clone(), None);
                is_restored = true;
            }
            (19, _) if !server.is_restoring() => {
                for mailbox in mailboxes {
                    server.expire_changes(mailbox);
                    server.edit(mailbox, |mailbox| {
                        mailbox.oldest = mailbox.bump();
                    });
                }
                if random.bool() {
                    let point = random.usize(..backups.len());
                    backups.truncate(point + 1);
                    office.restore(backups[point].clone(), Some(random.usize(..8)));
                    is_restored = true;
                }
                server.set_offline(false);
                office.macs[at].engine.sync_now();
            }
            (20..=21, _) => {
                if hidden.remove(&mailbox) {
                    server.return_mailbox(mailbox);
                } else {
                    server.hide_mailbox(mailbox);
                    hidden.insert(mailbox);
                }
                if random.bool() {
                    server.set_offline(false);
                    mac.engine.refresh_mailboxes();
                }
            }
            (22, _) if !hidden.contains(&mailbox) => {
                // Often one that was sent, which another Mac may still have open as a draft.
                let mut ids: Vec<Uuid> = server.drafts(mailbox).into_keys().collect();
                let held = copy_of(&server, mailbox);
                let sent = held.messages.iter().map(|message| message.id);
                let sent: Vec<Uuid> = sent.filter(|id| held.sent.contains_key(id)).collect();
                if !sent.is_empty() && random.bool() {
                    ids = sent;
                }
                if let Some(id) = random.choice(ids) {
                    server.delete(mailbox, id);
                }
            }
            (23, _) => {
                server.set_offline(false);
                mac.engine.refresh_mailboxes();
            }
            // The Mac sleeps for longer than an Action may wait.
            (27, _) => mac.clock.sleep_through(Duration::from_secs(91 * 86_400)),
            (24, _) => server.slow_uploads(Duration::from_secs(random.u64(..40))),
            (25, _) => match random.u8(..4) {
                0 => server.lose_partials(),
                1 => server.cut_uploads_after(random.usize(..200_000)),
                _ => server.refuse_uploads(random.bool().then_some(503)),
            },
            // What it shows of a draft in Trash is deleted for good, a moment after it was read.
            (28..=29, _) if has(mailbox) => {
                let view = View {
                    mailbox_id: mailbox,
                    label_id: server.label(mailbox, LabelRole::Trash),
                };
                let rows = mac.store().rows(view, 0, 10).unwrap_or_default();
                let Some(row) = random.choice(&rows) else {
                    continue;
                };
                let thread = mac.store().thread(mailbox, row.thread_id).unwrap();
                let Some(shown) = thread.into_iter().next() else {
                    continue;
                };
                unwanted.insert(shown.snippet.clone());
                trashed.insert(shown.snippet);
                let wait = [0, 0, 200, 30_000][random.usize(..4)];
                tokio::time::sleep(Duration::from_millis(wait)).await;
                let writing = desks.iter().filter(|desk| desk.mac == at && desk.is_open);
                let writing = writing.map(|desk| desk.id).collect();
                let one = Unwanted {
                    message_id: shown.id,
                    draft: Some(shown.raw),
                };
                let _ = mac.engine.delete_forever(mailbox, vec![one], writing).await;
            }
            // One Mac moves a draft to Trash and deletes it for good, as another that has it open
            // goes on writing. Each may hear of the other at any point.
            (31..=32, _) if has(mailbox) => {
                let other = (at + 1) % macs.len();
                let label_id = server.label(mailbox, LabelRole::Drafts);
                let view = View {
                    mailbox_id: mailbox,
                    label_id,
                };
                let rows = mac.store().rows(view, 0, 10).unwrap_or_default();
                let Some(thread_id) = random.choice(&rows).map(|row| row.thread_id) else {
                    continue;
                };
                let message = mac.store().listed_message(view, thread_id);
                let Ok(Some(message)) = message else { continue };
                let Ok(opened) = macs[other].engine.open_draft(mailbox, message).await else {
                    continue;
                };
                let known = |d: &Desk| d.mac == other && d.id == opened.id;
                let n = desks.iter().position(known).unwrap_or_else(|| {
                    desks.push(Desk {
                        mac: other,
                        mailbox,
                        id: opened.id,
                        content: opened.content.clone(),
                        is_open: true,
                        begun: None,
                        first_files: Vec::new(),
                    });
                    desks.len() - 1
                });
                desks[n].is_open = true;
                let shown = |mac: &Mac| {
                    let thread_id = mac.store().thread_of(mailbox, message).unwrap()?;
                    let thread = mac.store().thread(mailbox, thread_id).unwrap();
                    thread.into_iter().find(|shown| shown.id == message)
                };
                let chosen = mac.store().outbox_position().unwrap();
                let Some(before) = shown(mac) else { continue };
                deleted.insert((at, before.snippet.clone()));
                let change = LabelChange {
                    message_ids: vec![message],
                    add: vec![server.label(mailbox, LabelRole::Trash)],
                    remove: vec![],
                };
                let moving = mac
                    .engine
                    .change_labels(mailbox, vec![change], Some(chosen));
                // A restore may take it away again before it is seen there.
                if moving.await.is_ok_and(|moved| moved.at.is_some()) {
                    trashed.insert(before.snippet);
                }
                let wait = [0, 200, 5_000][random.usize(..3)];
                tokio::time::sleep(Duration::from_millis(wait)).await;
                let Some(seen) = shown(mac) else { continue };
                unwanted.insert(seen.snippet.clone());
                trashed.insert(seen.snippet);

                texts += 1;
                let content = typed_at_random(&mut random, format!("{kind}{texts}"));
                let desk = &mut desks[n];
                let engine = &macs[other].engine;
                let writing = engine.write_draft(mailbox, desk.id, content.clone());
                writing.await.unwrap();
                macs[other]
                    .attach_files_for(mailbox, desk.id, &content.text)
                    .await;
                let before = std::mem::replace(&mut desk.content, content).text;
                returned.remove(&before);
                typed_over.push((other, before.clone(), desk.content.text.clone()));
                if let Some(begun) = &mut desk.begun {
                    begun.push(desk.content.text.clone());
                }
                superseded.insert(before);
                let _ = engine.save_draft(mailbox, desk.id).await;
                let wait = [0, 200, 5_000][random.usize(..3)];
                tokio::time::sleep(Duration::from_millis(wait)).await;

                let writing = desks.iter().filter(|desk| desk.mac == at && desk.is_open);
                let writing = writing.map(|desk| desk.id).collect();
                let one = Unwanted {
                    message_id: message,
                    draft: Some(seen.raw),
                };
                let deleting = mac.engine.delete_forever(mailbox, vec![one], writing);
                let _ = deleting.await;
            }
            // A window whose draft was begun in it closes with nothing in it. The draft may have
            // been deleted for good first, by this Mac, and gone on with.
            (30 | 33..=34, Some(n)) if desks[n].begun.is_some() => {
                let id = desks[n].id;
                if what.0 == 34 {
                    // Its last save often waits meanwhile.
                    server.cut_off_after(random.usize(..4));
                    texts += 1;
                    let content = typed_at_random(&mut random, format!("{kind}{texts}"));
                    let desk = &mut desks[n];
                    let writing = mac.engine.write_draft(desk.mailbox, id, content.clone());
                    writing.await.unwrap();
                    mac.attach_files_for(desk.mailbox, id, &content.text).await;
                    let before = std::mem::replace(&mut desk.content, content).text;
                    returned.remove(&before);
                    let after = desk.content.text.clone();
                    typed_over.push((at, before.clone(), after.clone()));
                    desk.begun.as_mut().unwrap().push(after);
                    superseded.insert(before);
                    let _ = mac.engine.save_draft(desk.mailbox, id).await;
                }
                let shown = |mac: &Mac| {
                    let state = mac.store().draft_state(desks[n].mailbox, id).unwrap()?;
                    let thread = mac.store().thread_of(desks[n].mailbox, state.message_id);
                    let thread = mac.store().thread(desks[n].mailbox, thread.unwrap()?);
                    let mut thread = thread.unwrap().into_iter();
                    thread.find(|shown| shown.id == state.message_id)
                };
                if what.0 != 30
                    && has(desks[n].mailbox)
                    && let Some(before) = shown(mac)
                {
                    let mailbox = desks[n].mailbox;
                    let chosen = mac.store().outbox_position().unwrap();
                    deleted.insert((at, before.snippet.clone()));
                    let change = LabelChange {
                        message_ids: vec![before.id],
                        add: vec![server.label(mailbox, LabelRole::Trash)],
                        remove: vec![],
                    };
                    let moving = mac
                        .engine
                        .change_labels(mailbox, vec![change], Some(chosen));
                    if moving.await.is_ok_and(|moved| moved.at.is_some()) {
                        trashed.insert(before.snippet);
                    }
                    if let Some(seen) = shown(mac) {
                        unwanted.insert(seen.snippet.clone());
                        trashed.insert(seen.snippet);
                        let one = Unwanted {
                            message_id: seen.id,
                            draft: Some(seen.raw),
                        };
                        let deleting = mac.engine.delete_forever(mailbox, vec![one], vec![id]);
                        let _ = deleting.await;
                    }
                }
                let desk = desks.remove(n);
                let store = mac.store();
                let state = store.draft_state(desk.mailbox, desk.id).unwrap();
                let is_there = has(desk.mailbox);
                let is_in_trash = state.is_some_and(|state| state.in_trash);
                for text in desk.begun.unwrap() {
                    // Nobody wants any of it, so none may come back.
                    superseded.insert(text.clone());
                    if is_in_trash || !is_there {
                        left_alone.insert(text.clone());
                    }
                    deleted.insert((at, text.clone()));
                    trashed.insert(text.clone());
                    unwanted.insert(text);
                }
                for file in store.draft_files(desk.mailbox, desk.id).unwrap() {
                    let removing = mac.engine.remove_file(desk.mailbox, desk.id, file.id);
                    removing.await.unwrap();
                }
                // A forward has nothing in it only with the files that it began with.
                for file in desk.first_files {
                    let restoring = mac.engine.restore_file(desk.mailbox, desk.id, file);
                    match restoring.await {
                        // They were let go, or the draft has been sent or has gone.
                        Ok(()) | Err(EngineError::NotFound) => {}
                        Err(other) => panic!("{other:?}"),
                    }
                }
                let emptied = mac.engine.delete_emptied_draft(desk.mailbox, desk.id);
                emptied.await.unwrap();
            }
            _ => {
                server.set_offline(false);
                mac.engine.sync_now();
            }
        }
        office.note_returned();
        office.check_places();
        office.check_lists();
        // Often part-way through what that began.
        let wait = [0, 0, 3, 200, 30_000][random.usize(..5)];
        tokio::time::sleep(Duration::from_millis(wait)).await;
        office.note_returned();
        office.check_places();
        office.check_lists();
    }

    for mailbox in hidden {
        server.return_mailbox(mailbox);
    }
    // First with no relaunch, which alone tries a save again that was rejected. Short of an hour in
    // all, since the server signs in only one of the Macs again.
    server.calm();
    for launches in 0..3 {
        if launches > 0 {
            for mac in &mut office.macs {
                mac.killed().await;
                mac.engine.start();
                tokio::time::sleep(Duration::from_secs(20)).await;
            }
        }
        for _ in 0..2 {
            for mac in &office.macs {
                mac.engine.refresh_mailboxes();
                mac.engine.sync_now();
                tokio::time::sleep(Duration::from_secs(20)).await;
            }
        }
        office.note_returned();
        office.check_places();
        office.check_lists();
        office.check_texts(launches == 2);
        office.check_trash();
        office.check_sent(is_restored);
    }

    office.check_asked(is_restored);
    let sent = office.sent_texts();

    let drafts = mailboxes.map(|mailbox| (mailbox, server.drafts(mailbox)));
    let drafts = HashMap::from(drafts);
    for desk in &office.desks {
        let Some(state) = office.state(desk) else {
            continue;
        };
        let said = drafts[&desk.mailbox].get(&state.message_id);
        let said = said.map(|raw| content(raw.as_bytes()));
        match state.place {
            // The server has it under Sent.
            DraftPlace::Server if said.is_none() && sent.contains(&desk.content.text) => {}
            DraftPlace::Server => assert_eq!(said.as_ref(), Some(&desk.content)),
            // Sending it dated it, so another Mac's is the same text in another raw message.
            DraftPlace::Replaced if office.times_asked(&desk.content.text) > 0 => {}
            DraftPlace::Replaced => assert_ne!(said.as_ref(), Some(&desk.content)),
            place => panic!("{:?} is still {place:?}", desk.content),
        }
    }
    let listed = |mac: &Mac| {
        let rows = mailboxes.map(|mailbox_id| {
            let label_id = server.label(mailbox_id, LabelRole::Drafts);
            let view = View {
                mailbox_id,
                label_id,
            };
            mac.store().rows(view, 0, 50).unwrap()
        });
        let rows = rows.into_iter().flatten();
        rows.map(|row| row.thread_id).collect::<HashSet<_>>()
    };
    for mac in &office.macs {
        assert_eq!(mac.unsent(), 0);
        // What nothing needs isn't kept.
        let mut needed: HashSet<Vec<u8>> = HashSet::new();
        for mailbox in mailboxes {
            for desk in &office.desks {
                let files = mac.store().draft_files(mailbox, desk.id).unwrap();
                for file in files {
                    let path = mac.store().file_path(mailbox, desk.id, file.id).unwrap();
                    needed.insert(std::fs::read(path.unwrap()).unwrap());
                }
            }
        }
        assert!(mac.kept_files() >= needed.len());
        assert_eq!(listed(mac), listed(&office.macs[0]));
    }
    let held = office.held();
    let unanswered = office.dropped_with_a_mailbox();
    let given_up = office.deletes_given_up();
    let kept = office.kept_by_a_rejection();
    let binned = office.binned_since_sent();
    for said in &held {
        let copies = held.iter().filter(|held| *held == said).count();
        let most = 1 + office.times_asked(&said.text);
        assert!(copies <= most, "{said:?}: {held:?}");
        // Nor does one stay beside what was typed over it, or once its draft was emptied, but for
        // one that a restore may have brought back, or whose save was dropped with its Mailbox: the
        // server may have taken it. Emptying may also have left it alone, or its delete may have
        // been given up.
        let is_left = office.superseded.contains(&said.text);
        let may_be = is_restored
            || unanswered.contains(&said.text)
            || given_up.contains(&said.text)
            || kept.contains(&said.text)
            || binned.contains(&said.text)
            || office.times_asked(&said.text) > 0
            || office.left_alone.contains(&said.text);
        assert!(!is_left || may_be, "{said:?}: {held:?}");
    }
}

/// Not a conflict: the second Mac typed over what it had read.
#[tokio::test(start_paused = true)]
async fn a_draft_gone_on_with_on_another_mac_stays_one() {
    let mac = Mac::new().await;
    let draft = Uuid::now_v7();
    mac.write_and_save(draft, "begun here").await;
    let message = mac.message(draft);
    let other = Mac::on(&mac.server, mac.mailbox).await;
    let opened = other.open(message).await;
    other.write_and_save(opened.id, "finished there").await;
    mac.idle_after(|| mac.engine.sync_now()).await;

    assert_eq!(mac.on_server(), ["finished there"]);
    assert!(mac.server.drafts(mac.mailbox).contains_key(&message));
    for mac in [&mac, &other] {
        assert_eq!(mac.listed(LabelRole::Drafts), ["About finished there"]);
        assert_eq!(mac.unsent(), 0);
    }
    assert_eq!(mac.place(draft), (DraftPlace::Replaced, true));
    assert_eq!(mac.open(message).await.content.text, "finished there");
}

/// Each upload stalls or meets a gateway's error, though everything else works.
#[tokio::test(start_paused = true)]
async fn new_mail_comes_though_every_upload_fails() {
    let gateway = || Ok(problem(502, "bad-gateway", None));
    let stalled = || Err(TransportError("the upload stopped moving".into()));
    for failure in [gateway(), stalled()] {
        let mac = Mac::new().await;
        let inbox = mac.server.label(mac.mailbox, LabelRole::Inbox);
        mac.server
            .deliver(mac.mailbox, "News", "ann@example.org", &[inbox]);
        mac.server.fail_next(is_put, failure);
        let draft = Uuid::now_v7();
        mac.write(draft, "text").await;
        let failed = mac.recorder.count(false);
        mac.save(draft).await;
        let recorder = &mac.recorder;
        recorder.until(|| recorder.count(false) > failed).await;

        assert_eq!(mac.listed(LabelRole::Inbox), ["News"]);
        assert_eq!(mac.on_server(), [""; 0]);
    }
}

/// The rest of the pass, such as pulling what else is new, is no reason to hold up a quit.
#[tokio::test(start_paused = true)]
async fn a_quit_waits_only_until_the_last_save_has_gone() {
    let mac = Mac::new().await;
    let (_arrived, _release) = mac.server.gate(to("/changes"));
    mac.write_and_save_offline("last words").await;
    let began = tokio::time::Instant::now();
    mac.engine.finish_saves().await;
    assert_eq!(began.elapsed().as_secs(), 0);
    assert_eq!(mac.on_server(), ["last words"]);
}

/// The last pass failed for a reason that waiting doesn't help, so the next save goes at once.
#[tokio::test(start_paused = true)]
async fn a_quit_waits_for_a_save_that_is_about_to_go() {
    let mac = Mac::new().await;
    let gone = || Ok(problem(400, "bad-request", None));
    mac.server.fail_next(to("/changes"), gone());
    mac.after(false, || mac.engine.sync_now()).await;
    mac.write_and_save_offline("last words").await;
    mac.engine.finish_saves().await;
    assert_eq!(mac.on_server(), ["last words"]);
}

/// The save after the rejected one was already waiting, written from it.
#[tokio::test(start_paused = true)]
async fn a_save_behind_one_the_server_rejects_is_no_conflict() {
    let mac = Mac::new().await;
    let draft = Uuid::now_v7();
    mac.write_and_save(draft, "first").await;
    let (arrived, release) = mac.server.gate(to("/actions"));
    mac.server.reject_next("too-large");
    for text in ["second", "third"] {
        mac.write(draft, text).await;
        mac.save(draft).await;
        if text == "second" {
            // On its way, so the next doesn't take its place.
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }
    arrived.await.unwrap();
    mac.idle_after(|| release.send(()).unwrap()).await;

    assert_eq!(mac.on_server(), ["third"]);
}

impl Mac {
    /// The server says which Mailboxes there are.
    async fn hear(&self) {
        self.idle_after(|| self.engine.refresh_mailboxes()).await;
    }

    fn stranded(&self) -> Vec<Uuid> {
        let stranded = self.store().stranded_drafts().unwrap();
        stranded.into_iter().map(|(_, draft)| draft.id).collect()
    }
}

/// The backup is from before the Mailbox was made, so this Mac has the only copy.
#[tokio::test(start_paused = true)]
async fn a_restore_that_loses_the_mailbox_strands_its_drafts() {
    let mut mac = Mac::new().await;
    let draft = Uuid::now_v7();
    mac.write_and_save(draft, "only here").await;
    mac.server.restore();
    mac.server.hide_mailbox(mac.mailbox);
    mac.hear().await;

    for _ in 0..2 {
        assert_eq!(mac.place(draft), (DraftPlace::Here, false));
        assert_eq!(mac.unsent(), 1);
        assert_eq!(mac.stranded(), [draft]);
        mac.killed().await;
        mac.idle_after(|| mac.engine.start()).await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_mailbox_that_returns_after_a_restore_gets_its_drafts_back() {
    for (relaunches, is_listed) in [(false, false), (true, false), (false, true), (true, true)] {
        let mut mac = Mac::new().await;
        let draft = Uuid::now_v7();
        let mut backup = mac.backup();
        if is_listed {
            mac.write_and_save(draft, "first").await;
            backup = mac.backup();
        }
        mac.write_and_save(draft, "second").await;
        mac.server.hide_mailbox(mac.mailbox);
        mac.hear().await;
        if relaunches {
            mac.killed().await;
            mac.idle_after(|| mac.engine.start()).await;
        }
        mac.server.return_mailbox(mac.mailbox);

        mac.restored_with(backup).await;

        let texts: &[&str] = if is_listed {
            &["first", "second"]
        } else {
            &["second"]
        };
        assert_eq!(mac.on_server(), texts);
        assert_eq!(mac.place(draft), (DraftPlace::Server, true));
        assert_eq!(mac.unsent(), 0);
    }
}

/// With no restore between, what is missing was deleted.
#[tokio::test(start_paused = true)]
async fn a_mailbox_that_returns_as_it_was_is_told_nothing() {
    let mut mac = Mac::new().await;
    let (kept, deleted) = (Uuid::now_v7(), Uuid::now_v7());
    mac.write_and_save(kept, "kept").await;
    mac.write_and_save(deleted, "deleted").await;
    let message = mac.message(deleted);
    mac.server.hide_mailbox(mac.mailbox);
    mac.hear().await;
    assert_eq!((mac.unsent(), mac.stranded().len()), (0, 0));
    mac.killed().await;
    mac.idle_after(|| mac.engine.start()).await;
    mac.server.return_mailbox(mac.mailbox);
    mac.server.delete(mac.mailbox, message);

    mac.hear().await;

    assert_eq!(mac.on_server(), ["kept"]);
    assert_eq!(mac.saves().len(), 2);
    assert_eq!(mac.place(kept).0, DraftPlace::Server);
    assert_eq!(mac.place(deleted), (DraftPlace::Replaced, false));
    assert_eq!((mac.unsent(), mac.stranded().len()), (0, 0));
}

/// The Labels are of one History and the Messages of the next.
#[tokio::test(start_paused = true)]
async fn a_restore_between_two_pages_loses_no_draft() {
    let mac = Mac::new().await;
    let draft = Uuid::now_v7();
    mac.write_and_save(draft, "first").await;
    let backup = mac.backup();
    mac.write_and_save(draft, "second").await;
    mac.server.expire_changes(mac.mailbox);
    mac.server.edit(mac.mailbox, |mailbox| {
        mailbox.oldest += 1;
        mailbox.summary.version += 1;
    });
    let (arrived, release) = mac.server.gate(to("/messages"));
    mac.engine.sync_now();
    arrived.await.unwrap();
    let release = async { release.send(()).unwrap() };
    tokio::join!(mac.restored_with(backup), release);

    assert_eq!(mac.on_server(), ["first", "second"]);
    assert_eq!(mac.place(draft).0, DraftPlace::Server);
}

/// Two windows came to write the same draft, since the server kept the first one's text as it.
#[tokio::test(start_paused = true)]
async fn two_windows_on_one_draft_each_keep_what_they_say() {
    let mac = Mac::new().await;
    let (draft, second, _) = mac.two_windows().await;

    mac.write_and_save_as(second, "in the second window").await;
    mac.write_and_save_as(draft, "in the first window").await;
    mac.go_online().await;

    let texts = ["in the first window", "in the second window", "theirs"];
    assert_eq!(mac.on_server(), texts);
}

/// Both saves are given up with the Mailbox. The first never reached the server.
#[tokio::test(start_paused = true)]
async fn a_draft_whose_saves_went_with_the_mailbox_is_written_from_what_the_server_has() {
    let mut mac = Mac::new().await;
    let draft = Uuid::now_v7();
    mac.write_and_save(draft, "first").await;
    let lost = Err(TransportError("lost".into()));
    mac.server.fail_next(to("/actions"), lost);
    mac.write(draft, "second").await;
    let failed = mac.recorder.count(false);
    mac.save(draft).await;
    let recorder = &mac.recorder;
    recorder.until(|| recorder.count(false) > failed).await;
    mac.server.set_offline(true);
    mac.write(draft, "third").await;
    mac.save(draft).await;
    assert_eq!(mac.unsent(), 2);
    mac.server.hide_mailbox(mac.mailbox);
    mac.server.set_offline(false);
    mac.hear().await;
    mac.server.return_mailbox(mac.mailbox);
    mac.hear().await;

    mac.killed().await;
    mac.idle_after(|| mac.engine.start()).await;

    assert_eq!(mac.on_server(), ["third"]);
}

/// An upload that never ends, in one of two Mailboxes.
#[tokio::test(start_paused = true)]
async fn nothing_but_the_draft_waits_for_an_upload() {
    let (server, mailbox) = server();
    let other = server.add_mailbox();
    let mac = Mac::on(&server, mailbox).await;
    let deliver = |mailbox, subject| {
        let inbox = server.label(mailbox, LabelRole::Inbox);
        server.deliver(mailbox, subject, "ann@example.org", &[inbox])
    };
    let mail = deliver(mailbox, "Old");
    mac.idle_after(|| mac.engine.sync_now()).await;
    let (arrived, release) = server.gate(is_put);
    let draft = Uuid::now_v7();
    mac.write(draft, "slow").await;
    mac.save(draft).await;
    arrived.await.unwrap();

    for mailbox in [mailbox, other] {
        deliver(mailbox, "News");
    }
    mac.engine.sync_now();
    let message = mac.message(draft);
    for id in [mail.id, message] {
        let starred = mac
            .engine
            .set_flag(mailbox, vec![id], Flag::Starred, true, None);
        starred.await.unwrap();
    }
    tokio::time::sleep(Duration::from_secs(5)).await;

    assert_eq!(mac.listed(LabelRole::Inbox), ["News", "Old"]);
    let inbox = View {
        mailbox_id: other,
        label_id: server.label(other, LabelRole::Inbox),
    };
    assert_eq!(mac.store().row_count(inbox).unwrap(), 1);
    assert_eq!(server.flags(mailbox, mail.id), [Flag::Starred]);
    mac.idle_after(|| release.send(()).unwrap()).await;
    assert_eq!(server.flags(mailbox, message), [Flag::Read, Flag::Starred]);
}

/// Each upload takes over a minute, and the person never stops for so long.
#[tokio::test(start_paused = true)]
async fn typing_on_during_a_slow_upload_still_gets_some_of_it_through() {
    let mac = Mac::new().await;
    let draft = Uuid::now_v7();
    mac.server.slow_uploads(Duration::from_secs(65));
    for n in 0..60 {
        mac.write(draft, &format!("text {n}")).await;
        mac.save(draft).await;
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
    assert!(mac.saves().len() >= 3, "{:?}", mac.saves().len());
    tokio::time::sleep(Duration::from_secs(300)).await;
    assert_eq!(mac.on_server(), ["text 59"]);
}

#[tokio::test(start_paused = true)]
async fn an_upload_that_keeps_failing_holds_back_only_its_draft() {
    let mac = Mac::new().await;
    let inbox = mac.server.label(mac.mailbox, LabelRole::Inbox);
    let mail = mac
        .server
        .deliver(mac.mailbox, "Old", "ann@example.org", &[inbox]);
    mac.idle_after(|| mac.engine.sync_now()).await;
    mac.server.refuse_uploads(Some(503));
    let draft = Uuid::now_v7();
    mac.write(draft, "stuck").await;
    mac.save(draft).await;
    tokio::time::sleep(Duration::from_secs(40)).await;
    let message = mac.message(draft);
    let set = |ids, set| {
        mac.engine
            .set_flag(mac.mailbox, ids, Flag::Starred, set, None)
    };
    set(vec![mail.id], true).await.unwrap();
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert_eq!(mac.server.flags(mac.mailbox, mail.id), [Flag::Starred]);

    // What shares an Action with the draft keeps its place behind that.
    mac.go_offline().await;
    set(vec![mail.id, message], false).await.unwrap();
    set(vec![message, mail.id], true).await.unwrap();
    set(vec![mail.id], false).await.unwrap();
    mac.server.set_offline(false);
    mac.engine.network_changed();
    tokio::time::sleep(Duration::from_secs(5)).await;
    mac.server.refuse_uploads(None);
    mac.idle_after(|| mac.engine.network_changed()).await;

    assert_eq!(mac.server.flags(mac.mailbox, mail.id), [] as [Flag; 0]);
    let flags = mac.server.flags(mac.mailbox, message);
    assert_eq!(flags, [Flag::Read, Flag::Starred]);
}

/// The link stops passing packets without going down.
#[tokio::test(start_paused = true)]
async fn quitting_ends_in_time_whatever_hangs() {
    let hangs: [fn(&Request) -> bool; 4] = [
        |r| r.method == Method::Head,
        is_put,
        |r| r.path.ends_with("/actions"),
        |r| r.path.ends_with("/changes"),
    ];
    for (n, hangs) in hangs.into_iter().enumerate() {
        let mut mac = Mac::new().await;
        let (arrived, _release) = mac.server.gate(hangs);
        let draft = Uuid::now_v7();
        mac.write(draft, "last words").await;
        mac.save(draft).await;
        let began = tokio::time::Instant::now();
        let quit = async {
            arrived.await.unwrap();
            mac.engine.finish_saves().await;
            mac.engine.stop().await;
        };
        let quit = tokio::time::timeout(Duration::from_secs(600), quit).await;
        assert!(quit.is_ok(), "{n} never ends");
        assert!(
            began.elapsed() < Duration::from_secs(4),
            "{n}: {:?}",
            began.elapsed()
        );
        mac.killed().await;
        mac.idle_after(|| mac.engine.start()).await;
        assert_eq!(mac.on_server(), ["last words"]);
    }
}

#[tokio::test(start_paused = true)]
async fn new_mail_comes_though_a_save_is_never_answered() {
    let mac = Mac::new().await;
    let inbox = mac.server.label(mac.mailbox, LabelRole::Inbox);
    mac.server
        .deliver(mac.mailbox, "News", "ann@example.org", &[inbox]);
    let silence = Err(TransportError("timed out".into()));
    mac.server.fail_next(to("/actions"), silence);
    let draft = Uuid::now_v7();
    mac.write(draft, "text").await;
    let failed = mac.recorder.count(false);
    mac.save(draft).await;
    let recorder = &mac.recorder;
    recorder.until(|| recorder.count(false) > failed).await;
    assert_eq!(mac.listed(LabelRole::Inbox), ["News"]);
}

impl Mac {
    /// What the Labels with no role are called here, and on the server.
    fn label_names(&self) -> [Vec<String>; 2] {
        let names = |labels: Vec<Label>| {
            let mut names: Vec<String> = labels
                .into_iter()
                .filter(|label| label.role.is_none())
                .map(|label| label.name)
                .collect();
            names.sort();
            names
        };
        [
            names(self.store().labels(self.mailbox).unwrap()),
            names(copy_of(&self.server, self.mailbox).labels),
        ]
    }

    async fn put_on(&self, message: Uuid, label: Uuid) {
        let change = LabelChange {
            message_ids: vec![message],
            add: vec![label],
            remove: vec![],
        };
        let changed = self
            .engine
            .change_labels(self.mailbox, vec![change], None)
            .await;
        assert_eq!(changed.unwrap().changes.len(), 1);
    }

    fn deliver(&self, subject: &str) -> Uuid {
        let inbox = self.server.label(self.mailbox, LabelRole::Inbox);
        let mail = self
            .server
            .deliver(self.mailbox, subject, "ann@example.org", &[inbox]);
        mail.id
    }
}

/// Each names a Label that another change, held behind the draft's upload, touches or frees the
/// name of.
#[tokio::test(start_paused = true)]
async fn changes_to_labels_keep_their_order_behind_a_save() {
    let mac = Mac::new().await;
    let (server, mailbox) = (&mac.server, mac.mailbox);
    let work = server.add_label(mailbox, "Work");
    let nested = server.add_label(mailbox, "Work/B");
    let clients = server.add_label(mailbox, "Clients");
    mac.idle_after(|| mac.engine.sync_now()).await;
    server.refuse_uploads(Some(503));
    let draft = Uuid::now_v7();
    mac.write(draft, "waits").await;
    mac.save(draft).await;
    mac.put_on(mac.message(draft), work).await;
    let rename = |label, name: &str| mac.engine.rename_label(mailbox, label, name.into());
    rename(work, "Job").await.unwrap();
    rename(nested, "Job/C").await.unwrap();
    rename(clients, "Work").await.unwrap();
    mac.engine.delete_label(mailbox, work).await.unwrap();
    let again = mac.engine.create_label(mailbox, "Job".into());
    again.await.unwrap();
    tokio::time::sleep(Duration::from_secs(5)).await;
    server.refuse_uploads(None);
    mac.idle_after(|| mac.engine.sync_now()).await;

    let names = ["Job", "Job/C", "Work"].map(String::from).to_vec();
    assert_eq!(mac.label_names(), [names.clone(), names]);
    assert_eq!(*mac.recorder.dropped.lock().unwrap(), 0);
}

/// Mail left with no Label goes to the Inbox, so it matters which of the two is first.
#[tokio::test(start_paused = true)]
async fn a_label_goes_after_what_was_put_on_its_mail_before() {
    let mac = Mac::new().await;
    let (server, mailbox) = (&mac.server, mac.mailbox);
    let [only, other] = ["Only", "Other"].map(|name| server.add_label(mailbox, name));
    let mail = server
        .deliver(mailbox, "Filed", "ann@example.org", &[only])
        .id;
    mac.idle_after(|| mac.engine.sync_now()).await;
    server.refuse_uploads(Some(503));
    let draft = Uuid::now_v7();
    mac.write(draft, "waits").await;
    mac.save(draft).await;
    let both = LabelChange {
        message_ids: vec![mac.message(draft), mail],
        add: vec![other],
        remove: vec![],
    };
    let changed = mac.engine.change_labels(mailbox, vec![both], None).await;
    changed.unwrap();
    mac.engine.delete_label(mailbox, only).await.unwrap();
    tokio::time::sleep(Duration::from_secs(5)).await;
    server.refuse_uploads(None);
    mac.idle_after(|| mac.engine.sync_now()).await;

    assert_eq!(server.labels(mailbox, mail), [other]);
}

#[tokio::test(start_paused = true)]
async fn deleting_a_draft_that_waits_holds_up_no_other_delete() {
    let mac = Mac::new().await;
    let mail = mac.deliver("Old");
    mac.idle_after(|| mac.engine.sync_now()).await;
    mac.server.refuse_uploads(Some(503));
    let draft = Uuid::now_v7();
    mac.write(draft, "unwanted").await;
    mac.save(draft).await;
    let trash = mac.server.label(mac.mailbox, LabelRole::Trash);
    mac.put_on(mac.message(draft), trash).await;
    mac.put_on(mail, trash).await;
    tokio::time::sleep(Duration::from_secs(5)).await;

    assert!(mac.server.labels(mac.mailbox, mail).contains(&trash));
}

/// The store takes no write that begins an upload, as when the disk is full.
#[tokio::test(start_paused = true)]
async fn an_upload_that_cant_be_begun_is_tried_again_after_a_wait() {
    for has_failed_before in [false, true] {
        let mac = Mac::new().await;
        let draft = Uuid::now_v7();
        mac.write(draft, "text").await;
        if has_failed_before {
            mac.server.refuse_uploads(Some(503));
            mac.save(draft).await;
            tokio::time::sleep(Duration::from_millis(500)).await;
            mac.server.refuse_uploads(None);
        }
        let store = mac.dir.path().join("engine").join("store.sqlite");
        let store = rusqlite::Connection::open(store).unwrap();
        let full = "CREATE TRIGGER full BEFORE UPDATE OF tried ON outbox_drafts
                    BEGIN SELECT raise(FAIL, 'disk full'); END";
        store.execute_batch(full).unwrap();
        mac.save(draft).await;
        tokio::time::sleep(Duration::from_secs(60)).await;

        let last = mac.recorder.statuses.lock().unwrap().last().cloned();
        assert!(
            matches!(last, Some(SyncStatus::DraftsWaiting { .. })),
            "{last:?}"
        );
        let logs = mac.recorder.logs.lock().unwrap().join("\n");
        let tries = logs.matches("couldn't").count();
        assert!((1..10).contains(&tries), "{tries}");
        store.execute_batch("DROP TRIGGER full").unwrap();
        tokio::time::sleep(Duration::from_secs(300)).await;
        assert_eq!(mac.on_server(), ["text"]);
        let last = mac.recorder.statuses.lock().unwrap().last().cloned();
        assert_eq!(last, Some(SyncStatus::Idle));
    }
}

/// It is uploaded, but the server fails as it applies the save, or never says.
#[tokio::test(start_paused = true)]
async fn a_save_the_server_cant_apply_holds_up_nothing_else() {
    for (after, answer) in [(0, Some((500, None))), (60, None)] {
        let (server, mailbox) = server();
        let other = server.add_mailbox();
        let mac = Mac::on(&server, mailbox).await;
        let mail = mac.deliver("Old");
        mac.idle_after(|| mac.engine.sync_now()).await;
        server.fail_always(saves, Duration::from_secs(after), answer);
        let draft = Uuid::now_v7();
        mac.write(draft, "stuck").await;
        mac.save(draft).await;
        tokio::time::sleep(Duration::from_secs(1)).await;

        let inbox = server.label(other, LabelRole::Inbox);
        server.deliver(other, "News", "ann@example.org", &[inbox]);
        let starred = mac
            .engine
            .set_flag(mailbox, vec![mail], Flag::Starred, true, None);
        starred.await.unwrap();
        mac.engine.sync_now();
        tokio::time::sleep(Duration::from_secs(5)).await;

        assert_eq!(server.flags(mailbox, mail), [Flag::Starred]);
        let inbox = View {
            mailbox_id: other,
            label_id: inbox,
        };
        assert_eq!(mac.store().row_count(inbox).unwrap(), 1);
        server.recover();
        tokio::time::sleep(Duration::from_secs(400)).await;
        assert_eq!(mac.on_server(), ["stuck"]);
    }
}

#[tokio::test(start_paused = true)]
async fn a_quit_waits_for_a_save_though_another_has_failed() {
    let mac = Mac::new().await;
    mac.server.refuse_uploads(Some(503));
    mac.write_and_save_offline("stuck").await;
    tokio::time::sleep(Duration::from_secs(40)).await;
    mac.server.refuse_uploads(None);
    mac.write_and_save_offline("last words").await;
    let began = tokio::time::Instant::now();
    mac.engine.finish_saves().await;
    mac.engine.stop().await;

    assert_eq!(mac.on_server(), ["last words"]);
    assert_eq!(began.elapsed().as_secs(), 0, "not for the one that waits");
}

#[tokio::test(start_paused = true)]
async fn retry_after_holds_every_upload_and_asks_nothing_else() {
    let mac = Mac::new().await;
    mac.go_offline().await;
    for text in ["one", "two", "three"] {
        mac.write_and_save_offline(text).await;
    }
    let is_head = |r: &Request| r.method == Method::Head;
    mac.server
        .fail_always(is_head, Duration::from_secs(1), Some((429, Some(120))));
    let before = mac.uploads(Method::Head);
    mac.server.set_offline(false);
    mac.engine.network_changed();
    // The pass beside the upload is over before that is answered.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let asked = mac.server.requests().len();
    tokio::time::sleep(Duration::from_secs(100)).await;

    assert_eq!(mac.uploads(Method::Head), before + 1);
    assert_eq!(mac.server.requests().len(), asked);
    let last = mac.recorder.statuses.lock().unwrap().last().cloned();
    assert!(
        matches!(last, Some(SyncStatus::DraftsWaiting { .. })),
        "{last:?}"
    );
    mac.server.recover();
    tokio::time::sleep(Duration::from_secs(60)).await;
    assert_eq!(mac.on_server(), ["one", "three", "two"]);
}

/// A Mac whose Actions go in the order they were taken, or one whose saves are slow and fail. The
/// same is done on both.
struct World {
    mac: Mac,
    mail: Vec<Uuid>,
    drafts: Vec<Uuid>,
    /// What each change of Labels did, for an undo.
    done: Vec<Vec<LabelChange>>,
}

/// One thing a person does. Labels go by name, since each Mac gives them IDs of its own.
#[derive(Clone, Debug)]
enum Deed {
    Write(usize, String),
    Flag(Vec<usize>, Flag, bool),
    /// The Labels put on and taken off.
    File(Vec<usize>, Vec<String>, Vec<String>),
    /// Those of them in Trash are deleted for good.
    DeleteForever(Vec<usize>),
    Undo,
    Create(String),
    Rename(String, String),
    Delete(String),
}

impl World {
    async fn new() -> World {
        let mac = Mac::new().await;
        for name in ["A", "A/x", "B"] {
            mac.server.add_label(mac.mailbox, name);
        }
        let mail = ["one", "two", "three", "four"].map(|subject| mac.deliver(subject));
        mac.idle_after(|| mac.engine.sync_now()).await;
        World {
            mac,
            mail: mail.to_vec(),
            drafts: Vec::new(),
            done: Vec::new(),
        }
    }

    /// The Messages with these numbers: the mail, then the drafts.
    fn messages(&self, numbers: &[usize]) -> Vec<Uuid> {
        let drafts = self.drafts.iter().map(|draft| self.mac.message(*draft));
        let all: Vec<Uuid> = self.mail.iter().copied().chain(drafts).collect();
        numbers.iter().map(|n| all[*n]).collect()
    }

    fn label(&self, name: &str) -> Option<Uuid> {
        let labels = self.mac.store().labels(self.mac.mailbox).unwrap();
        let mut labels = labels.into_iter();
        labels.find(|label| label.name == name).map(|l| l.id)
    }

    /// Does it, and returns whether that could be done.
    async fn act(&mut self, deed: &Deed) -> bool {
        let mailbox = self.mac.mailbox;
        let engine = &self.mac.engine;
        match deed {
            Deed::Write(n, text) => {
                if *n == self.drafts.len() {
                    self.drafts.push(Uuid::now_v7());
                }
                let content = typed(text);
                let written = engine.write_draft(mailbox, self.drafts[*n], content).await;
                written.is_ok() && engine.save_draft(mailbox, self.drafts[*n]).await.is_ok()
            }
            Deed::Flag(on, flag, set) => {
                let set = engine.set_flag(mailbox, self.messages(on), *flag, *set, None);
                set.await.is_ok()
            }
            Deed::File(on, add, remove) => {
                let ids = |names: &[String]| names.iter().filter_map(|n| self.label(n)).collect();
                let change = LabelChange {
                    message_ids: self.messages(on),
                    add: ids(add),
                    remove: ids(remove),
                };
                let changed = engine.change_labels(mailbox, vec![change], None).await;
                let is_ok = changed.is_ok();
                self.done.push(changed.unwrap_or_default().changes);
                is_ok
            }
            Deed::DeleteForever(on) => {
                let unwanted = self.mac.unwanted(&self.messages(on));
                // Which Message an undo without `as_of` is for isn't known once a draft is another.
                self.done.clear();
                let deleted = engine.delete_forever(mailbox, unwanted, self.drafts.clone());
                deleted.await.is_ok()
            }
            Deed::Undo => {
                let Some(done) = self.done.pop() else {
                    return false;
                };
                let undo = |change: LabelChange| LabelChange {
                    message_ids: change.message_ids,
                    add: change.remove,
                    remove: change.add,
                };
                let undone = done.into_iter().rev().map(undo).collect();
                engine.change_labels(mailbox, undone, None).await.is_ok()
            }
            Deed::Create(name) => engine.create_label(mailbox, name.clone()).await.is_ok(),
            Deed::Rename(from, to) => {
                let label = self.label(from).unwrap();
                engine
                    .rename_label(mailbox, label, to.clone())
                    .await
                    .is_ok()
            }
            Deed::Delete(name) => {
                let label = self.label(name).unwrap();
                engine.delete_label(mailbox, label).await.is_ok()
            }
        }
    }

    /// The Labels' names, and each Message's Labels and Flags, from these.
    fn described(&self, labels: Vec<Label>, messages: Vec<Option<Message>>) -> Vec<Vec<String>> {
        let name = |id: &Uuid| labels.iter().find(|l| l.id == *id).map(|l| l.name.clone());
        let mut names: Vec<String> = labels.iter().map(|l| l.name.clone()).collect();
        names.sort();
        let messages = messages.into_iter().map(|message| {
            let Some(message) = message else {
                return vec!["none".into()];
            };
            let mut said: Vec<String> = message.labels.iter().filter_map(name).collect();
            said.extend(message.flags.iter().map(|flag| format!("{flag:?}")));
            said.sort();
            said.push(message.subject);
            said
        });
        [names].into_iter().chain(messages).collect()
    }

    fn all(&self) -> Vec<Uuid> {
        let numbers: Vec<usize> = (0..self.mail.len() + self.drafts.len()).collect();
        self.messages(&numbers)
    }

    /// What the Mac shows. A sync may write between any two reads, so all are read again until they
    /// say the same twice.
    fn shown(&self) -> Vec<Vec<String>> {
        let (store, mailbox) = (self.mac.store(), self.mac.mailbox);
        let read = || {
            let messages = self.all().into_iter().map(|id| {
                let thread = store.thread_of(mailbox, id).unwrap()?;
                let thread = store.thread(mailbox, thread).unwrap();
                thread.into_iter().find(|message| message.id == id)
            });
            let messages = messages.collect();
            self.described(store.labels(mailbox).unwrap(), messages)
        };
        let mut shown = read();
        loop {
            let again = read();
            if again == shown {
                return shown;
            }
            shown = again;
        }
    }

    fn on_server(&self) -> Vec<Vec<String>> {
        let held = copy_of(&self.mac.server, self.mac.mailbox);
        let messages = self.all().into_iter();
        let messages = messages.map(|id| held.messages.iter().find(|m| m.id == id).cloned());
        let messages = messages.collect();
        self.described(held.labels, messages)
    }
}

fn some_deed(random: &mut fastrand::Rng, strict: &World, texts: usize) -> Deed {
    const NAMES: [&str; 6] = ["A", "A/x", "B", "B/x", "C", "a"];
    let name = |random: &mut fastrand::Rng| random.choice(NAMES).unwrap().to_string();
    let drafts = strict.drafts.len();
    let all = strict.mail.len() + drafts;
    // Drafts more often than the rest, since they are what waits.
    let mut on: Vec<usize> = (0..random.usize(1..3))
        .map(|_| match drafts {
            0 => random.usize(..all),
            _ if random.bool() => all - 1 - random.usize(..drafts),
            _ => random.usize(..all),
        })
        .collect();
    on.sort();
    on.dedup();
    let labels = strict.mac.store().labels(strict.mac.mailbox).unwrap();
    let (system, made): (Vec<Label>, Vec<Label>) =
        labels.into_iter().partition(|label| label.role.is_some());
    let made: Vec<String> = made.into_iter().map(|label| label.name).collect();
    // A draft moved out of Drafts would be saved as another.
    let drafts_label = strict
        .mac
        .server
        .label(strict.mac.mailbox, LabelRole::Drafts);
    let system: Vec<String> = system
        .into_iter()
        .filter(|label| label.id != drafts_label)
        .map(|label| label.name)
        .collect();
    let some = |random: &mut fastrand::Rng| {
        let from = if random.u8(..4) > 0 { &made } else { &system };
        random.choice(from).cloned().into_iter().collect::<Vec<_>>()
    };
    match random.u8(..18) {
        16 => Deed::File(on, vec!["Trash".into()], vec![]),
        17 => Deed::DeleteForever((0..all).collect()),
        0..=2 => {
            let n = random.usize(..=drafts.min(2));
            Deed::Write(n, format!("text {texts}"))
        }
        3..=4 => {
            let flag = *random.choice(&[Flag::Read, Flag::Starred]).unwrap();
            Deed::Flag(on, flag, random.bool())
        }
        5..=8 => {
            // Often out of the Inbox, so that some mail has one Label alone.
            let mut remove = some(random);
            if random.bool() {
                remove.push("Inbox".into());
            }
            Deed::File(on, some(random), remove)
        }
        9 => Deed::Undo,
        10..=11 => Deed::Create(name(random)),
        12..=13 if !made.is_empty() => {
            Deed::Rename(random.choice(&made).unwrap().clone(), name(random))
        }
        _ if !made.is_empty() => Deed::Delete(random.choice(&made).unwrap().clone()),
        _ => Deed::Create(name(random)),
    }
}

/// What people do ends the same however the saves of drafts fare: slow, failing, or cut off with
/// the network. `POSTHOUSE_ORDER_SEEDS` says which runs.
#[tokio::test(start_paused = true)]
async fn whatever_passes_a_save_that_waits_the_end_is_the_same() {
    let seeds = std::env::var("POSTHOUSE_ORDER_SEEDS").unwrap_or("0..60".into());
    let (from, to) = seeds.split_once("..").unwrap();
    for seed in from.parse().unwrap()..to.parse().unwrap() {
        println!("order seed {seed}");
        let mut random = fastrand::Rng::with_seed(seed);
        let (mut strict, mut troubled) = (World::new().await, World::new().await);
        if random.bool() {
            troubled.mac.server.refuse_uploads(Some(503));
        }
        for texts in 0..random.usize(5..30) {
            let server = &troubled.mac.server;
            match random.u8(..8) {
                0 => server.slow_uploads(Duration::from_secs(random.u64(..90))),
                1 => server.refuse_uploads(random.choice([None, Some(503), Some(500)]).unwrap()),
                2 => {
                    let after = Duration::from_secs(random.u64(..60));
                    let answer = random.choice([None, Some((500, None)), Some((503, Some(20)))]);
                    server.fail_always(saves, after, answer.unwrap());
                }
                3 => server.recover(),
                4 => server.set_offline(random.bool()),
                5 => server.lose_next_results(),
                _ => {}
            }
            let deed = some_deed(&mut random, &strict, texts);
            println!("{deed:?}");
            let idles = strict.mac.recorder.count(true);
            let could = strict.act(&deed).await;
            if strict.mac.unsent() > 0 {
                let recorder = &strict.mac.recorder;
                let mac = &strict.mac;
                let is_over = || recorder.count(true) > idles && mac.unsent() == 0;
                recorder.until(is_over).await;
            }
            assert_eq!(troubled.act(&deed).await, could);
            assert_eq!(troubled.shown(), strict.shown(), "as the Mac shows it");
            let wait = [0, 0, 1, 1000, 30_000][random.usize(..5)];
            tokio::time::sleep(Duration::from_millis(wait)).await;
        }
        let server = &troubled.mac.server;
        server.recover();
        server.refuse_uploads(None);
        server.slow_uploads(Duration::ZERO);
        server.set_offline(false);
        for _ in 0..2 {
            troubled.mac.engine.sync_now();
            tokio::time::sleep(Duration::from_secs(100)).await;
            troubled.mac.server.set_offline(false);
        }
        assert_eq!(troubled.mac.unsent(), 0);
        assert_eq!(troubled.on_server(), strict.on_server(), "on the server");
        assert_eq!(troubled.shown(), strict.on_server(), "on the Mac");
        let dropped = |world: &World| *world.mac.recorder.dropped.lock().unwrap();
        assert_eq!((dropped(&strict), dropped(&troubled)), (0, 0));
    }
}

/// A restore, and then a Resync that keeps failing. Until it works no save can go.
#[tokio::test(start_paused = true)]
async fn a_save_that_failed_before_a_restore_waits_quietly_for_the_resync() {
    let mac = Mac::new().await;
    mac.server.refuse_uploads(Some(503));
    mac.write_and_save_offline("patient").await;
    tokio::time::sleep(Duration::from_secs(5)).await;
    mac.server.restore();
    mac.server
        .fail_always(to("/labels"), Duration::ZERO, Some((503, None)));
    mac.engine.refresh_mailboxes();
    tokio::time::sleep(Duration::from_secs(600)).await;
    mac.server.calm();
    mac.idle_after(|| mac.engine.sync_now()).await;

    assert_eq!(mac.on_server(), ["patient"]);
}

/// The server took the save, and was restored before its answer came.
#[tokio::test(start_paused = true)]
async fn an_answer_from_before_a_restore_is_not_believed() {
    let mac = Mac::new().await;
    let draft = Uuid::now_v7();
    mac.write_and_save(draft, "first").await;
    let backup = mac.backup();
    let (answered, release) = mac.server.gate_answer(saves);
    mac.write(draft, "second").await;
    mac.save(draft).await;
    answered.await.unwrap();
    mac.server.restore();
    mac.server.edit(mac.mailbox, |mailbox| {
        mailbox.messages = backup;
        mailbox.acted.clear();
    });
    mac.engine.refresh_mailboxes();
    tokio::time::sleep(Duration::from_secs(5)).await;
    mac.idle_after(|| release.send(()).unwrap()).await;

    assert_eq!(mac.on_server(), ["second"]);
    assert_eq!(mac.place(draft), (DraftPlace::Server, true));
}

/// The opposite of what a change of Labels did.
fn opposite(changes: &[LabelChange]) -> Vec<LabelChange> {
    let opposite = |change: &LabelChange| LabelChange {
        message_ids: change.message_ids.clone(),
        add: change.remove.clone(),
        remove: change.add.clone(),
    };
    changes.iter().map(opposite).collect()
}

/// Undo and redo, once another Mac has gone on with the draft that this one was writing.
impl Mac {
    /// A draft both Macs had, which another has changed since and this one has saved with nobody to
    /// tell. Returns it, and the Message that is now the other Mac's.
    async fn torn(&self) -> (Uuid, Uuid) {
        let draft = Uuid::now_v7();
        self.write_and_save(draft, "start").await;
        let original = self.message(draft);
        self.go_offline().await;
        self.save_elsewhere(original, "theirs");
        self.write(draft, "mine").await;
        self.save(draft).await;
        (draft, original)
    }

    async fn change(&self, changes: Vec<LabelChange>, as_of: Option<Position>) -> LabelsDone {
        let done = self.engine.change_labels(self.mailbox, changes, as_of);
        done.await.unwrap()
    }

    /// As the list does.
    async fn delete(&self, message_ids: Vec<Uuid>) -> LabelsDone {
        let change = LabelChange {
            message_ids,
            add: vec![self.server.label(self.mailbox, LabelRole::Trash)],
            remove: vec![],
        };
        self.change(vec![change], None).await
    }

    async fn undo(&self, done: &LabelsDone) {
        self.change(opposite(&done.changes), done.at).await;
        self.settle().await;
    }

    async fn redo(&self, done: &LabelsDone) {
        self.change(done.changes.clone(), done.at).await;
        self.settle().await;
    }

    async fn star(&self, message: Uuid, set: bool, as_of: Option<Position>) -> FlagDone {
        let ids = vec![message];
        let flag = Flag::Starred;
        let done = self
            .engine
            .set_flag(self.mailbox, ids, flag, set, as_of)
            .await;
        done.unwrap()
    }

    /// Long enough for all that waits to go, and its answers to come.
    async fn settle(&self) {
        tokio::time::sleep(Duration::from_secs(5)).await;
    }

    fn held(&self, message: Uuid) -> Message {
        let mut held = copy_of(&self.server, self.mailbox).messages.into_iter();
        held.find(|held| held.id == message).unwrap()
    }

    /// The draft on the server that says this.
    fn saying(&self, text: &str) -> Uuid {
        let drafts = self.server.drafts(self.mailbox);
        let mut drafts = drafts.into_iter();
        drafts.find(|(_, raw)| read(raw).text == text).unwrap().0
    }

    /// Whether the Message is in Trash, which the Mac and the server agree on.
    fn is_in_trash(&self, message: Uuid) -> bool {
        let trash = self.server.label(self.mailbox, LabelRole::Trash);
        let shown = self.shown(message).labels.contains(&trash);
        assert_eq!(self.held(message).labels.contains(&trash), shown);
        shown
    }

    fn is_starred(&self, message: Uuid) -> bool {
        let shown = self.shown(message).flags.contains(&Flag::Starred);
        let held = self.held(message).flags.contains(&Flag::Starred);
        assert_eq!(held, shown);
        shown
    }
}

/// The window has closed by the time that the server answers, so nothing is left of what it held.
#[tokio::test(start_paused = true)]
async fn undoing_the_delete_of_a_draft_follows_the_copy_the_server_kept() {
    for from_its_window in [true, false] {
        let mac = Mac::new().await;
        let (draft, original) = mac.torn().await;
        let theirs = mac.held(original);
        let deleted = if from_its_window {
            let deleted = mac.engine.trash_draft(mac.mailbox, draft, None).await;
            deleted.unwrap()
        } else {
            mac.delete(vec![original]).await
        };
        let discarded = mac.engine.discard_draft(mac.mailbox, draft);
        discarded.await.unwrap();
        mac.go_online().await;
        let copy = mac.saying("mine");
        assert!(mac.is_in_trash(copy));

        mac.undo(&deleted).await;
        assert!(!mac.is_in_trash(copy), "this Mac's is out of Trash");
        assert_eq!(mac.held(original), theirs);

        mac.redo(&deleted).await;
        assert!(mac.is_in_trash(copy));
        assert_eq!(mac.held(original), theirs, "the other's never changes");
    }
}

#[tokio::test(start_paused = true)]
async fn undoing_a_star_follows_the_copy_the_server_kept() {
    let mac = Mac::new().await;
    let (_, original) = mac.torn().await;
    let theirs = mac.held(original);
    let starred = mac.star(original, true, None).await;
    mac.go_online().await;
    let copy = mac.saying("mine");
    assert!(mac.is_starred(copy));

    mac.star(original, false, starred.at).await;
    mac.settle().await;
    assert!(!mac.is_starred(copy));

    mac.star(original, true, starred.at).await;
    mac.settle().await;
    assert!(mac.is_starred(copy));
    assert_eq!(mac.held(original), theirs);
}

/// It was made to the draft both Macs had, which is the other's by now. The undo is for that one
/// though it is made after the save, whether or not the server has answered that.
#[tokio::test(start_paused = true)]
async fn undoing_what_was_done_before_the_save_stays_with_the_first_message() {
    for is_answered in [true, false] {
        let mac = Mac::new().await;
        let draft = Uuid::now_v7();
        mac.write_and_save(draft, "start").await;
        let original = mac.message(draft);
        let starred = mac.star(original, true, None).await;
        mac.settle().await;
        mac.go_offline().await;
        mac.save_elsewhere(original, "theirs");
        mac.write(draft, "mine").await;
        mac.save(draft).await;
        if is_answered {
            mac.go_online().await;
        }

        mac.star(original, false, starred.at).await;
        if !is_answered {
            mac.go_online().await;
        }
        mac.settle().await;
        assert!(!mac.is_starred(original), "answered: {is_answered}");
        let copy = mac.held(mac.saying("mine"));

        mac.star(original, true, starred.at).await;
        mac.settle().await;
        assert!(mac.is_starred(original));
        assert_eq!(mac.held(copy.id), copy);
    }
}

#[tokio::test(start_paused = true)]
async fn what_is_done_to_the_other_macs_draft_and_undone_is_for_that_one() {
    let mac = Mac::new().await;
    let (_, original) = mac.torn().await;
    mac.delete(vec![original]).await;
    mac.go_online().await;
    let copy = mac.held(mac.saying("mine"));

    let deleted = mac.delete(vec![original]).await;
    let starred = mac.star(original, true, None).await;
    mac.settle().await;
    assert!(mac.is_in_trash(original) && mac.is_starred(original));

    mac.star(original, false, starred.at).await;
    mac.undo(&deleted).await;
    assert!(!mac.is_in_trash(original) && !mac.is_starred(original));
    mac.redo(&deleted).await;
    assert!(mac.is_in_trash(original));
    assert_eq!(mac.held(copy.id), copy, "this Mac's never changes");
}

#[tokio::test(start_paused = true)]
async fn an_answer_between_an_undo_and_its_redo_changes_what_the_redo_is_for() {
    let mac = Mac::new().await;
    let (_, original) = mac.torn().await;
    let theirs = mac.held(original);
    let deleted = mac.delete(vec![original]).await;
    mac.change(opposite(&deleted.changes), deleted.at).await;
    mac.go_online().await;
    let copy = mac.saying("mine");
    assert!(!mac.is_in_trash(copy));

    mac.redo(&deleted).await;
    assert!(mac.is_in_trash(copy));
    mac.undo(&deleted).await;
    assert!(!mac.is_in_trash(copy));
    assert_eq!(mac.held(original), theirs);
}

/// The other Mac changes the copy too, before the next save of it gets there.
#[tokio::test(start_paused = true)]
async fn an_undo_follows_a_draft_kept_as_another_twice() {
    let mac = Mac::new().await;
    let draft = Uuid::now_v7();
    mac.write_and_save(draft, "start").await;
    let original = mac.message(draft);
    mac.save_elsewhere(original, "theirs");
    let (answered, release) = mac.server.gate_answer(saves);
    mac.write(draft, "mine").await;
    mac.save(draft).await;
    answered.await.unwrap();
    let first = mac.saying("mine");
    mac.write(draft, "mine, longer").await;
    mac.save(draft).await;
    let deleted = mac.delete(vec![original]).await;
    mac.save_elsewhere(first, "theirs too");
    mac.idle_after(|| release.send(()).unwrap()).await;
    mac.settle().await;
    let second = mac.saying("mine, longer");
    assert!(![original, first].contains(&second));
    assert!(mac.is_in_trash(second));
    let theirs = [original, first].map(|id| mac.held(id));

    let now = mac
        .store()
        .messages_now(mac.mailbox, &[original], deleted.at.unwrap());
    assert_eq!(now.unwrap(), [second]);
    mac.undo(&deleted).await;
    assert!(!mac.is_in_trash(second));
    mac.redo(&deleted).await;
    assert!(mac.is_in_trash(second));
    assert_eq!([original, first].map(|id| mac.held(id)), theirs);
}

#[tokio::test(start_paused = true)]
async fn an_undo_for_several_messages_follows_the_one_that_is_a_draft() {
    let mac = Mac::new().await;
    let mail = [mac.deliver("one"), mac.deliver("two")];
    mac.idle_after(|| mac.engine.sync_now()).await;
    let (_, original) = mac.torn().await;
    let theirs = mac.held(original);
    let deleted = mac.delete(vec![mail[0], original, mail[1]]).await;
    mac.go_online().await;
    let all = [mail[0], mac.saying("mine"), mail[1]];
    assert_eq!(all.map(|id| mac.is_in_trash(id)), [true; 3]);

    mac.undo(&deleted).await;
    assert_eq!(all.map(|id| mac.is_in_trash(id)), [false; 3]);
    mac.redo(&deleted).await;
    assert_eq!(all.map(|id| mac.is_in_trash(id)), [true; 3]);
    assert_eq!(mac.held(original), theirs);
}

/// Another Mac went on with the draft, and this one has heard. Its window still has the text from
/// before, all of it saved then.
async fn replaced() -> (Mac, Uuid, Message) {
    let mac = Mac::new().await;
    let draft = Uuid::now_v7();
    mac.write_and_save(draft, "start").await;
    let original = mac.message(draft);
    mac.save_elsewhere(original, "theirs");
    mac.idle_after(|| mac.engine.sync_now()).await;
    assert_eq!(mac.place(draft), (DraftPlace::Replaced, true));
    let theirs = mac.held(original);
    (mac, draft, theirs)
}

#[tokio::test(start_paused = true)]
async fn deleting_a_draft_that_another_mac_replaced_moves_nothing() {
    let (mac, draft, theirs) = replaced().await;

    let moved = mac.engine.trash_draft(mac.mailbox, draft, None).await;

    assert_eq!(moved.unwrap(), LabelsDone::default());
    mac.settle().await;
    assert_eq!(mac.held(theirs.id), theirs);
    assert_eq!(mac.listed(LabelRole::Drafts), ["About theirs"]);
}

/// Nothing can set this Mac's apart from the other's then. One that nobody replaced goes, with the
/// text the server has.
#[tokio::test(start_paused = true)]
async fn deleting_a_draft_too_large_to_save_moves_only_what_it_was_written_from() {
    let (mac, draft, theirs) = replaced().await;
    let large = "x".repeat(26 * 1024 * 1024);
    mac.write(draft, &large).await;
    assert_eq!(mac.place(draft).0, DraftPlace::Here);
    let moved = mac.engine.trash_draft(mac.mailbox, draft, None).await;
    assert_eq!(moved.unwrap(), LabelsDone::default());
    mac.settle().await;
    assert_eq!(mac.held(theirs.id), theirs);

    let own = Uuid::now_v7();
    mac.write_and_save(own, "mine").await;
    mac.write(own, &large).await;
    let moved = mac
        .engine
        .trash_draft(mac.mailbox, own, None)
        .await
        .unwrap();
    assert_eq!(moved.changes[0].message_ids, [mac.message(own)]);
}

impl Mac {
    /// Types far more than the server takes, and returns what the draft then says.
    async fn write_too_much(&self, id: Uuid) -> DraftContent {
        let content = typed(&"x".repeat(26 * 1024 * 1024));
        let written = self.engine.write_draft(self.mailbox, id, content.clone());
        written.await.unwrap();
        content
    }

    /// Deletes the draft, whose writer has agreed to lose `text`.
    async fn trash_without(&self, id: Uuid, text: &DraftContent) -> LabelsDone {
        let trashing = self.engine.trash_draft(
            self.mailbox,
            id,
            Some(GivenUp {
                content: text.clone(),
                files: Vec::new(),
            }),
        );
        trashing.await.unwrap()
    }

    fn is_known(&self, id: Uuid) -> bool {
        let state = self.store().draft_state(self.mailbox, id).unwrap();
        state.is_some()
    }
}

#[tokio::test(start_paused = true)]
async fn text_agreed_to_be_lost_goes_as_the_draft_is_deleted() {
    let mac = Mac::new().await;
    let draft = Uuid::now_v7();
    mac.write_and_save(draft, "start").await;
    let message = mac.message(draft);
    let large = mac.write_too_much(draft).await;

    let moved = mac.trash_without(draft, &large).await;

    assert_eq!(moved.changes[0].message_ids, [message]);
    assert!(!mac.is_known(draft));
    mac.settle().await;
    assert!(mac.is_in_trash(message));
    assert_eq!(mac.unsent(), 0);
}

/// Another Mac's text comes after the person has agreed. Nothing moves, so nothing is lost.
#[tokio::test(start_paused = true)]
async fn text_agreed_to_be_lost_stays_if_the_draft_is_another_macs_by_then() {
    let (mac, draft, theirs) = replaced().await;
    let large = mac.write_too_much(draft).await;

    let moved = mac.trash_without(draft, &large).await;

    assert_eq!(moved, LabelsDone::default());
    mac.settle().await;
    assert_eq!(mac.held(theirs.id), theirs);
    let again = mac.open(theirs.id).await;
    assert!(again.id == draft && again.content == large);
}

/// The draft was opened again and typed into before its delete was made. Nobody agreed to lose
/// that.
#[tokio::test(start_paused = true)]
async fn text_typed_since_its_writer_agreed_stays_in_drafts() {
    let mac = Mac::new().await;
    let draft = Uuid::now_v7();
    mac.write_and_save(draft, "start").await;
    let message = mac.message(draft);
    let large = mac.write_too_much(draft).await;
    for since in [typed("short"), typed(&format!("{}y", large.text))] {
        let writing = mac.engine.write_draft(mac.mailbox, draft, since.clone());
        writing.await.unwrap();

        let moved = mac.trash_without(draft, &large).await;

        assert_eq!(moved, LabelsDone::default());
        mac.settle().await;
        assert!(!mac.is_in_trash(message));
        assert_eq!(mac.open(message).await.content, since);
    }
}

/// A sign-out that fails starts the engine's loop again, with every window still open. Another Mac
/// has deleted one's draft for good, or sent it, and nobody has typed in it since. Only a launch
/// forgets that, when nothing can have it open.
#[tokio::test(start_paused = true)]
async fn a_sign_out_that_fails_forgets_no_draft_that_may_be_open() {
    let mut mac = Mac::new().await;
    let (deleted, sent, typed) = (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7());
    mac.write_and_save(deleted, "deleted").await;
    mac.write_and_save(sent, "sent").await;
    mac.server.delete(mac.mailbox, mac.message(deleted));
    let message = mac.message(sent);
    let folder = mac.server.label(mac.mailbox, LabelRole::Sent);
    mac.server.edit(mac.mailbox, |mailbox| {
        let version = mailbox.bump();
        let sent = mailbox.messages.iter_mut().find(|m| m.id == message);
        let sent = sent.unwrap();
        (sent.labels, sent.version) = (vec![folder], version);
    });
    mac.idle_after(|| mac.engine.sync_now()).await;
    mac.write(typed, "typed").await;
    mac.go_offline().await;

    assert_eq!(mac.engine.sign_out().await, Err(EngineError::Offline));

    mac.go_online().await;
    mac.settle().await;
    assert!(mac.is_known(deleted) && mac.is_known(sent));
    // What was typed and never saved is saved whenever the loop starts.
    assert_eq!(mac.on_server(), ["typed"]);
    mac.killed().await;
    mac.idle_after(|| mac.engine.start()).await;
    assert!(!mac.is_known(deleted) && !mac.is_known(sent));
    assert!(mac.is_known(typed));
}

/// It has no Message to move, so only letting it go forgets it.
#[tokio::test(start_paused = true)]
async fn a_new_draft_too_large_to_save_goes_only_when_it_is_let_go() {
    let mac = Mac::new().await;
    let draft = Uuid::now_v7();
    let large = mac.write_too_much(draft).await;

    assert_eq!(
        mac.trash_without(draft, &large).await,
        LabelsDone::default()
    );

    assert_eq!(mac.store().stranded_drafts().unwrap().len(), 1);
    mac.engine.discard_draft(mac.mailbox, draft).await.unwrap();
    assert!(mac.store().stranded_drafts().unwrap().is_empty());
    assert_eq!(mac.unsent(), 0);
}

/// With what was typed since, or with nothing, as when its window was emptied and closed.
#[tokio::test(start_paused = true)]
async fn deleting_a_replaced_draft_typed_into_since_moves_this_macs_copy() {
    for content in [typed("mine"), DraftContent::default()] {
        let (mac, draft, theirs) = replaced().await;
        let written = mac
            .engine
            .write_draft(mac.mailbox, draft, content.clone())
            .await;
        written.unwrap();
        let moved = mac
            .engine
            .trash_draft(mac.mailbox, draft, None)
            .await
            .unwrap();
        assert_eq!(moved.changes.len(), 1);
        mac.settle().await;

        let copy = mac.saying(&content.text);
        assert_ne!(copy, theirs.id);
        assert!(mac.is_in_trash(copy));
        assert_eq!(mac.held(theirs.id), theirs);
        mac.undo(&moved).await;
        assert!(!mac.is_in_trash(copy));
        assert_eq!(mac.held(theirs.id), theirs);
    }
}

/// The store's copy is the one from before the save, as if another Mac had written it.
#[tokio::test(start_paused = true)]
async fn a_draft_is_deleted_though_the_store_has_yet_to_hear_of_its_last_save() {
    let mac = Mac::new().await;
    let draft = Uuid::now_v7();
    mac.write_and_save(draft, "start").await;
    let (arrived, release) = mac.server.gate(to("/changes"));
    mac.write(draft, "more").await;
    mac.save(draft).await;
    arrived.await.unwrap();
    mac.settle().await;
    assert_eq!(mac.saves().len(), 2);

    let moved = mac
        .engine
        .trash_draft(mac.mailbox, draft, None)
        .await
        .unwrap();

    assert_eq!(moved.changes.len(), 1);
    mac.idle_after(|| release.send(()).unwrap()).await;
    mac.settle().await;
    assert!(mac.is_in_trash(mac.message(draft)));
}

impl Mac {
    fn position(&self) -> Position {
        self.store().outbox_position().unwrap()
    }
}

/// The change waits its turn in the app, and nothing else is done before the server answers.
#[tokio::test(start_paused = true)]
async fn what_was_chosen_before_an_answer_and_made_after_it_follows_the_copy() {
    let mac = Mac::new().await;
    let (_, original) = mac.torn().await;
    let theirs = mac.held(original);
    let chosen = Some(mac.position());
    mac.go_online().await;
    let copy = mac.saying("mine");

    let starred = mac.star(original, true, chosen).await;
    assert_eq!(starred.message_ids, [copy]);
    let trash = mac.server.label(mac.mailbox, LabelRole::Trash);
    let change = LabelChange {
        message_ids: vec![original],
        add: vec![trash],
        remove: vec![],
    };
    let deleted = mac.change(vec![change], chosen).await;
    mac.settle().await;
    assert!(mac.is_starred(copy) && mac.is_in_trash(copy));

    mac.star(original, false, starred.at).await;
    mac.undo(&deleted).await;
    assert!(!mac.is_starred(copy) && !mac.is_in_trash(copy));
    // As the app has them, by the ID that the change came back with.
    mac.star(copy, true, starred.at).await;
    mac.redo(&deleted).await;
    assert!(mac.is_starred(copy) && mac.is_in_trash(copy));
    assert_eq!(mac.held(original), theirs);
}

/// Nothing is done between the answer and the choice either, so only the answer tells the two
/// apart.
#[tokio::test(start_paused = true)]
async fn what_was_chosen_after_an_answer_is_for_the_message_named() {
    let mac = Mac::new().await;
    let (_, original) = mac.torn().await;
    let before = mac.position();
    mac.go_online().await;
    let copy = mac.held(mac.saying("mine"));
    let chosen = mac.position();
    assert!(chosen > before);

    let starred = mac.star(original, true, Some(chosen)).await;
    mac.settle().await;
    assert!(mac.is_starred(original));
    mac.star(original, false, starred.at).await;
    mac.settle().await;
    assert!(!mac.is_starred(original));
    assert_eq!(mac.held(copy.id), copy);
}

/// It was chosen for the draft both Macs had, and is made once a save waits, answered or not.
#[tokio::test(start_paused = true)]
async fn what_was_chosen_before_the_save_stays_with_the_first_message() {
    for is_answered in [true, false] {
        let mac = Mac::new().await;
        let draft = Uuid::now_v7();
        mac.write_and_save(draft, "start").await;
        let original = mac.message(draft);
        mac.go_offline().await;
        let chosen = Some(mac.position());
        mac.save_elsewhere(original, "theirs");
        mac.write(draft, "mine").await;
        mac.save(draft).await;
        if is_answered {
            mac.go_online().await;
        }
        mac.star(original, true, chosen).await;
        if !is_answered {
            mac.go_online().await;
        }
        mac.settle().await;
        assert!(mac.is_starred(original), "answered: {is_answered}");
        assert!(!mac.is_starred(mac.saying("mine")));
    }
}

impl Mac {
    /// Moves the draft to Trash from its window, or as the list does.
    async fn delete_from(&self, window: Option<Uuid>, message: Uuid) -> LabelsDone {
        match window {
            Some(draft) => {
                let deleted = self.engine.trash_draft(self.mailbox, draft, None).await;
                deleted.unwrap()
            }
            None => self.delete(vec![message]).await,
        }
    }

    /// Undoes the change, makes it again and undoes it, and none of it touches this Message.
    async fn undo_and_redo_leave(&self, done: &LabelsDone, message: &Message) {
        self.undo(done).await;
        assert_eq!(self.held(message.id), *message, "undone");
        self.redo(done).await;
        assert_eq!(self.held(message.id), *message, "made again");
        self.undo(done).await;
        assert_eq!(self.held(message.id), *message, "undone again");
    }
}

/// All that this Mac has of the draft is saved, and it hasn't heard that another has gone on with
/// it.
#[tokio::test(start_paused = true)]
async fn deleting_a_draft_never_moves_what_another_mac_has_saved_in_it() {
    for (from_its_window, is_offline) in
        [(true, true), (true, false), (false, true), (false, false)]
    {
        let mac = Mac::new().await;
        let draft = Uuid::now_v7();
        mac.write_and_save(draft, "start").await;
        let original = mac.message(draft);
        let other = Mac::on(&mac.server, mac.mailbox).await;
        let opened = other.open(original).await;
        if is_offline {
            mac.go_offline().await;
            mac.server.set_offline(false);
            other.write_and_save(opened.id, "theirs").await;
            mac.server.set_offline(true);
        } else {
            other.write_and_save(opened.id, "theirs").await;
        }
        let theirs = mac.held(original);

        let window = from_its_window.then_some(draft);
        let deleted = mac.delete_from(window, original).await;
        assert_eq!(deleted.changes.len(), 1, "for all this Mac knows");
        let discarded = mac.engine.discard_draft(mac.mailbox, draft);
        discarded.await.unwrap();
        if is_offline {
            mac.go_online().await;
        }
        mac.settle().await;

        assert_eq!(mac.held(original), theirs);
        assert_eq!(mac.listed(LabelRole::Drafts), ["About theirs"]);
        assert_eq!(mac.listed(LabelRole::Trash), [""; 0]);
        assert_eq!(
            (mac.unsent(), *mac.recorder.dropped.lock().unwrap()),
            (0, 0)
        );
        mac.undo_and_redo_leave(&deleted, &theirs).await;
        // The other Mac deletes it, which this one's undo has nothing to do with.
        let trashed = other.delete(vec![original]).await;
        assert_eq!(trashed.changes.len(), 1);
        other.settle().await;
        mac.idle_after(|| mac.engine.sync_now()).await;
        let theirs = mac.held(original);
        mac.undo_and_redo_leave(&deleted, &theirs).await;
    }
}

/// With what was typed last, or with nothing, as when its window was emptied and closed. The server
/// has taken the save when the other Mac's comes, just before the move.
#[tokio::test(start_paused = true)]
async fn a_save_from_elsewhere_between_a_save_and_its_move_stays_in_drafts() {
    for content in [typed("mine"), DraftContent::default()] {
        let mac = Mac::new().await;
        let draft = Uuid::now_v7();
        mac.write_and_save(draft, "start").await;
        let original = mac.message(draft);
        let written = mac.engine.write_draft(mac.mailbox, draft, content);
        written.await.unwrap();
        let (answered, release) = mac.server.gate_answer(saves);
        let deleted = mac.delete_from(Some(draft), original).await;
        let discarded = mac.engine.discard_draft(mac.mailbox, draft);
        discarded.await.unwrap();
        answered.await.unwrap();
        mac.save_elsewhere(original, "theirs");
        let theirs = mac.held(original);
        mac.idle_after(|| release.send(()).unwrap()).await;
        mac.settle().await;

        assert_eq!(mac.held(original), theirs);
        assert_eq!(mac.listed(LabelRole::Drafts), ["About theirs"]);
        mac.undo_and_redo_leave(&deleted, &theirs).await;
    }
}

/// Either window saves first, and either is deleted, before the server has heard of any of it.
#[tokio::test(start_paused = true)]
async fn deleting_one_of_two_windows_drafts_leaves_the_others() {
    for (is_first_saved_first, is_first_deleted) in
        [(true, true), (true, false), (false, true), (false, false)]
    {
        let mac = Mac::new().await;
        let (first, second, copy) = mac.two_windows().await;
        let mut windows = [(first, "first"), (second, "second")];
        if !is_first_saved_first {
            windows.reverse();
        }
        for (draft, text) in windows {
            mac.write_and_save_as(draft, text).await;
        }
        let (window, gone, stays) = if is_first_deleted {
            (first, "first", "second")
        } else {
            (second, "second", "first")
        };
        let deleted = mac.delete_from(Some(window), copy).await;
        assert_eq!(deleted.changes.len(), 1);
        mac.go_online().await;
        mac.settle().await;

        let (gone, stays) = (mac.saying(gone), mac.held(mac.saying(stays)));
        let case = format!("{is_first_saved_first} {is_first_deleted}");
        assert!(mac.is_in_trash(gone), "{case}");
        assert!(!mac.is_in_trash(stays.id), "{case}");
        mac.undo(&deleted).await;
        assert!(!mac.is_in_trash(gone), "{case}");
        mac.redo(&deleted).await;
        assert!(mac.is_in_trash(gone), "{case}");
        assert_eq!(mac.held(stays.id), stays, "{case}");
    }
}

/// Both windows' drafts are deleted. The second is a change though the Message shows as in Trash.
#[tokio::test(start_paused = true)]
async fn deleting_both_of_two_windows_drafts_moves_both() {
    let mac = Mac::new().await;
    let (first, second, copy) = mac.two_windows().await;
    mac.write_and_save_as(first, "first").await;
    mac.write_and_save_as(second, "second").await;
    for window in [second, first] {
        let deleted = mac.delete_from(Some(window), copy).await;
        assert_eq!(deleted.changes.len(), 1);
    }
    mac.go_online().await;
    mac.settle().await;

    assert!(mac.is_in_trash(mac.saying("first")));
    assert!(mac.is_in_trash(mac.saying("second")));
}

/// What the list showed was the window's that saved last, whichever the server then kept as
/// another.
#[tokio::test(start_paused = true)]
async fn what_the_list_does_with_two_windows_open_is_for_the_draft_it_showed() {
    for is_first_last in [true, false] {
        let mac = Mac::new().await;
        let (first, second, copy) = mac.two_windows().await;
        let mut windows = [(second, "second"), (first, "first")];
        if !is_first_last {
            windows.reverse();
        }
        for (draft, text) in windows {
            mac.write_and_save_as(draft, text).await;
        }
        let chosen = Some(mac.position());
        let starred = mac.star(copy, true, None).await;
        let deleted = mac.delete(vec![copy]).await;
        mac.go_online().await;
        mac.settle().await;

        let (shown, other) = (mac.saying(windows[1].1), mac.saying(windows[0].1));
        assert!(mac.is_in_trash(shown) && mac.is_starred(shown));
        assert!(!mac.is_in_trash(other) && !mac.is_starred(other));
        mac.star(copy, false, starred.at).await;
        mac.undo(&deleted).await;
        assert!(!mac.is_in_trash(shown) && !mac.is_starred(shown));
        // Chosen then, and made only now.
        let trash = mac.server.label(mac.mailbox, LabelRole::Trash);
        let change = LabelChange {
            message_ids: vec![copy],
            add: vec![trash],
            remove: vec![],
        };
        mac.change(vec![change], chosen).await;
        mac.settle().await;
        assert!(mac.is_in_trash(shown) && !mac.is_in_trash(other));
    }
}

/// The save behind the first is built again as that comes back, so its hash is another by then.
#[tokio::test(start_paused = true)]
async fn a_draft_deleted_between_two_conflicts_is_the_one_that_goes() {
    for is_answered in [false, true] {
        let mac = Mac::new().await;
        let draft = Uuid::now_v7();
        mac.write_and_save(draft, "start").await;
        let original = mac.message(draft);
        mac.save_elsewhere(original, "theirs");
        let (answered, release) = mac.server.gate_answer(saves);
        mac.write_and_save_as(draft, "mine").await;
        answered.await.unwrap();
        let first = mac.saying("mine");
        mac.write_and_save_as(draft, "mine, longer").await;
        let deleted = if is_answered {
            let (arrived, go_on) = mac.server.gate(saves);
            release.send(()).unwrap();
            arrived.await.unwrap();
            let deleted = mac.delete_from(Some(draft), original).await;
            mac.save_elsewhere(first, "theirs too");
            go_on.send(()).unwrap();
            deleted
        } else {
            let deleted = mac.delete_from(Some(draft), original).await;
            mac.save_elsewhere(first, "theirs too");
            release.send(()).unwrap();
            deleted
        };
        mac.settle().await;

        let second = mac.saying("mine, longer");
        assert!(![original, first].contains(&second));
        assert!(mac.is_in_trash(second), "answered: {is_answered}");
        let theirs = [original, first].map(|id| mac.held(id));
        mac.undo(&deleted).await;
        assert!(!mac.is_in_trash(second));
        mac.redo(&deleted).await;
        assert!(mac.is_in_trash(second));
        assert_eq!([original, first].map(|id| mac.held(id)), theirs);
    }
}

/// Another Mac has sent it, with the text that this one shows or with another.
#[tokio::test(start_paused = true)]
async fn a_draft_since_sent_is_not_deleted() {
    for is_changed in [false, true] {
        let mac = Mac::new().await;
        let draft = Uuid::now_v7();
        mac.write_and_save(draft, "start").await;
        let original = mac.message(draft);
        if is_changed {
            mac.save_elsewhere(original, "theirs");
        }
        mac.server.edit(mac.mailbox, |mailbox| {
            mailbox.sent.insert(original, String::new());
        });
        let sent = mac.server.label(mac.mailbox, LabelRole::Sent);
        let become_sent = |message: &mut Message| message.labels = vec![sent];
        mac.server.change(mac.mailbox, original, become_sent);
        let message = mac.held(original);

        let deleted = mac.delete(vec![original]).await;
        mac.settle().await;

        assert_eq!(mac.held(original), message);
        assert_eq!(mac.shown(original).labels, [sent]);
        mac.undo_and_redo_leave(&deleted, &message).await;
    }
}

#[tokio::test(start_paused = true)]
async fn mail_deleted_along_with_a_draft_goes_whatever_became_of_that() {
    let mac = Mac::new().await;
    let mail = [mac.deliver("one"), mac.deliver("two")];
    let draft = Uuid::now_v7();
    mac.write_and_save(draft, "start").await;
    let original = mac.message(draft);
    mac.save_elsewhere(original, "theirs");
    let theirs = mac.held(original);

    let deleted = mac.delete(vec![mail[0], original, mail[1]]).await;
    mac.settle().await;

    assert_eq!(mail.map(|id| mac.is_in_trash(id)), [true; 2]);
    assert_eq!(mac.held(original), theirs);
    assert_eq!(mac.listed(LabelRole::Drafts), ["About theirs"]);
    mac.undo(&deleted).await;
    assert_eq!(mail.map(|id| mac.is_in_trash(id)), [false; 2]);
    mac.redo(&deleted).await;
    assert_eq!(mail.map(|id| mac.is_in_trash(id)), [true; 2]);
    assert_eq!(mac.held(original), theirs);
}

/// The other Mac's text came between the choice and the change. One chosen after that is for it.
#[tokio::test(start_paused = true)]
async fn a_draft_replaced_since_it_was_chosen_is_not_deleted() {
    let mac = Mac::new().await;
    let draft = Uuid::now_v7();
    mac.write_and_save(draft, "start").await;
    let original = mac.message(draft);
    let trash = mac.server.label(mac.mailbox, LabelRole::Trash);
    let change = LabelChange {
        message_ids: vec![original],
        add: vec![trash],
        remove: vec![],
    };
    let before = Some(mac.position());
    mac.save_elsewhere(original, "theirs");
    mac.idle_after(|| mac.engine.sync_now()).await;
    let theirs = mac.held(original);

    let deleted = mac.change(vec![change.clone()], before).await;
    assert_eq!(deleted, LabelsDone::default());
    mac.settle().await;
    assert_eq!(mac.held(original), theirs);

    let after = Some(mac.position());
    mac.change(vec![change], after).await;
    mac.settle().await;
    assert!(mac.is_in_trash(original));
}

/// The store has yet to get this Mac's text from the server, and gets the other Mac's first. It is
/// so for a new draft, and for the copy that the server made of one.
#[tokio::test(start_paused = true)]
async fn a_draft_whose_first_copy_is_another_macs_text_is_not_deleted() {
    for is_copy in [false, true] {
        let mac = Mac::new().await;
        let draft = Uuid::now_v7();
        if is_copy {
            mac.write_and_save(draft, "start").await;
            mac.save_elsewhere(mac.message(draft), "theirs first");
        }
        let (arrived, release) = mac.server.gate(to("/changes"));
        mac.write_and_save_as(draft, "mine").await;
        arrived.await.unwrap();
        mac.settle().await;
        let message = mac.message(draft);
        assert_eq!(message, mac.saying("mine"), "the save is answered");
        assert_eq!(mac.shown(message).snippet, "mine");
        let trash = mac.server.label(mac.mailbox, LabelRole::Trash);
        let change = LabelChange {
            message_ids: vec![message],
            add: vec![trash],
            remove: vec![],
        };
        let before = Some(mac.position());
        mac.save_elsewhere(message, "theirs");
        mac.idle_after(|| release.send(()).unwrap()).await;
        mac.settle().await;
        assert_eq!(mac.shown(message).subject, "About theirs");
        let theirs = mac.held(message);

        let deleted = mac.change(vec![change.clone()], before).await;
        assert_eq!(deleted, LabelsDone::default(), "a copy: {is_copy}");
        mac.settle().await;
        assert_eq!(mac.held(message), theirs);

        let after = Some(mac.position());
        mac.change(vec![change], after).await;
        mac.settle().await;
        assert!(mac.is_in_trash(message));
    }
}

/// Nobody can have chosen anything before there is mail.
#[tokio::test(start_paused = true)]
async fn a_first_sync_takes_no_place_in_the_outbox() {
    let (server, mailbox) = server();
    let drafts = server.label(mailbox, LabelRole::Drafts);
    server.deliver(mailbox, "Lunch", "ann@example.org", &[]);
    server.deliver(mailbox, "A draft", "joel@example.com", &[drafts]);

    let mac = Mac::on(&server, mailbox).await;

    assert_eq!(mac.listed(LabelRole::Drafts), ["A draft"]);
    assert_eq!(mac.position(), Position::from(0));
}

/// Each names the text of every draft in it, which takes more room than a Message alone.
#[tokio::test(start_paused = true)]
async fn a_change_to_many_drafts_goes_100_to_an_action_and_is_undone_whole() {
    let (server, mailbox) = server();
    let drafts = server.label(mailbox, LabelRole::Drafts);
    let deliver = |n| server.deliver(mailbox, &format!("{n}"), "joel@example.com", &[drafts]);
    let all: Vec<Uuid> = (0..250).map(|n| deliver(n).id).collect();
    let mac = Mac::on(&server, mailbox).await;

    let deleted = mac.delete(all.clone()).await;
    mac.settle().await;

    let sizes: Vec<(usize, usize)> = server
        .acted(mailbox)
        .iter()
        .map(|action| match &action.change {
            Change::ChangeLabels {
                message_ids,
                drafts,
                ..
            } => (message_ids.len(), drafts.len()),
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(sizes, [(100, 100), (100, 100), (50, 50)]);
    let trash = server.label(mailbox, LabelRole::Trash);
    let in_trash = || {
        let held = copy_of(&server, mailbox).messages.into_iter();
        held.filter(|held| held.labels.contains(&trash)).count()
    };
    assert_eq!(in_trash(), 250);
    mac.undo(&deleted).await;
    assert_eq!(in_trash(), 0);
}

/// Text of this Mac's own that the server has since taken is still the same draft.
#[tokio::test(start_paused = true)]
async fn an_undo_after_a_later_save_is_for_the_same_draft() {
    let mac = Mac::new().await;
    let work = mac.server.add_label(mac.mailbox, "Work");
    let draft = Uuid::now_v7();
    mac.write_and_save(draft, "start").await;
    let message = mac.message(draft);
    let change = LabelChange {
        message_ids: vec![message],
        add: vec![work],
        remove: vec![],
    };
    let chosen = Some(mac.position());
    let labelled = mac.change(vec![change], None).await;
    mac.write_and_save(draft, "more").await;
    mac.write_and_save(draft, "more still").await;
    mac.settle().await;
    let has_work = || mac.held(message).labels.contains(&work);
    assert!(has_work());

    mac.undo(&labelled).await;
    assert!(!has_work());
    mac.go_offline().await;
    mac.write_and_save_as(draft, "and more").await;
    mac.redo(&labelled).await;
    mac.go_online().await;
    mac.settle().await;
    assert!(has_work());

    // Chosen before all of those, and made only now.
    let trash = mac.server.label(mac.mailbox, LabelRole::Trash);
    let change = LabelChange {
        message_ids: vec![message],
        add: vec![trash],
        remove: vec![],
    };
    mac.change(vec![change], chosen).await;
    mac.settle().await;
    assert!(mac.is_in_trash(message));
}

/// What it was written from is what the server still has, and that is deleted.
#[tokio::test(start_paused = true)]
async fn a_draft_whose_last_save_is_rejected_is_deleted_all_the_same() {
    let mac = Mac::new().await;
    let draft = Uuid::now_v7();
    mac.write_and_save(draft, "start").await;
    let message = mac.message(draft);
    mac.go_offline().await;
    mac.write(draft, "mine").await;
    let deleted = mac.delete_from(Some(draft), message).await;
    mac.server.reject_next("too-large");
    mac.go_online().await;
    mac.settle().await;

    assert!(mac.is_in_trash(message));
    mac.undo(&deleted).await;
    assert!(!mac.is_in_trash(message));
}

/// The move was answered, and hadn't synced, when the server was restored. It goes again, for the
/// text that it was meant for and no other.
#[tokio::test(start_paused = true)]
async fn a_delete_sent_again_after_a_restore_is_still_for_the_same_text() {
    for is_theirs in [false, true] {
        let mac = Mac::new().await;
        let draft = Uuid::now_v7();
        mac.write_and_save(draft, "start").await;
        let original = mac.message(draft);
        let start = mac.backup();
        let (answered, release) = mac.server.gate_answer(to("/actions"));
        mac.delete(vec![original]).await;
        answered.await.unwrap();
        mac.server.restore();
        mac.server.edit(mac.mailbox, |mailbox| {
            mailbox.messages = start;
            mailbox.acted.clear();
        });
        if is_theirs {
            mac.save_elsewhere(original, "theirs");
        }
        let _ = release.send(());
        mac.engine.refresh_mailboxes();
        mac.settle().await;
        mac.idle_after(|| mac.engine.sync_now()).await;

        assert_eq!(mac.is_in_trash(original), !is_theirs);
        assert_eq!(mac.unsent(), 0);
    }
}

/// Its text is still here, so nothing need be downloaded to open it.
#[tokio::test(start_paused = true)]
async fn a_draft_in_trash_is_not_opened_though_its_text_is_here() {
    let mac = Mac::new().await;
    let draft = Uuid::now_v7();
    mac.write_and_save(draft, "start").await;
    let message = mac.message(draft);
    mac.label(message, LabelRole::Trash).await;

    let opened = mac.engine.open_draft(mac.mailbox, message).await;

    assert_eq!(opened, Err(EngineError::NotFound));
}

/// Two Mailboxes save at once. One is told to come back later, and the other's answer comes after.
#[tokio::test(start_paused = true)]
async fn nothing_shortens_the_wait_the_server_asked_for() {
    // The other's save is taken, or it is asked to wait too, but for less.
    for other in [None, Some((429, Some(5)))] {
        let (server, first) = server();
        let second = server.add_mailbox();
        server.add_drafts(second);
        let mac = Mac::on(&server, first).await;
        let held = format!("/v1/mailboxes/{first}/raw/");
        let is_held = move |r: &Request| r.method == Method::Head && r.path.starts_with(&held);
        server.fail_always(is_held.clone(), Duration::ZERO, Some((429, Some(300))));
        let slow = format!("/v1/mailboxes/{second}/raw/");
        let is_slow = move |r: &Request| r.method == Method::Head && r.path.starts_with(&slow);
        if other.is_some() {
            server.fail_always(is_slow.clone(), Duration::ZERO, other);
        }
        let (arrived, release) = server.gate(is_slow);
        let draft = Uuid::now_v7();
        let written = mac.engine.write_draft(second, draft, typed("slow"));
        written.await.unwrap();
        mac.engine.save_draft(second, draft).await.unwrap();
        arrived.await.unwrap();
        mac.write_and_save_offline("held").await;
        tokio::time::sleep(Duration::from_secs(1)).await;
        let asked = || {
            server
                .requests()
                .iter()
                .filter(|s| s.path.contains("/raw/"))
                .count()
        };
        let before = asked();
        release.send(()).unwrap();
        tokio::time::sleep(Duration::from_secs(1)).await;
        let after = asked();
        mac.write_and_save_offline("held too").await;
        tokio::time::sleep(Duration::from_secs(200)).await;

        assert_eq!(asked(), after, "nothing is asked while it waits");
        assert!(after <= before + 1, "but for the end of the one under way");
        server.recover();
        tokio::time::sleep(Duration::from_secs(400)).await;
        assert_eq!(mac.on_server(), ["held", "held too"]);
        assert_eq!(server.drafts(second).len(), 1);
    }
}

/// Deleting for good, and a draft that is emptied.
impl Mac {
    /// These as they show, for those that do.
    fn unwanted(&self, messages: &[Uuid]) -> Vec<Unwanted> {
        let store = self.store();
        let drafts = self.server.label(self.mailbox, LabelRole::Drafts);
        let shown = messages.iter().filter_map(|id| {
            let thread = store.thread_of(self.mailbox, *id).unwrap()?;
            let thread = store.thread(self.mailbox, thread).unwrap();
            thread.into_iter().find(|message| message.id == *id)
        });
        let unwanted = shown.map(|message| Unwanted {
            message_id: message.id,
            draft: message.labels.contains(&drafts).then_some(message.raw),
        });
        unwanted.collect()
    }

    async fn delete_forever(&self, unwanted: Vec<Unwanted>, writing: Vec<Uuid>) -> Vec<Uuid> {
        let deleted = self
            .engine
            .delete_forever(self.mailbox, unwanted, writing)
            .await;
        deleted.unwrap()
    }

    /// Moves the Message to Trash, then deletes it for good, as it shows.
    async fn destroy(&self, message: Uuid, writing: Vec<Uuid>) {
        self.delete(vec![message]).await;
        let unwanted = self.unwanted(&[message]);
        assert_eq!(self.delete_forever(unwanted, writing).await, [message]);
        assert_eq!(self.store().thread_of(self.mailbox, message).unwrap(), None);
        assert_eq!(self.listed(LabelRole::Trash), [""; 0]);
    }

    async fn empty(&self, id: Uuid) {
        let emptied = self.engine.delete_emptied_draft(self.mailbox, id);
        emptied.await.unwrap();
        let state = self.store().draft_state(self.mailbox, id).unwrap();
        assert_eq!(state, None, "what was typed is forgotten");
    }

    /// The texts that Actions have deleted for good on the server.
    fn destroyed(&self) -> Vec<String> {
        let raws = copy_of(&self.server, self.mailbox).done.destroyed;
        let mut texts: Vec<String> = raws
            .iter()
            .map(|raw| read_draft(&self.server.raw(raw)).unwrap().text)
            .collect();
        texts.sort();
        texts
    }
}

#[tokio::test(start_paused = true)]
async fn a_draft_deleted_for_good_goes_only_with_the_text_that_showed() {
    let mac = Mac::new().await;
    let draft = Uuid::now_v7();
    mac.write_and_save(draft, "first").await;
    let message = mac.message(draft);
    mac.delete(vec![message]).await;
    let seen = mac.unwanted(&[message]);
    mac.settle().await;
    // While the person was asked, a sync brought another Mac's text.
    mac.save_elsewhere(message, "theirs");
    mac.idle_after(|| mac.engine.sync_now()).await;

    assert_eq!(mac.delete_forever(seen, vec![]).await, [] as [Uuid; 0]);
    assert_eq!(mac.unsent(), 0);
    let as_mail = Unwanted {
        message_id: message,
        draft: None,
    };
    assert_eq!(
        mac.delete_forever(vec![as_mail], vec![]).await,
        [] as [Uuid; 0]
    );

    // And one that this Mac has yet to hear of.
    mac.go_offline().await;
    mac.save_elsewhere(message, "later");
    let unwanted = mac.unwanted(&[message]);
    assert_eq!(mac.delete_forever(unwanted, vec![]).await, [message]);
    assert_eq!(mac.listed(LabelRole::Trash), [""; 0]);
    mac.go_online().await;
    assert_eq!(mac.on_server(), ["later"]);
    assert_eq!(mac.listed(LabelRole::Trash), ["About later"]);
    assert!(mac.is_in_trash(message));

    let unwanted = mac.unwanted(&[message]);
    assert_eq!(mac.delete_forever(unwanted, vec![]).await, [message]);
    mac.settle().await;
    assert_eq!(mac.on_server(), [""; 0]);
    assert_eq!(mac.unsent(), 0);
}

/// The save, the move and the delete all wait, and the server keeps the save apart from what
/// another Mac made of the draft.
#[tokio::test(start_paused = true)]
async fn a_delete_for_good_follows_its_text_to_the_draft_the_server_kept_it_as() {
    let mac = Mac::new().await;
    let (draft, original) = mac.torn().await;
    mac.destroy(mac.message(draft), vec![draft]).await;

    mac.go_online().await;
    mac.settle().await;

    assert_eq!(mac.on_server(), ["theirs"]);
    assert_eq!(mac.destroyed(), ["mine"]);
    assert!(!mac.is_in_trash(original));
    assert_eq!(mac.listed(LabelRole::Drafts), ["About theirs"]);
    assert_eq!(mac.unsent(), 0);
}

/// The draft was in Trash before its window saved what was then deleted for good, so no move to
/// Trash names that text. The server keeps the save apart, since another Device has written in the
/// draft or deleted it.
#[tokio::test(start_paused = true)]
async fn a_text_saved_in_trash_and_deleted_for_good_goes_from_the_draft_it_was_kept_as() {
    for case in 0..16 {
        let [is_told, is_gone, is_emptied, is_killed] = [1, 2, 4, 8].map(|bit| case & bit != 0);
        let case =
            format!("told: {is_told}, gone: {is_gone}, emptied: {is_emptied}, killed: {is_killed}");
        let mut mac = Mac::new().await;
        let [draft, other] = [(); 2].map(|()| Uuid::now_v7());
        mac.write_and_save(draft, "first").await;
        mac.write_and_save(other, "beside it").await;
        let messages = [draft, other].map(|draft| mac.message(draft));
        if !is_told {
            mac.go_offline().await;
        }
        mac.delete(messages.to_vec()).await;
        if is_told {
            mac.settle().await;
            mac.go_offline().await;
        }
        if is_gone {
            mac.server.delete(mac.mailbox, messages[0]);
        } else {
            mac.save_elsewhere(messages[0], "theirs");
        }
        mac.write_and_save_as(draft, "second").await;
        // Both in one Action.
        let unwanted = mac.unwanted(&messages);
        let deleted = mac.delete_forever(unwanted, vec![draft]).await;
        assert_eq!(deleted, messages, "{case}");
        if is_emptied {
            mac.empty(draft).await;
        }

        if is_killed {
            // The save has been answered, and the server has yet to hear of the delete.
            let deletes = |request: &Request| {
                let body = request.body.as_deref().unwrap_or_default();
                String::from_utf8_lossy(body).contains("delete_forever")
            };
            let (arrived, _release) = mac.server.gate(deletes);
            mac.server.set_offline(false);
            mac.engine.sync_now();
            arrived.await.unwrap();
            mac.killed().await;
            mac.engine.start();
        } else {
            mac.go_online().await;
        }
        tokio::time::sleep(Duration::from_secs(60)).await;

        let theirs: &[&str] = if is_gone { &[] } else { &["theirs"] };
        assert_eq!(mac.on_server(), theirs, "{case}");
        assert_eq!(mac.destroyed(), ["beside it", "second"], "{case}");
        assert_eq!(
            mac.listed(LabelRole::Drafts).len() + mac.listed(LabelRole::Trash).len(),
            theirs.len(),
            "{case}"
        );
        assert_eq!(mac.unsent(), 0, "{case}");
    }
}

/// The window saves more once the text in Trash has been deleted for good, and before the server
/// says that it kept that as another draft. What is saved then is a new draft, which can still be
/// withdrawn. Two such drafts are deleted at once.
#[tokio::test(start_paused = true)]
async fn what_is_saved_after_a_delete_for_good_stays_behind_it_once_the_text_is_kept_elsewhere() {
    for is_emptied in [false, true] {
        let mac = Mac::new().await;
        let drafts = [(); 2].map(|()| Uuid::now_v7());
        for draft in drafts {
            mac.write_and_save(draft, "first").await;
        }
        let messages = drafts.map(|draft| mac.message(draft));
        mac.delete(messages.to_vec()).await;
        mac.settle().await;
        mac.go_offline().await;
        for (draft, message) in drafts.into_iter().zip(messages) {
            mac.server.delete(mac.mailbox, message);
            mac.write_and_save_as(draft, "second").await;
        }
        let unwanted = mac.unwanted(&messages);
        assert_eq!(
            mac.delete_forever(unwanted, drafts.to_vec()).await,
            messages
        );
        for draft in drafts {
            mac.write_and_save_as(draft, "third").await;
        }
        let is_delete = |request: &Request| {
            let body = request.body.as_deref().unwrap_or_default();
            String::from_utf8_lossy(body).contains("delete_forever")
        };
        let (arrived, release) = mac.server.gate(is_delete);
        mac.server.set_offline(false);
        mac.engine.sync_now();
        arrived.await.unwrap();
        // The saves of the second texts have been answered, and those of the third wait.
        let saves = mac.saves().len();
        if is_emptied {
            for draft in drafts {
                mac.empty(draft).await;
            }
        }
        release.send(()).unwrap();
        tokio::time::sleep(Duration::from_secs(60)).await;

        assert_eq!(mac.destroyed(), ["second", "second"], "{is_emptied}");
        if is_emptied {
            assert_eq!(mac.saves().len(), saves, "the third were withdrawn");
            assert_eq!(mac.on_server(), [""; 0]);
        } else {
            assert_eq!(mac.on_server(), ["third", "third"]);
            assert_eq!(mac.listed(LabelRole::Trash), [""; 0]);
        }
        assert_eq!(mac.unsent(), 0);
    }
}

/// The server takes the save in place, so nothing says to put the draft back in Trash.
#[tokio::test(start_paused = true)]
async fn a_text_deleted_for_good_stays_if_another_mac_took_its_draft_out_of_trash() {
    let mac = Mac::new().await;
    let draft = Uuid::now_v7();
    mac.write_and_save(draft, "first").await;
    let message = mac.message(draft);
    let binned = mac.delete(vec![message]).await;
    mac.settle().await;
    let other = Mac::on(&mac.server, mac.mailbox).await;
    mac.go_offline().await;
    mac.write_and_save_as(draft, "second").await;
    let unwanted = mac.unwanted(&[message]);
    assert_eq!(mac.delete_forever(unwanted, vec![draft]).await, [message]);

    mac.server.set_offline(false);
    other.change(opposite(&binned.changes), None).await;
    other.settle().await;
    mac.go_online().await;
    mac.settle().await;

    assert_eq!(mac.on_server(), ["second"]);
    assert_eq!(mac.destroyed(), [""; 0]);
    assert!(!mac.is_in_trash(message));
    assert_eq!(mac.listed(LabelRole::Drafts), ["About second"]);
    assert_eq!(mac.unsent(), 0);
}

/// Whether its last save has gone or waits, and the server can be told or not.
#[tokio::test(start_paused = true)]
async fn a_window_open_on_a_draft_deleted_for_good_keeps_its_text_and_what_is_typed_next() {
    for (is_saved, is_online) in [(true, true), (true, false), (false, false)] {
        let mac = Mac::new().await;
        let draft = Uuid::now_v7();
        if is_saved {
            mac.write_and_save(draft, "first").await;
        }
        if !is_online {
            mac.go_offline().await;
        }
        if !is_saved {
            mac.write_and_save_as(draft, "first").await;
        }
        mac.destroy(mac.message(draft), vec![draft]).await;
        let state = || {
            mac.store()
                .draft_state(mac.mailbox, draft)
                .unwrap()
                .unwrap()
        };
        let is_gone = |state: DraftState| {
            assert_eq!(
                (state.place, state.is_listed),
                (DraftPlace::Replaced, false)
            );
            assert!(state.is_replaced && !state.in_trash);
        };
        is_gone(state());
        if is_online {
            mac.settle().await;
            is_gone(state());
        }

        mac.write_and_save_as(draft, "second").await;

        assert_eq!(mac.listed(LabelRole::Drafts), ["About second"]);
        assert_eq!(mac.listed(LabelRole::Trash), [""; 0]);
        if !is_online {
            mac.go_online().await;
        }
        mac.settle().await;
        assert_eq!(mac.on_server(), ["second"], "{is_saved} {is_online}");
        assert_eq!(mac.destroyed(), ["first"]);
        assert_eq!(mac.listed(LabelRole::Drafts), ["About second"]);
        assert_eq!(mac.place(draft), (DraftPlace::Server, true));
        assert_eq!(mac.unsent(), 0);
    }
}

#[tokio::test(start_paused = true)]
async fn what_was_typed_goes_with_a_draft_deleted_for_good_unless_a_window_has_it() {
    let mac = Mac::new().await;
    let [closed, open, typed_since] = [(); 3].map(|()| Uuid::now_v7());
    for (draft, text) in [(closed, "one"), (open, "two"), (typed_since, "three")] {
        mac.write_and_save(draft, text).await;
    }
    mac.write(typed_since, "four").await;
    for draft in [closed, open, typed_since] {
        mac.destroy(mac.message(draft), vec![open]).await;
        mac.settle().await;
    }

    let kept = |id| mac.store().draft_state(mac.mailbox, id).unwrap();
    assert_eq!(kept(closed), None);
    assert_eq!(kept(open).unwrap().place, DraftPlace::Replaced);
    assert_eq!(kept(typed_since).unwrap().place, DraftPlace::Here);
    assert_eq!(mac.on_server(), [""; 0]);
}

/// It was moved to Trash here, and then deleted for good before the server had heard of either.
#[tokio::test(start_paused = true)]
async fn undoing_a_move_to_trash_does_nothing_once_the_draft_is_deleted_for_good() {
    let mac = Mac::new().await;
    let draft = Uuid::now_v7();
    mac.write_and_save(draft, "first").await;
    let message = mac.message(draft);
    mac.go_offline().await;
    let moved = mac.delete(vec![message]).await;
    let unwanted = mac.unwanted(&[message]);
    mac.delete_forever(unwanted, vec![draft]).await;

    let undone = mac.change(opposite(&moved.changes), moved.at).await;

    assert_eq!(undone, LabelsDone::default());
    assert_eq!(mac.star(message, true, None).await, FlagDone::default());
    assert_eq!(mac.unsent(), 2);
    mac.go_online().await;
    mac.settle().await;
    assert_eq!(mac.on_server(), [""; 0]);
}

/// The person who deleted it knows best, though the window is still open on what it said.
#[tokio::test(start_paused = true)]
async fn a_restore_that_lost_a_draft_deleted_for_good_brings_nothing_back() {
    let mac = Mac::new().await;
    let backup = mac.backup();
    let draft = Uuid::now_v7();
    mac.write_and_save(draft, "first").await;
    mac.destroy(mac.message(draft), vec![draft]).await;
    mac.settle().await;

    mac.restored_with(backup).await;
    mac.settle().await;

    assert_eq!(mac.on_server(), [""; 0]);
}

/// The server never hears of a save that hasn't been tried.
#[tokio::test(start_paused = true)]
async fn an_emptied_draft_that_nobody_has_heard_of_is_withdrawn() {
    let mac = Mac::new().await;
    mac.go_offline().await;
    let draft = Uuid::now_v7();
    mac.write_and_save_as(draft, "a thought").await;
    let star = mac.star(mac.message(draft), true, None).await;
    assert_eq!(star.message_ids.len(), 1);

    mac.empty(draft).await;

    assert_eq!(mac.listed(LabelRole::Drafts), [""; 0]);
    mac.go_online().await;
    mac.settle().await;
    assert_eq!(mac.saves(), []);
    assert_eq!(mac.uploads(Method::Put), 0);
    assert_eq!((mac.unsent(), mac.on_server().len()), (0, 0));
}

/// Its second save waits, and is withdrawn. What the server has is the first.
#[tokio::test(start_paused = true)]
async fn an_emptied_draft_that_the_server_has_is_deleted_for_good_there() {
    for has_unsent in [false, true] {
        let mac = Mac::new().await;
        let draft = Uuid::now_v7();
        mac.write_and_save(draft, "first").await;
        mac.go_offline().await;
        if has_unsent {
            mac.write_and_save_as(draft, "second").await;
        }
        // Not saved yet, so nobody has to hear of it.
        mac.write(draft, "third").await;

        mac.empty(draft).await;

        assert_eq!(mac.listed(LabelRole::Drafts), [""; 0]);
        assert_eq!(mac.listed(LabelRole::Trash), [""; 0]);
        mac.go_online().await;
        mac.settle().await;
        assert_eq!(mac.on_server(), [""; 0]);
        assert_eq!(mac.destroyed(), ["first"]);
        assert_eq!(mac.saves().len(), 1);
        assert_eq!(mac.unsent(), 0);
    }
}

/// Its second save has yet to go, and the delete names that text. Whichever Mac put it in Trash,
/// and whether or not more was saved since.
#[tokio::test(start_paused = true)]
async fn emptying_a_draft_deleted_for_good_brings_no_older_text_of_it_back() {
    for (is_binned_here, writes_on) in [(true, false), (true, true), (false, false), (false, true)]
    {
        let mac = Mac::new().await;
        let draft = Uuid::now_v7();
        mac.write_and_save(draft, "first").await;
        let message = mac.message(draft);
        if !is_binned_here {
            let other = Mac::on(&mac.server, mac.mailbox).await;
            other.delete(vec![message]).await;
            other.settle().await;
            mac.idle_after(|| mac.engine.sync_now()).await;
            assert!(mac.is_in_trash(message));
        }
        mac.go_offline().await;
        mac.write_and_save_as(draft, "second").await;
        mac.destroy(message, vec![draft]).await;
        if writes_on {
            mac.write_and_save_as(draft, "third").await;
        }

        mac.empty(draft).await;

        assert_eq!(mac.listed(LabelRole::Drafts), [""; 0]);
        mac.go_online().await;
        mac.settle().await;
        let case = format!("here: {is_binned_here}, writes on: {writes_on}");
        assert_eq!(mac.on_server(), [""; 0], "{case}");
        assert_eq!(mac.listed(LabelRole::Trash), [""; 0], "{case}");
        assert_eq!(mac.unsent(), 0);
        // The third, and the server was never sent it.
        assert_eq!(mac.saves().len(), 2, "{case}");
    }
}

/// Another Mac's text, whether or not this one has heard of it.
#[tokio::test(start_paused = true)]
async fn an_emptied_draft_that_another_mac_has_written_in_stays() {
    for has_heard in [false, true] {
        let mac = Mac::new().await;
        let draft = Uuid::now_v7();
        mac.write_and_save(draft, "first").await;
        let message = mac.message(draft);
        mac.go_offline().await;
        mac.save_elsewhere(message, "theirs");
        if has_heard {
            mac.go_online().await;
        }

        mac.empty(draft).await;

        if !has_heard {
            mac.go_online().await;
        }
        mac.settle().await;
        assert_eq!(mac.on_server(), ["theirs"]);
        assert_eq!(mac.destroyed(), [""; 0]);
        assert!(!mac.is_in_trash(message));
    }
}

/// A save on its way can't be withdrawn. The server keeps it as another draft, and that one goes.
#[tokio::test(start_paused = true)]
async fn an_emptied_draft_whose_save_is_on_its_way_goes_once_that_is_answered() {
    let mac = Mac::new().await;
    let draft = Uuid::now_v7();
    mac.write_and_save(draft, "first").await;
    mac.save_elsewhere(mac.message(draft), "theirs");
    let (arrived, release) = mac.server.gate(saves);
    mac.write_and_save_as(draft, "second").await;
    arrived.await.unwrap();

    mac.empty(draft).await;
    release.send(()).unwrap();
    mac.settle().await;

    assert_eq!(mac.on_server(), ["theirs"]);
    assert_eq!(mac.destroyed(), ["second"]);
    assert_eq!(mac.listed(LabelRole::Trash), [""; 0]);
    assert_eq!(mac.unsent(), 0);
}
