//! A draft whose message went already says so to every Device, until somebody agrees that it goes
//! twice (docs/specs/sync-protocol.md, "A draft whose message went already").
//!
//! `Device` sends what an app from before this does, but where a test adds to it.

mod common;

use common::device::{Device, hash, rejected, send_draft};
use common::get_signed_in;
use common::mail::*;
use common::sender::Sender;
use posthouse_mime::{Draft, build_draft};
use posthouse_server::db::MIGRATOR;
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

/// What the engine builds for this text.
fn raw(text: &str) -> Vec<u8> {
    build_draft(&Draft {
        from: "Joel <joel@example.com>".into(),
        to: "Ann <ann@example.org>".into(),
        subject: "Lunch".into(),
        text: text.into(),
        date: 1_798_000_000,
        message_id: "1f0c@example.com".into(),
        ..Draft::default()
    })
}

/// The save was kept elsewhere, for this reason. Returns where.
fn saved_as(result: &Value, because: &str) -> Uuid {
    assert_eq!(result["status"], "applied", "{result}");
    assert_eq!(result["saved_because"], because, "{result}");
    result["saved_as"].as_str().unwrap().parse().unwrap()
}

fn saved(result: &Value) {
    assert_eq!(result["status"], "applied", "{result}");
    assert_eq!(result.get("saved_as"), None, "{result}");
}

/// Uploads and saves `raw` as this draft, with what a newer app adds.
async fn save_saying(
    mac: &Device,
    id: Uuid,
    base: Option<&[u8]>,
    raw: &[u8],
    says: &[&str],
) -> Value {
    mac.upload(raw).await;
    let mut save = json!({ "type": "save_draft", "message_id": id, "base_raw": base.map(hash),
                           "raw": hash(raw) });
    for name in says {
        save[*name] = json!(true);
    }
    mac.act(save).await
}

/// A Mac whose draft another sent, and the draft that its own text became.
async fn marked(db: &PgPool) -> (Sender, Device, Uuid) {
    let joel = Sender::allowed(db).await;
    let mac = Device::new(&joel).await;
    let first = raw("first");
    let sent = mac.draft(&first).await;
    saved(&mac.send(sent, &first).await);
    let copy = saved_as(&mac.save(sent, Some(&first), &raw("mine")).await, "sent");
    assert_eq!(mac.message(sent).await["was_sent"], json!(false));
    (joel, mac, copy)
}

