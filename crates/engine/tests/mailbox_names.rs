//! The name of a Mailbox, in the `From` of what is written in it (docs/engine.md, "Drafts").

mod support;

use std::time::Duration;

use posthouse_engine::store::{DraftPlace, ReplyTo};
use posthouse_mime::{Draft, build_draft, read_draft};
use posthouse_protocol::{Change, LabelRole, Person};
use support::mac::{Mac, original, read, server, typed};
use support::{FakeServer, to};
use uuid::Uuid;

/// It needs quotes, escapes and encoding.
const ZOE: &str = "Zoë \"Zed\" O'Neil, Ltd";
const TARO: &str = "山田 太郎";

fn address(server: &FakeServer, mailbox: Uuid) -> String {
    let mut address = None;
    server.edit(mailbox, |held| {
        address = held.summary.primary_address.clone()
    });
    address.unwrap()
}

/// Whom each draft on the server is from, as whoever gets it reads that.
fn from(mac: &Mac) -> Vec<(Option<String>, String)> {
    let drafts = mac.server.drafts(mac.mailbox);
    let people = drafts.values().map(|raw| {
        assert!(posthouse_mime::is_from_one_person(raw.as_bytes()), "{raw}");
        let Person { name, address } = posthouse_mime::parse(raw.as_bytes()).from.remove(0);
        (name, address)
    });
    people.collect()
}

async fn hears_of(mac: &Mac, name: Option<&str>) {
    mac.server.name_mailbox(mac.mailbox, name);
    mac.engine.refresh_mailboxes();
    let store = mac.store();
    let knows = || store.mailboxes().unwrap()[0].name.as_deref() == name;
    mac.recorder.until(knows).await;
}

#[tokio::test(start_paused = true)]
async fn a_new_draft_a_reply_and_a_forward_are_from_the_mailboxs_name() {
    for name in [ZOE, TARO] {
        let (server, mailbox) = server();
        server.name_mailbox(mailbox, Some(name));
        let message = server.deliver_parsed(mailbox, &original(), LabelRole::Inbox);
        let mac = Mac::on(&server, mailbox).await;
        let [draft, reply, forward] = [(); 3].map(|()| Uuid::now_v7());

        mac.reply(reply, message.id, ReplyTo::Sender).await;
        mac.forward(forward, message.id).await;
        for id in [draft, reply, forward] {
            mac.write_and_save(id, "hello").await;
        }

        let us = (Some(name.to_owned()), address(&server, mailbox));
        assert_eq!(from(&mac), [us.clone(), us.clone(), us]);
    }
}

#[tokio::test(start_paused = true)]
async fn with_no_name_from_is_the_address_alone() {
    let mac = Mac::new().await;

    mac.write_and_save(Uuid::now_v7(), "hello").await;

    let drafts = mac.server.drafts(mac.mailbox);
    let line = format!("\r\nFrom: {}\r\n", address(&mac.server, mac.mailbox));
    let raw = drafts.values().next().unwrap();
    assert!(raw.contains(&line), "{raw}");
}

/// The draft is as it was until somebody types in it, and then its next save has the name, over the
/// one before it and in the same Message.
#[tokio::test(start_paused = true)]
async fn a_new_name_changes_no_saved_draft_until_that_is_typed_in() {
    let mac = Mac::new().await;
    let draft = Uuid::now_v7();
    mac.write_and_save(draft, "hello").await;
    let message = mac.message(draft);

    hears_of(&mac, Some("Zoë")).await;
    mac.save(draft).await;

    assert_eq!(mac.saves().len(), 1);
    assert_eq!(mac.unsent(), 0);
    assert_eq!(mac.place(draft), (DraftPlace::Server, true));
    assert_eq!(from(&mac)[0].0, None);

    mac.write_and_save(draft, "hello again").await;
    hears_of(&mac, Some(TARO)).await;
    assert_eq!(from(&mac)[0].0.as_deref(), Some("Zoë"));
    mac.write_and_save(draft, "and again").await;

    assert_eq!(from(&mac)[0].0.as_deref(), Some(TARO));
    assert_eq!(mac.message(draft), message);
    let saves = mac.saves();
    assert_eq!(saves.len(), 3);
    for (before, after) in saves.iter().zip(&saves[1..]) {
        assert_eq!(after.1.as_ref(), Some(&before.2), "from the one before");
    }
}

#[tokio::test(start_paused = true)]
async fn a_draft_from_before_the_name_is_sent_as_it_is() {
    let mac = Mac::new().await;
    let draft = Uuid::now_v7();
    let content = posthouse_engine::store::DraftContent {
        to: "ada@example.org".into(),
        ..typed("hello")
    };
    let writing = mac.engine.write_draft(mac.mailbox, draft, content);
    writing.await.unwrap();
    let recorder = &mac.recorder;
    let idles = recorder.count(true);
    mac.save(draft).await;
    recorder.until(|| recorder.count(true) > idles).await;
    hears_of(&mac, Some("Zoë")).await;

    let idles = recorder.count(true);
    mac.engine.send_draft(mac.mailbox, draft).await.unwrap();
    recorder.until(|| recorder.count(true) > idles).await;

    let saves = mac.saves();
    assert_eq!(saves.len(), 1);
    let sent = mac.server.acted(mac.mailbox).pop().unwrap().change;
    assert!(matches!(sent, Change::Send { raw, .. } if raw == saves[0].2));
    assert_eq!(mac.unsent(), 0);
    let sent = &mac.rows(LabelRole::Sent)[0];
    assert_eq!(sent.message_count, 1);
}

