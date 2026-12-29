//! Suppressed addresses (docs/sending-mail.md): what makes one, that a send to one is refused
//! whole, and the operator's commands.

mod common;

use bytes::Bytes;
use common::device::{Device, rejected, send_draft};
use common::mail::{history, label, mailbox, primary_address, restore, workspace};
use common::reports::{
    END_OF_DATA, Failed, Listening, NO_SUCH, RCPT, for_people, report_on, report_saying,
};
use common::sender::{FROM, MESSAGE, Sender};
use common::setup;
use posthouse_protocol::Addresses;
use posthouse_server::audit::Actor;
use posthouse_server::db::MIGRATOR;
use posthouse_server::deliver::{self, Refused, Settle};
use posthouse_server::ingest::{Ingest, Outcome};
use posthouse_server::{sending, suppressed};
use serde_json::{Value, json};
use sqlx::PgPool;
use std::process::{Command, Output};
use std::time::Duration;
use uuid::Uuid;

const ANN_IS_UNKNOWN: Failed<'static> = ("ann@example.org", "5.1.1", NO_SUCH);

/// Another Address of Joel's Workspace, with a Mailbox of its own.
const SHOP: &str = "shop@example.com";
/// Somebody in another Workspace.
const EVE: &str = "eve@example.net";

/// A message to these, in its Bcc.
fn message(from: &str, bcc: &str) -> String {
    format!("From: {from}\r\nBcc: {bcc}\r\nSubject: Lunch\r\n\r\nHello\r\n")
}

async fn send_from(joel: &Sender, from: &str, to: &str) -> Result<Uuid, Refused> {
    let actor = Actor::Operator("send a message file".into());
    let raw = message(from, to).into_bytes();
    deliver::send(&joel.db, &joel.stand_ins.storage(), &actor, from, raw).await
}

/// Whom the send was refused for.
fn refused_for(sent: Result<Uuid, Refused>) -> Vec<String> {
    match sent {
        Err(Refused::Suppressed(Addresses(who))) => who,
        other => panic!("{other:?}"),
    }
}

async fn addresses(joel: &Sender) -> Vec<String> {
    let listed = suppressed::list(&joel.db, joel.workspace).await.unwrap();
    listed.into_iter().map(|one| one.address).collect()
}

async fn count(db: &PgPool, sql: &'static str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(db).await.unwrap()
}

/// Joel, and a Delivery of his to Ann, Bob and Cat, which Postfix has.
async fn handed_over(db: &PgPool) -> (Sender, Uuid) {
    let joel = Sender::allowed(db).await;
    let delivery = joel.send(MESSAGE).await.unwrap();
    joel.work().await;
    assert_eq!(joel.state(delivery).await, "handed_over");
    (joel, delivery)
}

