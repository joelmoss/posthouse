//! The ingest worker: what a delivery from Postfix stores, threads and files
//! (docs/receiving-mail.md).

mod common;

use bytes::Bytes;
use common::checks::StandIns;
use common::mail::{label, mailbox, primary_address, version, workspace};
use common::setup;
use posthouse_server::db::MIGRATOR;
use posthouse_server::ingest::{Ingest, Outcome};
use sqlx::PgPool;
use uuid::Uuid;

/// A Mailbox with its Inbox and Junk labels, and an Address at a Verified
/// Domain delivering into it.
struct Box {
    workspace: Uuid,
    mailbox: Uuid,
    inbox: Uuid,
    junk: Uuid,
}

async fn mailbox_at(db: &PgPool, address: &str) -> Box {
    let workspace = workspace(db, "Moss household").await;
    let mailbox = mailbox(db, workspace).await;
    primary_address(db, workspace, mailbox, address).await;
    verify(db, address.split_once('@').unwrap().1).await;
    let inbox = label(db, mailbox, "Inbox", Some("inbox")).await;
    let junk = label(db, mailbox, "Junk", Some("junk")).await;
    Box {
        workspace,
        mailbox,
        inbox,
        junk,
    }
}

/// Another Address at an existing Domain, delivering into this Mailbox.
async fn another_address(db: &PgPool, mailbox: &Box, address: &str) {
    let (local_part, domain) = address.split_once('@').unwrap();
    sqlx::query(
        "INSERT INTO addresses (workspace_id, domain_id, mailbox_id, local_part)
         SELECT $1, id, $2, $4 FROM domains WHERE name = $3",
    )
    .bind(mailbox.workspace)
    .bind(mailbox.mailbox)
    .bind(domain)
    .bind(local_part)
    .execute(&mut setup(db).await)
    .await
    .unwrap();
}

async fn verify(db: &PgPool, domain: &str) {
    set_stage(db, domain, "verified").await;
}

async fn set_stage(db: &PgPool, domain: &str, stage: &str) {
    sqlx::query("UPDATE domains SET stage = $2, dbl_clean_at = now() WHERE name = $1")
        .bind(domain)
        .bind(stage)
        .execute(&mut setup(db).await)
        .await
        .unwrap();
}

/// A message as Postfix hands it over: its `Received` header first, then
/// Rspamd's verdict, then the sender's headers.
fn message(headers: &str, body: &str) -> Bytes {
    scanned(
        "no action",
        "default: False [0.40 / 15.00];\r\n\tMIME_GOOD(-0.10)[text/plain]",
        headers,
        body,
    )
}

fn scanned(action: &str, result: &str, headers: &str, body: &str) -> Bytes {
    let raw = format!(
        "Received: from mail.example.org (mail.example.org [192.0.2.1])\r\n\
         \tby mx.posthouse.test (Postfix) with ESMTP id 17B40C6D19\r\n\
         \tfor <joel@example.com>; Fri, 04 Dec 2026 19:26:09 +0000 (UTC)\r\n\
         {headers}\
         X-Rspamd-Action: {action}\r\n\
         X-Spamd-Result: {result}\r\n\
         \r\n\
         {body}\r\n"
    );
    Bytes::from(raw)
}

fn lunch() -> Bytes {
    message(
        "From: Ada Lovelace <ada@example.org>\r\n\
         To: joel@example.com\r\n\
         Subject: Lunch on Friday?\r\n\
         Message-ID: <lunch@example.org>\r\n\
         Date: Fri, 04 Dec 2026 09:00:00 +0000\r\n",
        "Are we still on?",
    )
}

fn ingest(db: &PgPool, stand_ins: &StandIns) -> Ingest {
    Ingest::new(db.clone(), stand_ins.storage())
}

/// A Message as the tests look at it.
#[derive(Debug, sqlx::FromRow)]
struct Stored {
    thread_id: Uuid,
    version: i64,
    subject: String,
    delivered_to: Vec<String>,
    labels: Vec<Uuid>,
}