async fn assert_marked(mac: &Device, id: Uuid, is_marked: bool) {
    assert_eq!(mac.message(id).await["was_sent"], json!(is_marked));
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_draft_kept_since_its_message_was_sent_says_so_whatever_is_done_to_it(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let mac = Device::new(&joel).await;
    let (first, mine) = (raw("first"), raw("mine"));
    let sent = mac.draft(&first).await;
    assert_marked(&mac, sent, false).await;
    saved(&mac.send(sent, &first).await);
    let since = version(&db, joel.mailbox).await;

    let result = mac.save(sent, Some(&first), &mine).await;

    let copy = saved_as(&result, "sent");
    assert_marked(&mac, copy, true).await;
    assert_marked(&mac, sent, false).await;
    // As a change too, of the version that the answer gives.
    let history = history(&db).await;
    let path = format!("/v1/mailboxes/{}/changes", joel.mailbox);
    let path = format!("{path}?since={since}&history={history}");
    let changes = get_signed_in(&mac.app, &path, &mac.token).await.body;
    assert_eq!(changes["messages"].as_array().unwrap().len(), 1);
    assert_eq!(changes["messages"][0]["was_sent"], json!(true));
    assert_eq!(changes["messages"][0]["version"], result["version"]);

    let edited = raw("mine, and more");
    saved(&mac.save(copy, Some(&mine), &edited).await);
    assert_marked(&mac, copy, true).await;
    let work = label(&db, joel.mailbox, "Work", None).await;
    mac.file(copy, &[work, mac.trash], &[]).await;
    assert_marked(&mac, copy, true).await;
    mac.file(copy, &[], &[mac.trash]).await;
    assert_marked(&mac, copy, true).await;

    // An app from before this says nothing of a yes, and couldn't send it at all if one were asked
    // for.
    saved(&mac.send(copy, &edited).await);
    assert_marked(&mac, copy, false).await;
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_draft_made_from_one_whose_message_went_already_says_so_too(db: PgPool) {
    let (_joel, mac, copy) = marked(&db).await;
    let (mine, theirs) = (raw("mine"), raw("theirs"));
    saved(&mac.save(copy, Some(&mine), &theirs).await);

    let changed = saved_as(&mac.save(copy, Some(&mine), &raw("2")).await, "changed");
    assert_marked(&mac, changed, true).await;

    // One that is no draft any more, and then one deleted for good.
    mac.file(changed, &[], &[mac.drafts]).await;
    let result = mac.save(changed, Some(&raw("2")), &raw("3")).await;
    assert_marked(&mac, saved_as(&result, "deleted"), true).await;
    mac.delete_forever(copy).await;
    let result = mac.save(copy, Some(&theirs), &raw("4")).await;
    assert_marked(&mac, saved_as(&result, "deleted"), true).await;

    // The same of a draft whose message never went.
    let other = mac.draft(&raw("other")).await;
    let changed = saved_as(&mac.save(other, None, &raw("5")).await, "changed");
    assert_marked(&mac, changed, false).await;
    mac.delete_forever(other).await;
    let result = mac.save(other, Some(&raw("other")), &raw("6")).await;
    assert_marked(&mac, saved_as(&result, "deleted"), false).await;
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_yes_that_comes_with_a_save_holds_for_every_device(db: PgPool) {
    let (joel, mac, copy) = marked(&db).await;
    let (mine, more) = (raw("mine"), raw("more"));
    let before = version(&db, joel.mailbox).await;

    // Nothing was typed since, so the server has this very text.
    let yes = save_saying(&mac, copy, Some(&mine), &mine, &["was_sent", "may_repeat"]).await;

    saved(&yes);
    assert_marked(&mac, copy, false).await;
    let after = version(&db, joel.mailbox).await;
    assert_eq!((after, &yes["version"]), (before + 1, &json!(after)));
    assert_eq!(mac.message(copy).await["version"], json!(after));
    // Said again, it is no news.
    save_saying(&mac, copy, Some(&mine), &mine, &["may_repeat"]).await;
    assert_eq!(version(&db, joel.mailbox).await, after);

    joel.pause().await;
    assert_eq!(
        rejected(&mac.send(copy, &mine).await),
        "sending-not-allowed"
    );
    assert_marked(&mac, copy, false).await;
    // A Device that has yet to hear of the yes doesn't take it back.
    saved(&save_saying(&mac, copy, Some(&mine), &more, &["was_sent"]).await);
    assert_marked(&mac, copy, false).await;
    let result = save_saying(&mac, copy, Some(&mine), &raw("2"), &["was_sent"]).await;
    assert_marked(&mac, saved_as(&result, "changed"), false).await;
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_yes_is_for_the_text_it_comes_with(db: PgPool) {
    let (_joel, mac, copy) = marked(&db).await;
    let (mine, theirs, yes) = (raw("mine"), raw("theirs"), ["was_sent", "may_repeat"]);
    saved(&mac.save(copy, Some(&mine), &theirs).await);

    let result = save_saying(&mac, copy, Some(&mine), &raw("2"), &yes).await;
    assert_marked(&mac, saved_as(&result, "changed"), false).await;
    assert_marked(&mac, copy, true).await;
    saved(&save_saying(&mac, copy, Some(&theirs), &raw("3"), &yes).await);
    assert_marked(&mac, copy, false).await;

    // It was for the message that had gone by then, and not for one that went since.
    saved(&mac.send(copy, &raw("3")).await);
    let result = save_saying(&mac, copy, Some(&raw("3")), &raw("4"), &yes).await;
    assert_marked(&mac, saved_as(&result, "sent"), true).await;
}

/// The send of the draft, for the first time, and what a newer app says of a yes.
async fn send_saying(mac: &Device, id: Uuid, raw: &[u8], may_repeat: bool) -> Value {
    let mut send = send_draft(id, raw, history(&mac.db).await);
    send["may_repeat"] = json!(may_repeat);
    send
}

/// A Device that knew nothing of the mark as somebody pressed Send says so. An older app says
/// nothing, and is refused nothing.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_send_nobody_was_asked_about_is_refused_if_the_message_went_already(db: PgPool) {
    let (joel, mac, copy) = marked(&db).await;
    let (mine, action) = (raw("mine"), Uuid::now_v7());
    let send = send_saying(&mac, copy, &mine, false).await;
    let before = mac.everything().await;

    let refused = mac.act_as(action, send.clone()).await;

    assert_eq!(rejected(&refused), "repeat-not-agreed");
    let at = version(&db, joel.mailbox).await;
    assert_eq!(refused["problem"]["version"], json!(at));
    assert_eq!(mac.everything().await, before);
    // Somebody says yes on another, and then this asks for its answer again.
    save_saying(&mac, copy, Some(&mine), &mine, &["may_repeat"]).await;
    let again = mac.act_as(action, send.clone()).await;
    assert_eq!(again["status"], "duplicate");
    assert_eq!(again["original"], refused);
    // It goes now, whether or not the Device has heard. It isn't refused later either.
    let action = Uuid::now_v7();
    let sent = mac.act_as(action, send.clone()).await;
    saved(&sent);
    assert_eq!(mac.act_as(action, send).await["original"], sent);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_send_somebody_agreed_to_goes_though_the_draft_is_marked(db: PgPool) {
    let (_joel, mac, copy) = marked(&db).await;
    let send = send_saying(&mac, copy, &raw("mine"), true).await;
    saved(&mac.act(send).await);
    assert_marked(&mac, copy, false).await;
}

/// It may have gone then, so a refusal could have the person send it again.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_send_first_tried_before_a_restore_isnt_refused_for_want_of_a_yes(db: PgPool) {
    let (_joel, mac, copy) = marked(&db).await;
    let send = send_saying(&mac, copy, &raw("mine"), false).await;
    restore(&db).await;
    history(&db).await;
    saved(&mac.act(send).await);
}

/// A restore lost it, or it went so long ago that nothing says so. Or a Device makes a new draft of
/// a text that the server wouldn't send since its draft had been sent.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_draft_that_the_server_knows_nothing_of_is_as_the_device_says(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let mac = Device::new(&joel).await;
    for (n, says, is_marked) in [
        (1, &["was_sent"][..], true),
        (2, &["was_sent", "may_repeat"], false),
        (3, &[], false),
    ] {
        let id = Uuid::from_u128(n);
        saved(&save_saying(&mac, id, None, &raw(&format!("new {n}")), says).await);
        assert_marked(&mac, id, is_marked).await;
        let (gone, base) = (Uuid::from_u128(n + 10), raw("base"));
        let result = save_saying(&mac, gone, Some(&base), &raw(&format!("{n}")), says).await;
        assert_marked(&mac, saved_as(&result, "deleted"), is_marked).await;
    }
}

/// The answer to a save was lost for so long that it goes under another ID. What it says is in
/// another draft, or has been sent.
#[sqlx::test(migrator = "MIGRATOR")]
async fn the_draft_that_has_the_text_already_says_so_if_it_is_one(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let mac = Device::new(&joel).await;
    let (first, theirs, mine) = (raw("first"), raw("theirs"), raw("mine"));
    let id = mac.draft(&first).await;
    saved(&mac.save(id, Some(&first), &theirs).await);
    let copy = saved_as(&mac.save(id, Some(&first), &mine).await, "changed");
    assert_marked(&mac, copy, false).await;
    saved(&mac.send(id, &theirs).await);

    let again = mac.save(id, Some(&first), &mine).await;

    assert_eq!(saved_as(&again, "sent"), copy);
    assert_marked(&mac, copy, true).await;
    assert_eq!(mac.message(copy).await["version"], again["version"]);
    saved(&mac.send(copy, &mine).await);
    let again = mac.save(id, Some(&first), &mine).await;
    assert_eq!(saved_as(&again, "sent"), copy);
    assert_marked(&mac, copy, false).await;
}