/// Another Mac saved it with no name. It opens as saved, and only what is typed changes it.
#[tokio::test(start_paused = true)]
async fn a_draft_with_another_name_opened_here_hasnt_changed() {
    let (server, mailbox) = server();
    let theirs = Mac::on(&server, mailbox).await;
    theirs.write_and_save(Uuid::now_v7(), "theirs").await;
    server.name_mailbox(mailbox, Some(ZOE));
    let ours = Mac::on(&server, mailbox).await;
    let message = *server.drafts(mailbox).keys().next().unwrap();

    let opened = ours.open(message).await;
    ours.save(opened.id).await;
    assert_eq!(ours.unsent(), 0);
    assert_eq!(ours.place(opened.id), (DraftPlace::Server, true));
    assert_eq!(ours.saves().len(), 1, "theirs");

    ours.write_and_save(opened.id, "ours").await;
    assert_eq!(ours.on_server(), ["ours"]);
    assert_eq!(from(&ours)[0].0.as_deref(), Some(ZOE));
}

/// The name is for the Mailbox's own Addresses. Any of them, but nobody else's.
#[tokio::test(start_paused = true)]
async fn a_draft_from_an_address_of_somebody_else_keeps_its_from() {
    for (sender, expected) in [
        ("Boss <boss@example.org>", Some("Boss")),
        ("Old name <Shop@example.com>", Some("Zoë")),
        ("shop@example.com", Some("Zoë")),
    ] {
        let mac = Mac::new().await;
        mac.server.edit(mac.mailbox, |held| {
            held.summary.addresses = vec!["joel@example.com".into(), "shop@example.com".into()];
        });
        hears_of(&mac, Some("Zoë")).await;
        mac.write_and_save(Uuid::now_v7(), "hello").await;
        let message = *mac.server.drafts(mac.mailbox).keys().next().unwrap();
        let held = read(&mac.server.drafts(mac.mailbox)[&message]);
        let raw = build_draft(&Draft {
            from: sender.into(),
            text: "theirs".into(),
            ..held
        });
        assert_eq!(read_draft(&raw).unwrap().from, sender);
        mac.server.save_elsewhere(mac.mailbox, message, &raw);
        mac.idle_after(|| mac.engine.sync_now()).await;

        let opened = mac.open(message).await;
        mac.write_and_save(opened.id, "ours").await;

        assert_eq!(from(&mac)[0].0.as_deref(), expected, "{sender}");
    }
}

/// As when the server goes back to a build from before names. Nothing is taken off a draft.
#[tokio::test(start_paused = true)]
async fn a_server_that_no_longer_gives_the_name_changes_no_draft() {
    let mac = Mac::new().await;
    hears_of(&mac, Some("Zoë")).await;
    let old = Uuid::now_v7();
    mac.write_and_save(old, "hello").await;

    hears_of(&mac, None).await;
    assert_eq!(mac.place(old), (DraftPlace::Server, true));
    let message = mac.message(old);
    let raw = mac.server.drafts(mac.mailbox)[&message].clone();
    assert_eq!(
        read(&raw).from,
        format!("Zoë <{}>", address(&mac.server, mac.mailbox))
    );
    mac.write_and_save(Uuid::now_v7(), "new").await;

    let mut names: Vec<Option<String>> = from(&mac).into_iter().map(|(name, _)| name).collect();
    names.sort();
    assert_eq!(names, [None, Some("Zoë".into())]);
}

/// A save that waits is built again when the one before it is kept as a copy.
#[tokio::test(start_paused = true)]
async fn a_save_built_again_for_a_copy_has_the_name_of_then() {
    let mac = Mac::new().await;
    let draft = Uuid::now_v7();
    mac.write_and_save(draft, "start").await;
    mac.save_elsewhere(mac.message(draft), "theirs");
    let (arrived, release) = mac.server.gate(to("/actions"));
    mac.write_and_save_as(draft, "mine").await;
    arrived.await.unwrap();
    mac.write_and_save_as(draft, "mine, longer").await;
    mac.server.name_mailbox(mac.mailbox, Some("Zoë"));
    mac.engine.refresh_mailboxes();
    let store = mac.store();
    let knows = async {
        while store.mailboxes().unwrap()[0].name.is_none() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    let heard = tokio::time::timeout(Duration::from_secs(60), knows).await;
    heard.expect("it never heard of the name");

    mac.idle_after(|| release.send(()).unwrap()).await;

    assert_eq!(mac.on_server(), ["mine, longer", "theirs"]);
    let copy = &mac.server.drafts(mac.mailbox)[&mac.message(draft)];
    let us = address(&mac.server, mac.mailbox);
    assert_eq!(read(copy).from, format!("Zoë <{us}>"));
}

/// The server's rule keeps such names out. If one came all the same, it is still one person's.
#[tokio::test(start_paused = true)]
async fn no_name_adds_a_header_or_a_second_person() {
    for name in [
        "Zoë\r\nBcc: spy@example.org",
        "Zoë\nSender: spy@example.org\n\nHello",
        "Boss <boss@example.org>, Zoë",
        "boss@example.org",
        "\"Boss\" <boss@example.org>",
        "a@b.example, c@d.example;",
    ] {
        let mac = Mac::new().await;
        hears_of(&mac, Some(name)).await;
        mac.write_and_save(Uuid::now_v7(), "hello").await;

        let [(_, sender)] = &from(&mac)[..] else {
            panic!("{name:?}");
        };
        assert_eq!(*sender, address(&mac.server, mac.mailbox), "{name:?}");
        let drafts = mac.server.drafts(mac.mailbox);
        let parsed = posthouse_mime::parse(drafts.values().next().unwrap().as_bytes());
        assert_eq!(parsed.bcc.len(), 1, "the one that was typed: {name:?}");
        let raw = drafts.values().next().unwrap().as_bytes();
        assert!(!posthouse_mime::has_header(raw, &["Sender"]), "{name:?}");
    }
}