async fn messages(db: &PgPool, mailbox: Uuid) -> Vec<Stored> {
    sqlx::query_as(
        "SELECT m.thread_id, m.version, m.subject, m.delivered_to,
                coalesce(array_agg(l.label_id) FILTER (WHERE l.label_id IS NOT NULL), '{}') AS labels
         FROM messages m
         LEFT JOIN message_labels l ON l.mailbox_id = m.mailbox_id AND l.message_id = m.id
         WHERE m.mailbox_id = $1
         GROUP BY m.mailbox_id, m.id
         ORDER BY m.id",
    )
    .bind(mailbox)
    .fetch_all(db)
    .await
    .unwrap()
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_message_arrives_in_the_inbox_at_a_new_version(db: PgPool) {
    let joel = mailbox_at(&db, "joel@example.com").await;
    let before = version(&db, joel.mailbox).await;
    let stand_ins = StandIns::default();

    let outcomes = ingest(&db, &stand_ins)
        .deliver(lunch(), &["joel@example.com".into()])
        .await;

    assert_eq!(outcomes, [Outcome::Delivered]);
    let stored = messages(&db, joel.mailbox).await;
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].subject, "Lunch on Friday?");
    assert_eq!(stored[0].labels, [joel.inbox]);
    assert_eq!(stored[0].delivered_to, ["joel@example.com"]);
    assert_eq!(stored[0].version, before + 1);
    assert_eq!(version(&db, joel.mailbox).await, before + 1);
    assert_eq!(stand_ins.blobs.objects().len(), 1);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn two_addresses_of_one_mailbox_make_one_message(db: PgPool) {
    let joel = mailbox_at(&db, "joel@example.com").await;
    another_address(&db, &joel, "hello@example.com").await;
    let before = version(&db, joel.mailbox).await;
    let stand_ins = StandIns::default();

    let outcomes = ingest(&db, &stand_ins)
        .deliver(
            lunch(),
            &["Joel+Lunch@example.com".into(), "hello@example.com".into()],
        )
        .await;

    assert_eq!(outcomes, [Outcome::Delivered, Outcome::Delivered]);
    let stored = messages(&db, joel.mailbox).await;
    assert_eq!(stored.len(), 1);
    assert_eq!(
        stored[0].delivered_to,
        ["hello@example.com", "joel+lunch@example.com"]
    );
    assert_eq!(version(&db, joel.mailbox).await, before + 1);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_copy_delivered_again_only_adds_its_recipients(db: PgPool) {
    let joel = mailbox_at(&db, "joel@example.com").await;
    another_address(&db, &joel, "hello@example.com").await;
    let stand_ins = StandIns::default();
    let ingest = ingest(&db, &stand_ins);
    ingest.deliver(lunch(), &["joel@example.com".into()]).await;
    let after_first = version(&db, joel.mailbox).await;

    let outcomes = ingest
        .deliver(
            lunch(),
            &["hello@example.com".into(), "joel@example.com".into()],
        )
        .await;

    assert_eq!(outcomes, [Outcome::Delivered, Outcome::Delivered]);
    let stored = messages(&db, joel.mailbox).await;
    assert_eq!(stored.len(), 1);
    assert_eq!(
        stored[0].delivered_to,
        ["hello@example.com", "joel@example.com"]
    );
    assert_eq!(stored[0].version, after_first, "a merge takes no version");
    assert_eq!(version(&db, joel.mailbox).await, after_first);
    assert_eq!(stand_ins.blobs.puts(), 1);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_message_without_a_message_id_delivered_again_merges(db: PgPool) {
    let joel = mailbox_at(&db, "joel@example.com").await;
    let stand_ins = StandIns::default();
    let ingest = ingest(&db, &stand_ins);
    let raw = message("From: ada@example.org\r\nSubject: No ID\r\n", "Hello");

    ingest
        .deliver(raw.clone(), &["joel@example.com".into()])
        .await;
    ingest.deliver(raw, &["joel@example.com".into()]).await;

    assert_eq!(messages(&db, joel.mailbox).await.len(), 1);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn each_workspace_gets_its_own_copy(db: PgPool) {
    let joel = mailbox_at(&db, "joel@example.com").await;
    let ada = mailbox_at(&db, "ada@example.net").await;
    let stand_ins = StandIns::default();

    let outcomes = ingest(&db, &stand_ins)
        .deliver(
            lunch(),
            &["joel@example.com".into(), "ada@example.net".into()],
        )
        .await;

    assert_eq!(outcomes, [Outcome::Delivered, Outcome::Delivered]);
    assert_eq!(
        messages(&db, joel.mailbox).await[0].delivered_to,
        ["joel@example.com"]
    );
    assert_eq!(
        messages(&db, ada.mailbox).await[0].delivered_to,
        ["ada@example.net"]
    );
    let objects = stand_ins.blobs.objects();
    assert_eq!(objects.len(), 2);
    for workspace in [joel.workspace, ada.workspace] {
        let prefix = format!("workspaces/{workspace}/raw/");
        assert_eq!(
            objects
                .keys()
                .filter(|name| name.starts_with(&prefix))
                .count(),
            1
        );
    }
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_recipient_gone_by_delivery_time_alone_is_refused(db: PgPool) {
    let joel = mailbox_at(&db, "joel@example.com").await;
    let ada = mailbox_at(&db, "ada@example.net").await;
    set_stage(&db, "example.net", "unverified").await;
    let stand_ins = StandIns::default();

    let outcomes = ingest(&db, &stand_ins)
        .deliver(
            lunch(),
            &[
                "ada@example.net".into(),
                "nobody@example.com".into(),
                "joel@example.com".into(),
            ],
        )
        .await;

    assert_eq!(
        outcomes,
        [
            Outcome::NoSuchAddress,
            Outcome::NoSuchAddress,
            Outcome::Delivered
        ]
    );
    assert_eq!(messages(&db, joel.mailbox).await.len(), 1);
    assert!(messages(&db, ada.mailbox).await.is_empty());
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_delivery_that_fails_after_storing_answers_try_later_and_the_retry_stores_one(
    db: PgPool,
) {
    let joel = mailbox_at(&db, "joel@example.com").await;
    let stand_ins = StandIns::default();
    let ingest = ingest(&db, &stand_ins).time_limit(std::time::Duration::from_millis(500));
    // Another write holds the Mailbox, so this delivery can't finish in time.
    let held = common::mail::begin(&db, joel.mailbox).await;

    let outcomes = ingest.deliver(lunch(), &["joel@example.com".into()]).await;

    assert_eq!(outcomes, [Outcome::TryLater]);
    assert_eq!(stand_ins.blobs.objects().len(), 1, "the message was stored");
    drop(held);
    let outcomes = ingest.deliver(lunch(), &["joel@example.com".into()]).await;
    assert_eq!(outcomes, [Outcome::Delivered]);
    assert_eq!(messages(&db, joel.mailbox).await.len(), 1);
    assert_eq!(stand_ins.blobs.puts(), 1);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_mailbox_without_its_label_answers_try_later(db: PgPool) {
    let workspace = workspace(&db, "Moss household").await;
    let mailbox = mailbox(&db, workspace).await;
    primary_address(&db, workspace, mailbox, "joel@example.com").await;
    verify(&db, "example.com").await;
    let stand_ins = StandIns::default();

    let outcomes = ingest(&db, &stand_ins)
        .deliver(lunch(), &["joel@example.com".into()])
        .await;

    assert_eq!(outcomes, [Outcome::TryLater]);
    assert!(messages(&db, mailbox).await.is_empty());
}

/// A message from Ada with this Message-ID, subject and `References`.
fn from_ada(message_id: &str, subject: &str, references: &[&str]) -> Bytes {
    let references = if references.is_empty() {
        String::new()
    } else {
        format!(
            "In-Reply-To: {}\r\nReferences: {}\r\n",
            references.last().unwrap(),
            references.join("\r\n ")
        )
    };
    message(
        &format!(
            "From: Ada Lovelace <ada@example.org>\r\n\
             To: joel@example.com\r\n\
             Subject: {subject}\r\n\
             Message-ID: {message_id}\r\n\
             {references}"
        ),
        "Hello",
    )
}

async fn deliver_to_joel(db: &PgPool, stand_ins: &StandIns, raw: Bytes) {
    let outcomes = ingest(db, stand_ins)
        .deliver(raw, &["joel@example.com".into()])
        .await;
    assert_eq!(outcomes, [Outcome::Delivered]);
}

/// The Message with this subject.
async fn by_subject(db: &PgPool, mailbox: Uuid, subject: &str) -> Stored {
    messages(db, mailbox)
        .await
        .into_iter()
        .find(|m| m.subject == subject)
        .unwrap_or_else(|| panic!("no Message {subject:?}"))
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_reply_joins_its_parents_thread(db: PgPool) {
    let joel = mailbox_at(&db, "joel@example.com").await;
    let stand_ins = StandIns::default();
    deliver_to_joel(&db, &stand_ins, from_ada("<a@x>", "Lunch", &[])).await;

    deliver_to_joel(&db, &stand_ins, from_ada("<b@x>", "Re: Lunch", &["<a@x>"])).await;

    let parent = by_subject(&db, joel.mailbox, "Lunch").await;
    let reply = by_subject(&db, joel.mailbox, "Re: Lunch").await;
    assert_eq!(reply.thread_id, parent.thread_id);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_reply_with_a_new_subject_starts_its_own_thread(db: PgPool) {
    let joel = mailbox_at(&db, "joel@example.com").await;
    let stand_ins = StandIns::default();
    deliver_to_joel(&db, &stand_ins, from_ada("<a@x>", "Lunch", &[])).await;

    deliver_to_joel(
        &db,
        &stand_ins,
        from_ada("<b@x>", "Dinner instead", &["<a@x>"]),
    )
    .await;

    let parent = by_subject(&db, joel.mailbox, "Lunch").await;
    let reply = by_subject(&db, joel.mailbox, "Dinner instead").await;
    assert_ne!(reply.thread_id, parent.thread_id);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_late_parent_merges_the_threads_it_links(db: PgPool) {
    let joel = mailbox_at(&db, "joel@example.com").await;
    let stand_ins = StandIns::default();
    deliver_to_joel(&db, &stand_ins, from_ada("<b@x>", "Re: Lunch", &["<a@x>"])).await;
    deliver_to_joel(&db, &stand_ins, from_ada("<c@x>", "RE: lunch", &["<a@x>"])).await;
    deliver_to_joel(
        &db,
        &stand_ins,
        from_ada("<d@x>", "Re: Breakfast", &["<a@x>"]),
    )
    .await;
    let first = by_subject(&db, joel.mailbox, "Re: Lunch").await;
    let second = by_subject(&db, joel.mailbox, "RE: lunch").await;
    assert_ne!(first.thread_id, second.thread_id);

    deliver_to_joel(&db, &stand_ins, from_ada("<a@x>", "Lunch", &[])).await;

    let now = version(&db, joel.mailbox).await;
    let parent = by_subject(&db, joel.mailbox, "Lunch").await;
    let first = by_subject(&db, joel.mailbox, "Re: Lunch").await;
    let second = by_subject(&db, joel.mailbox, "RE: lunch").await;
    let other = by_subject(&db, joel.mailbox, "Re: Breakfast").await;
    assert_eq!(
        parent.thread_id, first.thread_id,
        "the earlier Thread is kept"
    );
    assert_eq!(second.thread_id, first.thread_id);
    assert_eq!(second.version, now, "a moved Message takes the new version");
    assert!(first.version < now, "one that stays keeps its version");
    assert_ne!(
        other.thread_id, first.thread_id,
        "a changed subject stays apart"
    );
    let threads: i64 = sqlx::query_scalar("SELECT count(*) FROM threads WHERE mailbox_id = $1")
        .bind(joel.mailbox)
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(threads, 2, "the emptied Thread is gone");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn only_the_last_100_references_are_followed(db: PgPool) {
    let joel = mailbox_at(&db, "joel@example.com").await;
    let stand_ins = StandIns::default();
    deliver_to_joel(&db, &stand_ins, from_ada("<a@x>", "Lunch", &[])).await;
    let mut references: Vec<String> = vec!["<a@x>".into()];
    references.extend((0..100).map(|i| format!("<gap{i}@x>")));
    references.push("<c@x>".into());
    let references: Vec<&str> = references.iter().map(String::as_str).collect();

    deliver_to_joel(&db, &stand_ins, from_ada("<z@x>", "Re: Lunch", &references)).await;

    let oldest = by_subject(&db, joel.mailbox, "Lunch").await;
    let reply = by_subject(&db, joel.mailbox, "Re: Lunch").await;
    assert_ne!(reply.thread_id, oldest.thread_id);
}

const CLEAN: &str = "default: False [0.40 / 15.00];\r\n\tMIME_GOOD(-0.10)[text/plain]";

async fn labels_of(db: &PgPool, joel: &Box, raw: Bytes) -> Vec<Uuid> {
    deliver_to_joel(db, &StandIns::default(), raw.clone()).await;
    let subject = posthouse_mime::parse(&raw).subject;
    by_subject(db, joel.mailbox, &subject).await.labels
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn mail_rspamd_marks_as_spam_is_filed_as_junk(db: PgPool) {
    let joel = mailbox_at(&db, "joel@example.com").await;

    for action in ["add header", "rewrite subject"] {
        let headers = format!("Subject: {action}\r\n");
        let raw = scanned(action, CLEAN, &headers, "Buy now");
        assert_eq!(labels_of(&db, &joel, raw).await, [joel.junk], "{action}");
    }
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn mail_failing_dmarc_under_quarantine_is_filed_as_junk(db: PgPool) {
    let joel = mailbox_at(&db, "joel@example.com").await;
    let failed = "default: False [3.50 / 15.00];\r\n\tDMARC_POLICY_QUARANTINE(1.50)[example.org : No valid SPF, No valid DKIM,quarantine];\r\n\tMIME_GOOD(-0.10)[text/plain]";
    let named =
        "default: False [0.40 / 15.00];\r\n\tHFILTER_HELO_5(0.00)[DMARC_POLICY_QUARANTINE(1.00)]";

    let raw = scanned("no action", failed, "Subject: Failed\r\n", "Hi");
    assert_eq!(labels_of(&db, &joel, raw).await, [joel.junk]);
    let raw = scanned("no action", named, "Subject: Named\r\n", "Hi");
    assert_eq!(
        labels_of(&db, &joel, raw).await,
        [joel.inbox],
        "only a symbol's name counts"
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn only_the_top_verdict_is_read(db: PgPool) {
    let joel = mailbox_at(&db, "joel@example.com").await;
    let forged = "X-Rspamd-Action: add header\r\n\
                  X-Spamd-Result: default: True [99.00 / 15.00];\r\n\tDMARC_POLICY_QUARANTINE(1.00)[]\r\n";
    let raw = scanned("no action", CLEAN, "Subject: Forged below\r\n", "Hi");
    let raw = Bytes::from(String::from_utf8(raw.to_vec()).unwrap().replacen(
        "\r\n\r\n",
        &format!("\r\n{forged}\r\n"),
        1,
    ));

    assert_eq!(labels_of(&db, &joel, raw).await, [joel.inbox]);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn unscanned_mail_goes_to_the_inbox(db: PgPool) {
    let joel = mailbox_at(&db, "joel@example.com").await;
    let raw = Bytes::from_static(b"From: ada@example.org\r\nSubject: Unscanned\r\n\r\nHi\r\n");

    assert_eq!(labels_of(&db, &joel, raw).await, [joel.inbox]);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn junk_is_never_threaded_with_other_mail(db: PgPool) {
    let joel = mailbox_at(&db, "joel@example.com").await;
    let stand_ins = StandIns::default();
    deliver_to_joel(&db, &stand_ins, from_ada("<a@x>", "Lunch", &[])).await;
    let junk = scanned(
        "add header",
        CLEAN,
        "Subject: Re: Lunch\r\nMessage-ID: <j@x>\r\nIn-Reply-To: <a@x>\r\n",
        "Buy now",
    );
    deliver_to_joel(&db, &stand_ins, junk).await;
    deliver_to_joel(&db, &stand_ins, from_ada("<b@x>", "RE: Lunch", &["<j@x>"])).await;

    let parent = by_subject(&db, joel.mailbox, "Lunch").await;
    let junk = by_subject(&db, joel.mailbox, "Re: Lunch").await;
    let reply = by_subject(&db, joel.mailbox, "RE: Lunch").await;
    assert_ne!(junk.thread_id, parent.thread_id, "Junk joins no Thread");
    assert_ne!(reply.thread_id, junk.thread_id, "no Thread joins Junk's");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_malformed_message_is_stored(db: PgPool) {
    let joel = mailbox_at(&db, "joel@example.com").await;
    let raw = message(
        "From: \"Ada\0\" <ada\0@example.org>\r\n\
         Subject: Broken\0 \r\n\
         Date: Fri, 04 Dec 99999 09:00:00 +0000\r\n\
         Content-Type: multipart/mixed; boundary=\"never-closed\"\r\n",
        "--never-closed\r\nContent-Type: text/plain\r\n\r\nNul\0 here\r\n--never",
    );

    deliver_to_joel(&db, &StandIns::default(), raw).await;

    let stored = messages(&db, joel.mailbox).await;
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].subject, "Broken");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn ingest_acts_under_postfixs_queue_id(db: PgPool) {
    let joel = mailbox_at(&db, "joel@example.com").await;

    deliver_to_joel(&db, &StandIns::default(), lunch()).await;

    let actor: String = sqlx::query_scalar(
        "SELECT actor FROM audit_entries WHERE table_name = 'workspace_keys' AND workspace_id = $1",
    )
    .bind(joel.workspace)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(actor, "ingest: 17B40C6D19");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn rspamds_action_alone_files_spam_as_junk(db: PgPool) {
    let joel = mailbox_at(&db, "joel@example.com").await;
    // Each verdict header is read on its own.
    let raw = Bytes::from_static(
        b"X-Rspamd-Action: add header\r\nFrom: ada@example.org\r\nSubject: Action only\r\n\r\nHi\r\n",
    );

    assert_eq!(labels_of(&db, &joel, raw).await, [joel.junk]);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_verdict_header_with_space_before_its_colon_is_not_rspamds(db: PgPool) {
    let joel = mailbox_at(&db, "joel@example.com").await;
    // Rspamd strips only its headers' exact names, so a copy named with a
    // space before the colon survives, above Rspamd's own.
    let raw = scanned(
        "add header",
        CLEAN,
        "X-Rspamd-Action : no action\r\nX-Spamd-Result : default: False [0.00 / 15.00]\r\nSubject: Spaced\r\n",
        "Buy now",
    );

    assert_eq!(labels_of(&db, &joel, raw).await, [joel.junk]);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn one_delivery_stops_at_its_overall_deadline(db: PgPool) {
    let joel = mailbox_at(&db, "joel@example.com").await;
    let ada = mailbox_at(&db, "ada@example.net").await;
    let stand_ins = StandIns::default();
    let ingest = ingest(&db, &stand_ins)
        .time_limit(std::time::Duration::from_secs(30))
        .deadline(std::time::Duration::from_millis(500));
    let held = common::mail::begin(&db, joel.mailbox).await;

    let outcomes = ingest
        .deliver(
            lunch(),
            &["joel@example.com".into(), "ada@example.net".into()],
        )
        .await;

    assert_eq!(outcomes, [Outcome::TryLater, Outcome::TryLater]);
    assert!(
        messages(&db, ada.mailbox).await.is_empty(),
        "past the deadline, nothing is tried"
    );
    drop(held);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_quoted_local_part_finds_its_base_address(db: PgPool) {
    let joel = mailbox_at(&db, "joel@example.com").await;

    let outcomes = ingest(&db, &StandIns::default())
        .deliver(lunch(), &["\"Joel+News letter\"@example.com".into()])
        .await;

    assert_eq!(outcomes, [Outcome::Delivered]);
    assert_eq!(messages(&db, joel.mailbox).await.len(), 1);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_reply_finds_a_parent_whose_message_id_holds_a_nul(db: PgPool) {
    let joel = mailbox_at(&db, "joel@example.com").await;
    let stand_ins = StandIns::default();
    deliver_to_joel(&db, &stand_ins, from_ada("<a\0b@x>", "Lunch", &[])).await;

    deliver_to_joel(
        &db,
        &stand_ins,
        from_ada("<c@x>", "Re: Lunch", &["<a\0b@x>"]),
    )
    .await;

    let parent = by_subject(&db, joel.mailbox, "Lunch").await;
    let reply = by_subject(&db, joel.mailbox, "Re: Lunch").await;
    assert_eq!(reply.thread_id, parent.thread_id);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_span_whose_type_holds_a_nul_isnt_kept(db: PgPool) {
    let joel = mailbox_at(&db, "joel@example.com").await;
    let raw = message(
        "From: ada@example.org\r\n\
         To: joel@example.com\r\n\
         Subject: Figures\r\n\
         MIME-Version: 1.0\r\n\
         Content-Type: multipart/mixed; boundary=\"b\"\r\n",
        "--b\r\n\
         Content-Type: text/plain\r\n\
         \r\n\
         See attached.\r\n\
         --b\r\n\
         Content-Type: text/csv; charset=\"utf\0-8\"; name=\"a.csv\"\r\n\
         Content-Disposition: attachment; filename=\"a.csv\"\r\n\
         \r\n\
         one,two\r\n\
         --b\r\n\
         Content-Type: text/csv; name=\"b.csv\"\r\n\
         Content-Disposition: attachment; filename=\"b.csv\"\r\n\
         \r\n\
         three,four\r\n\
         --b--",
    );

    deliver_to_joel(&db, &StandIns::default(), raw).await;

    let spans: serde_json::Value =
        sqlx::query_scalar("SELECT attachment_spans FROM messages WHERE mailbox_id = $1")
            .bind(joel.mailbox)
            .fetch_one(&db)
            .await
            .unwrap();
    // Stripped, its type would differ from what parsing the whole message
    // gives, so a download finds that part by parsing instead.
    assert!(spans.get("2").is_none(), "{spans}");
    assert!(spans.get("3").is_some(), "{spans}");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn each_attachments_span_is_kept_under_its_part_number(db: PgPool) {
    let joel = mailbox_at(&db, "joel@example.com").await;
    let raw = Bytes::from_static(include_bytes!("../../mime/tests/samples/attachments.eml"));

    deliver_to_joel(&db, &StandIns::default(), raw.clone()).await;

    let spans: serde_json::Value =
        sqlx::query_scalar("SELECT attachment_spans FROM messages WHERE mailbox_id = $1")
            .bind(joel.mailbox)
            .fetch_one(&db)
            .await
            .unwrap();
    let span = &spans["2"];
    assert_eq!(span["encoding"], "base64", "{spans}");
    let (start, end) = (
        span["start"].as_u64().unwrap(),
        span["end"].as_u64().unwrap(),
    );
    let encoded = String::from_utf8_lossy(&raw[start as usize..end as usize]);
    assert!(
        encoded.trim_start().starts_with("JVBER"),
        "a PDF, base64: {encoded:.20}"
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_stalled_recipient_lookup_stops_at_the_deadline(db: PgPool) {
    mailbox_at(&db, "joel@example.com").await;
    let stand_ins = StandIns::default();
    let ingest = ingest(&db, &stand_ins).deadline(std::time::Duration::from_millis(500));
    let mut locked = db.begin().await.unwrap();
    sqlx::query("LOCK TABLE addresses IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *locked)
        .await
        .unwrap();

    let recipients = ["joel@example.com".to_owned()];
    let delivery = ingest.deliver(lunch(), &recipients);
    let outcomes = tokio::time::timeout(std::time::Duration::from_secs(10), delivery)
        .await
        .expect("the lookup is bounded by the deadline");

    assert_eq!(outcomes, [Outcome::TryLater]);
}