async fn report(joel: &Sender, delivery: Uuid, failed: &[Failed<'_>]) {
    let answer = Listening::start(joel)
        .await
        .bring(&report_on(delivery, failed))
        .await;
    assert_eq!(answer, "250 2.0.0 Delivered");
}

/// Joel, once Postfix has reported that Ann's address doesn't exist.
async fn ann_suppressed(db: &PgPool) -> Sender {
    let (joel, delivery) = handed_over(db).await;
    report(&joel, delivery, &[ANN_IS_UNKNOWN]).await;
    joel
}

/// Gives the Workspace a Mailbox that [`SHOP`] delivers into.
async fn open_shop(joel: &Sender) -> Uuid {
    let shop = mailbox(&joel.db, joel.workspace).await;
    sqlx::query(
        "INSERT INTO addresses (workspace_id, domain_id, mailbox_id, local_part)
         SELECT workspace_id, id, $1, 'shop' FROM domains WHERE workspace_id = $2",
    )
    .bind(shop)
    .bind(joel.workspace)
    .execute(&mut setup(&joel.db).await)
    .await
    .unwrap();
    for (name, role) in [("Sent", "sent"), ("Inbox", "inbox")] {
        label(&joel.db, shop, name, Some(role)).await;
    }
    shop
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_report_that_an_address_doesnt_exist_suppresses_it_for_that_workspace_only(db: PgPool) {
    let joel = ann_suppressed(&db).await;
    assert_eq!(addresses(&joel).await, ["ann@example.org"]);

    assert_eq!(
        refused_for(joel.send(MESSAGE).await),
        ["ann@example.org"],
        "from the same Mailbox"
    );
    open_shop(&joel).await;
    assert_eq!(
        refused_for(send_from(&joel, SHOP, "ann@example.org").await),
        ["ann@example.org"],
        "from another"
    );
    // To anybody else, it may.
    send_from(&joel, FROM, "bob@example.org").await.unwrap();

    let theirs = workspace(&db, "Elsewhere").await;
    let eve = mailbox(&db, theirs).await;
    primary_address(&db, theirs, eve, EVE).await;
    label(&db, eve, "Sent", Some("sent")).await;
    joel.stage("sending_ready").await;
    sending::allow(&db, theirs, "tests").await.unwrap();
    send_from(&joel, EVE, "ann@example.org").await.unwrap();
}

/// The unit test of `suppressed` has every status. This is that a report is read so.
#[sqlx::test(migrator = "MIGRATOR")]
async fn no_other_failure_suppresses_anything(db: PgPool) {
    let (joel, delivery) = handed_over(&db).await;
    let failures = [
        [
            ("ann@example.org", "5.2.2", "smtp; 552 5.2.2 Full"),
            ("bob@example.org", "5.7.1", "smtp; 550 5.7.1 Spam"),
            ("cat@example.net", "4.2.0", "smtp; 450 4.2.0 Later"),
        ],
        [
            ("ann@example.org", "5.1.1", "X-Postfix; unknown user"),
            ("bob@example.org", "5.0.0", "smtp; 550 No"),
            ("cat@example.net", "4.4.1", "X-Postfix; timed out"),
        ],
    ];
    for failed in failures {
        report(&joel, delivery, &failed).await;
    }
    assert_eq!(
        count(&db, "SELECT count(*) FROM failed_recipients").await,
        6
    );
    assert_eq!(addresses(&joel).await, [""; 0]);

    // Nor does the server's own report, though our own Postfix said the same as another might.
    joel.postfix
        .refuse(Some(("bob@example.org", "550 5.1.1 No such address")));
    let failed = joel.send(MESSAGE).await.unwrap();
    joel.last_attempt().await;
    joel.work().await;
    assert_eq!(joel.state(failed).await, "failed");
    joel.work().await;
    assert_eq!(count(&db, "SELECT count(*) FROM delivery_reports").await, 3);
    assert_eq!(addresses(&joel).await, [""; 0]);
    joel.send(MESSAGE).await.unwrap();
}

/// A server that has taken every recipient can refuse the message with the status of one it doesn't
/// have. Postfix then gives that to them all, and only says to people which command was refused.
#[sqlx::test(migrator = "MIGRATOR")]
async fn only_a_recipient_refused_by_name_is_suppressed(db: PgPool) {
    let (joel, delivery) = handed_over(&db).await;
    let postfix = Listening::start(&joel).await;
    let id = format!("{delivery}:1");
    let bob: Failed = ("bob@example.org", "5.1.10", "smtp; 550 5.1.10 No such user");
    let ann = for_people(&ANN_IS_UNKNOWN, END_OF_DATA);
    let both = [ANN_IS_UNKNOWN, bob];

    let refused_after = [ann.clone(), for_people(&bob, END_OF_DATA)];
    let said = report_saying(&id, &id, &refused_after, &both);
    assert_eq!(postfix.bring(&said).await, "250 2.0.0 Delivered");
    // As a Postfix would whose words we don't know.
    postfix.bring(&report_saying(&id, &id, &[], &both)).await;
    assert_eq!(addresses(&joel).await, [""; 0]);

    let one_by_name = [ann, for_people(&bob, RCPT)];
    let said = report_saying(&id, &id, &one_by_name, &both);
    postfix.bring(&said).await;
    assert_eq!(addresses(&joel).await, ["bob@example.org"]);
    // Both are on record all the same.
    assert_eq!(
        count(&db, "SELECT count(*) FROM failed_recipients").await,
        6
    );
}

/// The same bytes suppress when Postfix brings them, and not when they come as anybody can send
/// mail:
/// to another Mailbox of the Workspace as they are, and to Joel's with the line port 25 adds.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_genuine_report_suppresses_nothing_when_it_comes_from_outside(db: PgPool) {
    let (joel, delivery) = handed_over(&db).await;
    open_shop(&joel).await;
    let genuine = report_on(delivery, &[ANN_IS_UNKNOWN]);
    let through = format!("Received: from mail.example.org by mx.posthouse.test\r\n{genuine}");

    let ingest = Ingest::new(db.clone(), joel.stand_ins.storage());
    for (copy, to) in [(genuine.clone(), SHOP), (through, FROM)] {
        let outcomes = ingest.deliver(Bytes::from(copy), &[to.into()]).await;
        assert_eq!(outcomes, [Outcome::Delivered], "{to}");
    }
    assert_eq!(addresses(&joel).await, [""; 0]);
    joel.send(MESSAGE).await.unwrap();

    let answer = Listening::start(&joel).await.bring(&genuine).await;
    assert_eq!(answer, "250 2.0.0 Delivered");
    assert_eq!(addresses(&joel).await, ["ann@example.org"]);
}

/// Mail to one of our own Domains comes back to the outbound Postfix from our own port 25.
#[sqlx::test(migrator = "MIGRATOR")]
async fn an_address_that_one_of_our_own_domains_doesnt_have_is_suppressed(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let delivery = send_from(&joel, FROM, "nobody@example.com").await.unwrap();
    joel.work().await;
    let said = "smtp; 550 5.1.1 <nobody@example.com>: Recipient address\r\n    \
                rejected: No such address";

    report(&joel, delivery, &[("nobody@example.com", "5.1.1", said)]).await;

    assert_eq!(addresses(&joel).await, ["nobody@example.com"]);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_report_that_cant_be_filed_suppresses_nothing_until_it_is(db: PgPool) {
    let (joel, delivery) = handed_over(&db).await;
    let postfix = Listening::start(&joel).await;
    let said = report_on(delivery, &[ANN_IS_UNKNOWN]);
    joel.sql(
        "CREATE FUNCTION fail_file() RETURNS trigger LANGUAGE plpgsql AS
             $$ BEGIN RAISE EXCEPTION 'it cannot be filed'; END $$;
         CREATE TRIGGER fail_file AFTER INSERT ON messages
             FOR EACH ROW EXECUTE FUNCTION fail_file();",
    )
    .await;
    assert!(postfix.bring(&said).await.starts_with("451 "));
    assert_eq!(addresses(&joel).await, [""; 0]);

    joel.sql("DROP TRIGGER fail_file ON messages").await;
    postfix.bring(&said).await;

    assert_eq!(addresses(&joel).await, ["ann@example.org"]);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn the_list_outlives_its_mailbox_and_goes_with_its_workspace(db: PgPool) {
    let joel = ann_suppressed(&db).await;
    open_shop(&joel).await;
    let mut conn = setup(&db).await;
    for sql in [
        "DELETE FROM addresses WHERE mailbox_id = $1",
        "DELETE FROM mailboxes WHERE id = $1",
    ] {
        sqlx::query(sql)
            .bind(joel.mailbox)
            .execute(&mut conn)
            .await
            .unwrap();
    }
    assert_eq!(
        count(&db, "SELECT count(*) FROM failed_recipients").await,
        0
    );
    assert_eq!(
        refused_for(send_from(&joel, SHOP, "ann@example.org").await),
        ["ann@example.org"]
    );

    // As a sign-up that takes a Domain over does, but for the job that removes its key.
    for sql in [
        "SET session_replication_role = replica",
        "DELETE FROM dkim_keys",
        "SET session_replication_role = DEFAULT",
        "DELETE FROM addresses",
        "DELETE FROM mailboxes",
        "DELETE FROM domains",
        "DELETE FROM workspaces",
    ] {
        sqlx::query(sql).execute(&mut conn).await.unwrap();
    }
    assert_eq!(
        count(&db, "SELECT count(*) FROM suppressed_addresses").await,
        0
    );
}

/// Case is ignored, beyond ASCII too, and nothing else is.
#[sqlx::test(migrator = "MIGRATOR")]
async fn an_address_is_the_same_in_any_case_and_with_a_tag_is_another(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let to = "Ann+News@Example.org, ZOË@example.org";
    let delivery = send_from(&joel, FROM, to).await.unwrap();
    joel.work().await;
    let failed = [
        ("ann+news@example.org", "5.1.1", NO_SUCH),
        ("zoë@example.org", "5.1.1", NO_SUCH),
    ];
    report(&joel, delivery, &failed).await;
    assert_eq!(
        addresses(&joel).await,
        ["ann+news@example.org", "zoë@example.org"]
    );

    // Named as this message has them, and in its order.
    let to = "bob@example.org, Zoë@EXAMPLE.org, ANN+news@example.org";
    assert_eq!(
        refused_for(send_from(&joel, FROM, to).await),
        ["Zoë@EXAMPLE.org", "ANN+news@example.org"]
    );
    for other in [
        "ann@example.org",
        "ann+new@example.org",
        "annnews@example.org",
    ] {
        send_from(&joel, FROM, other).await.unwrap();
    }
}

/// The rule by which a message has each recipient once, and a report's are found in its Delivery.
/// For a sigma at the end of a word, Postgres has another.
async fn case_is_ignored(db: PgPool, first: &str, then: &str) {
    let joel = Sender::allowed(&db).await;
    let delivery = send_from(&joel, FROM, first).await.unwrap();
    joel.work().await;
    report(&joel, delivery, &[(then, "5.1.1", NO_SUCH)]).await;

    assert_eq!(refused_for(send_from(&joel, FROM, then).await), [then]);
    assert_eq!(refused_for(send_from(&joel, FROM, first).await), [first]);
    assert!(clear(&joel, then).await);
    assert!(!clear(&joel, first).await);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn case_is_ignored_by_one_rule_from_upper_to_lower(db: PgPool) {
    case_is_ignored(db, "ΟΔΟΣ@example.org", "οδος@example.org").await;
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn case_is_ignored_by_one_rule_from_lower_to_upper(db: PgPool) {
    case_is_ignored(db, "οδος@example.org", "ΟΔΟΣ@example.org").await;
}

/// Nobody else is sent it either, and only `addresses` says who it is about.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_devices_send_is_refused_whole_and_names_whom(db: PgPool) {
    let joel = ann_suppressed(&db).await;
    let mac = Device::new(&joel).await;
    let raw = message(FROM, "bob@example.org, Ann@example.org").into_bytes();
    let id = mac.draft(&raw).await;
    let before = mac.everything().await;
    let (action, send) = (Uuid::now_v7(), send_draft(id, &raw, history(&db).await));

    let result = mac.act_as(action, send.clone()).await;

    assert_eq!(rejected(&result), "suppressed-address");
    assert_eq!(mac.everything().await, before);
    let mut problem = result["problem"].clone();
    assert_eq!(problem["addresses"], json!(["Ann@example.org"]));
    problem.as_object_mut().unwrap().remove("addresses");
    assert_eq!(
        problem,
        json!({
            "type": "https://posthouse.email/problems/suppressed-address",
            "title": "Somebody it is to has an address that doesn't exist",
            "status": 422,
            "detail": "earlier mail to 1 of its recipients was refused since the address doesn't \
                       exist, so it was sent to nobody"
        })
    );
    // The ID keeps its result, addresses and all.
    assert_eq!(mac.act_as(action, send.clone()).await["original"], result);

    assert!(clear(&joel, "ann@example.org").await);
    assert_eq!(mac.act(send).await["status"], "applied");
}

/// The first try may have gone, and the person would send a second copy.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_send_first_tried_before_a_restore_isnt_refused_for_it(db: PgPool) {
    let joel = ann_suppressed(&db).await;
    let mac = Device::new(&joel).await;
    let raw = message(FROM, "ann@example.org").into_bytes();
    let id = mac.draft(&raw).await;
    let before = history(&db).await;
    restore(&db).await;
    history(&db).await;
    sending::turn_on(&db, "tests").await.unwrap();

    let result = mac.act(send_draft(id, &raw, before)).await;

    assert_eq!(result["status"], "applied", "{result}");
    let delivery: Uuid = sqlx::query_scalar("SELECT id FROM deliveries WHERE state = 'uncertain'")
        .fetch_one(&db)
        .await
        .unwrap();
    // Joel has it sent, and it goes, since the job doesn't ask who is suppressed.
    assert!(joel.settle(delivery, 1, Settle::Resend).await);
    joel.work().await;
    assert_eq!(joel.state(delivery).await, "handed_over");
}

/// Waits until these are what waits for a lock, each named by a part of its query.
async fn blocked(db: &PgPool, parts: &[&str]) {
    let waiting = "SELECT query FROM pg_stat_activity
                   WHERE datname = current_database() AND wait_event_type = 'Lock'";
    let mut queries: Vec<String> = Vec::new();
    for _ in 0..1000 {
        queries = sqlx::query_scalar(waiting).fetch_all(db).await.unwrap();
        let is_there = |part: &&str| queries.iter().any(|query| query.contains(part));
        if queries.len() == parts.len() && parts.iter().all(is_there) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("not {parts:?}, but {queries:#?}");
}

/// What a report waits with for the Workspace's row, and a send.
const REPORT_ASKS: &str = "FROM workspaces WHERE id = $1 FOR NO KEY UPDATE";
const SEND_ASKS: &str = "FOR SHARE OF w";
/// What both write after they have the row.
const LABELS: &str = "message_labels";

/// A report about mail from the shop, and a send from Joel's Mailbox, which no lock on a Mailbox
/// keeps apart. Whichever is first is stopped before it commits, and the other must wait for the
/// Workspace's row, and nothing else.
async fn race(db: PgPool, report_first: bool) {
    let joel = Sender::allowed(&db).await;
    let mac = Device::new(&joel).await;
    open_shop(&joel).await;
    let delivery = send_from(&joel, SHOP, "ann@example.org").await.unwrap();
    joel.work().await;
    let raw = message(FROM, "ann@example.org").into_bytes();
    let id = mac.draft(&raw).await;
    let postfix = Listening::start(&joel).await;
    let mut held = db.begin().await.unwrap();
    sqlx::query("LOCK TABLE message_labels IN EXCLUSIVE MODE")
        .execute(&mut *held)
        .await
        .unwrap();

    let send = async { mac.send(id, &raw).await };
    let report = async { postfix.bring(&report_on(delivery, &[ANN_IS_UNKNOWN])).await };
    let (result, answer) = if report_first {
        let second = async {
            blocked(&db, &[LABELS]).await;
            send.await
        };
        let letting_go = async {
            blocked(&db, &[LABELS, SEND_ASKS]).await;
            held.rollback().await.unwrap();
        };
        let (answer, result, ()) = tokio::join!(report, second, letting_go);
        (result, answer)
    } else {
        let second = async {
            blocked(&db, &[LABELS]).await;
            report.await
        };
        let letting_go = async {
            blocked(&db, &[LABELS, REPORT_ASKS]).await;
            held.rollback().await.unwrap();
        };
        let (result, answer, ()) = tokio::join!(send, second, letting_go);
        (result, answer)
    };

    assert_eq!(answer, "250 2.0.0 Delivered");
    let deliveries = count(&db, "SELECT count(*) FROM deliveries").await;
    if report_first {
        assert_eq!(rejected(&result), "suppressed-address");
        assert_eq!(deliveries, 1);
    } else {
        // Its Delivery was made before the report was filed.
        assert_eq!(result["status"], "applied", "{result}");
        assert_eq!(deliveries, 2);
    }
    refused_for(send_from(&joel, FROM, "ann@example.org").await);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_report_filed_first_refuses_a_send_on_its_way(db: PgPool) {
    race(db, true).await;
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_report_waits_for_a_send_that_was_first(db: PgPool) {
    race(db, false).await;
}

/// It asks before it stores the file, and again in the transaction that makes the Delivery.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_file_on_its_way_is_refused_for_a_report_filed_meanwhile(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    open_shop(&joel).await;
    let delivery = send_from(&joel, SHOP, "ann@example.org").await.unwrap();
    joel.work().await;
    let postfix = Listening::start(&joel).await;
    let mut held = db.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM mailboxes WHERE id = $1 FOR NO KEY UPDATE")
        .bind(joel.mailbox)
        .execute(&mut *held)
        .await
        .unwrap();

    let reporting = async {
        blocked(&db, &["UPDATE mailboxes SET version"]).await;
        postfix.bring(&report_on(delivery, &[ANN_IS_UNKNOWN])).await;
        assert_eq!(addresses(&joel).await, ["ann@example.org"]);
        held.rollback().await.unwrap();
    };
    let (sent, ()) = tokio::join!(send_from(&joel, FROM, "ann@example.org"), reporting);

    assert_eq!(refused_for(sent), ["ann@example.org"]);
    assert_eq!(count(&db, "SELECT count(*) FROM deliveries").await, 1);
}

/// Another Workspace's stays, though it is the same address.
#[sqlx::test(migrator = "MIGRATOR")]
async fn clearing_one_leaves_another_workspaces(db: PgPool) {
    let joel = ann_suppressed(&db).await;
    let theirs = workspace(&db, "Elsewhere").await;
    sqlx::query("INSERT INTO suppressed_addresses (workspace_id, address) VALUES ($1, $2)")
        .bind(theirs)
        .bind("ann@example.org")
        .execute(&mut setup(&db).await)
        .await
        .unwrap();

    assert!(clear(&joel, "ann@example.org").await);

    assert_eq!(addresses(&joel).await, [""; 0]);
    assert_eq!(suppressed::list(&db, theirs).await.unwrap().len(), 1);
}

async fn clear(joel: &Sender, address: &str) -> bool {
    suppressed::clear(&joel.db, joel.workspace, address, "he is back")
        .await
        .unwrap()
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_cleared_address_is_sent_to_until_another_report(db: PgPool) {
    let (joel, delivery) = handed_over(&db).await;
    report(&joel, delivery, &[ANN_IS_UNKNOWN]).await;
    assert!(clear(&joel, "ANN@example.org").await);
    assert!(!clear(&joel, "ann@example.org").await);

    let again = joel.send(MESSAGE).await.unwrap();
    joel.work().await;
    // Postfix brings the old one again, whose answer was lost.
    report(&joel, delivery, &[ANN_IS_UNKNOWN]).await;
    assert_eq!(addresses(&joel).await, [""; 0]);
    report(&joel, again, &[ANN_IS_UNKNOWN]).await;

    assert_eq!(addresses(&joel).await, ["ann@example.org"]);
    refused_for(joel.send(MESSAGE).await);
}

/// The entries of the audit trail about the list, the oldest first.
async fn entries(db: &PgPool) -> Vec<Value> {
    sqlx::query_scalar(
        "SELECT to_jsonb(e) FROM audit_entries e WHERE table_name = 'suppressed_addresses'
         ORDER BY at, id",
    )
    .fetch_all(db)
    .await
    .unwrap()
}

/// Runs the server's own program on this database, with this on its standard input.
async fn operator(db: &PgPool, args: &[&str], typed: &'static str) -> Output {
    use std::io::Write;
    use std::process::Stdio;
    let name: String = sqlx::query_scalar("SELECT current_database()")
        .fetch_one(db)
        .await
        .unwrap();
    let mut url = url::Url::parse(&std::env::var("DATABASE_URL").unwrap()).unwrap();
    url.set_path(&name);
    let mut command = Command::new(env!("CARGO_BIN_EXE_posthouse-server"));
    command
        .args(args)
        .env("DATABASE_URL", url.as_str())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    tokio::task::spawn_blocking(move || {
        let mut running = command.spawn().unwrap();
        // One that never reads it may have ended already.
        let _ = running.stdin.take().unwrap().write_all(typed.as_bytes());
        running.wait_with_output().unwrap()
    })
    .await
    .unwrap()
}

/// What the command said, if it worked.
async fn said(db: &PgPool, args: &[&str], typed: &'static str) -> String {
    let ran = operator(db, args, typed).await;
    let wrong = String::from_utf8_lossy(&ran.stderr);
    assert!(ran.status.success(), "{args:?}: {wrong}");
    String::from_utf8(ran.stdout).unwrap().trim_end().to_owned()
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn an_operator_lists_and_clears_them_with_a_reason(db: PgPool) {
    let (joel, delivery) = handed_over(&db).await;
    let id = joel.workspace;
    let none = format!("Workspace {id} has no Suppressed addresses.");
    assert_eq!(
        said(&db, &["list-suppressed", "example.com"], "").await,
        none
    );
    let bob = ("bob@example.org", "5.1.1", NO_SUCH);
    report(&joel, delivery, &[ANN_IS_UNKNOWN, bob]).await;
    let at = "UPDATE suppressed_addresses
              SET suppressed_at = '2026-12-24 17:03:55Z'::timestamptz
                                  + CASE address WHEN 'ann@example.org' THEN interval '1 hour'
                                                 ELSE interval '0' END";
    sqlx::query(at)
        .execute(&mut setup(&db).await)
        .await
        .unwrap();

    let listed = "bob@example.org  since 2026-12-24 17:03:55 UTC\n\
                  ann@example.org  since 2026-12-24 18:03:55 UTC";
    for workspace in ["example.com", &id.to_string()] {
        assert_eq!(said(&db, &["list-suppressed", workspace], "").await, listed);
    }

    let before = entries(&db).await.len();
    for (args, wrong) in [
        (vec!["example.com", "ann@example.org"], "usage"),
        (vec!["example.com", "ann@example.org", " "], "give a reason"),
        (
            vec!["example.com", "bob@example.org", "ann@example.org", "wrote"],
            "no address in it",
        ),
        (vec!["example.com", "", "why"], "give an address"),
        (vec!["example.com", "-", "why"], "give an address"),
        (
            vec!["example.org", "ann@example.org", "why"],
            "no Workspace",
        ),
    ] {
        let ran = operator(&db, &[&["clear-suppressed"], &args[..]].concat(), "").await;
        let error = String::from_utf8(ran.stderr).unwrap();
        assert!(!ran.status.success(), "{args:?}");
        assert!(
            error.to_lowercase().contains(&wrong.to_lowercase()),
            "{error}"
        );
    }
    let clear = [
        "clear-suppressed",
        "example.com",
        "Ann@example.org",
        "she",
        "is\nback",
    ];
    let cleared = format!("Workspace {id} may send to that address again.");
    assert_eq!(said(&db, &clear, "").await, cleared);
    let nothing = format!("That isn't a Suppressed address of Workspace {id}, so nothing changed.");
    assert_eq!(said(&db, &clear, "").await, nothing);
    // As bin/operator gives it.
    let typed = ["clear-suppressed", "example.com", "-", "he is too"];
    assert_eq!(said(&db, &typed, "bob@example.org\n").await, cleared);

    assert_eq!(
        said(&db, &["list-suppressed", "example.com"], "").await,
        none
    );
    joel.send(MESSAGE).await.unwrap();
    let entries = entries(&db).await.split_off(before);
    let actors: Vec<&Value> = entries.iter().map(|entry| &entry["actor"]).collect();
    assert_eq!(actors, ["operator: she is back", "operator: he is too"]);
    for entry in &entries {
        assert_eq!(entry["action"], "delete");
        assert_eq!(entry["workspace_id"], json!(id));
        assert_eq!(entry["before"]["address"], "[secret]");
        assert!(!entry.to_string().contains('@'), "{entry}");
    }
}

/// On Joel's own screen it says whom, since he has to take them out of the file.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_refusal_prints_nobodys_address(db: PgPool) {
    let joel = ann_suppressed(&db).await;
    let refused = joel.send(MESSAGE).await.unwrap_err();
    for printed in [format!("{refused}"), format!("{refused:?}")] {
        assert!(!printed.contains("example"), "{printed}");
    }
}
