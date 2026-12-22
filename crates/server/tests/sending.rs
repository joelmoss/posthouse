//! Sending (docs/sending-mail.md): who may send, what a send stores, and how
//! the `deliver` job hands a Delivery to the outbound Postfix.

mod common;

use common::checks::StandIns;
use common::mail::{delete_message, label, mailbox, primary_address, workspace};
use common::postfix::Postfix;
use common::setup;
use posthouse_server::audit::Actor;
use posthouse_server::db::MIGRATOR;
use posthouse_server::deliver::{self, Refused};
use posthouse_server::jobs::{self, Kinds, Ran};
use posthouse_server::sending;
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

const FROM: &str = "joel@example.com";

/// To, Cc and Bcc, one of them twice, and a line that starts with a dot.
const MESSAGE: &str = "From: Joel <joel@example.com>\r\n\
    To: Ann <ann@example.org>\r\n\
    Cc: bob@example.org, ANN@example.org\r\n\
    Bcc: cat@example.net\r\n\
    Subject: Lunch\r\n\
    Message-ID: <lunch@example.com>\r\n\
    \r\n\
    Hello\r\n\
    .. and goodbye\r\n";

/// A Workspace with a Mailbox that joel@example.com delivers into, at a
/// Sending-ready Domain, and the outbound Postfix's stand-in.
struct Sender {
    db: PgPool,
    stand_ins: StandIns,
    postfix: Postfix,
    workspace: Uuid,
    mailbox: Uuid,
}

impl Sender {
    /// One that hasn't been allowed to send.
    async fn new(db: &PgPool) -> Self {
        let workspace = workspace(db, "Moss household").await;
        let mailbox = mailbox(db, workspace).await;
        primary_address(db, workspace, mailbox, FROM).await;
        label(db, mailbox, "Sent", Some("sent")).await;
        let sender = Self {
            db: db.clone(),
            stand_ins: StandIns::default(),
            postfix: Postfix::start().await,
            workspace,
            mailbox,
        };
        sender.stage("sending_ready").await;
        sender
    }

    async fn allowed(db: &PgPool) -> Self {
        let sender = Self::new(db).await;
        sender.allow().await;
        sender
    }

    async fn allow(&self) -> Option<usize> {
        sending::allow(&self.db, self.workspace, "placement tests")
            .await
            .unwrap()
    }

    async fn pause(&self) -> bool {
        sending::pause(&self.db, self.workspace, "looks like spam")
            .await
            .unwrap()
    }

    async fn stage(&self, stage: &str) {
        sqlx::query("UPDATE domains SET stage = $1, dbl_clean_at = now()")
            .bind(stage)
            .execute(&mut setup(&self.db).await)
            .await
            .unwrap();
    }

    async fn send(&self, message: &str) -> Result<Uuid, Refused> {
        let actor = Actor::Operator("send a message file".into());
        let storage = self.stand_ins.storage();
        deliver::send(&self.db, &storage, &actor, FROM, message.into()).await
    }

    /// Runs the next due job.
    async fn work(&self) -> Option<Ran> {
        let kinds = deliver::kinds(
            Kinds::default(),
            &self.db,
            &self.stand_ins.storage(),
            &self.postfix.outbound,
        );
        jobs::run_next(&self.db, &kinds).await.unwrap()
    }

    async fn state(&self, delivery: Uuid) -> String {
        sqlx::query_scalar("SELECT state FROM deliveries WHERE id = $1")
            .bind(delivery)
            .fetch_one(&self.db)
            .await
            .unwrap()
    }

    /// Each job's failed tries and last error, and whether it is due.
    async fn jobs(&self) -> Vec<(i32, Option<String>, bool)> {
        sqlx::query_as("SELECT attempts, last_error, run_at <= now() FROM jobs")
            .fetch_all(&self.db)
            .await
            .unwrap()
    }
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_message_goes_to_everyone_without_its_bcc_header(db: PgPool) {
    let joel = Sender::allowed(&db).await;

    let delivery = joel.send(MESSAGE).await.unwrap();
    assert_eq!(joel.state(delivery).await, "waiting");
    assert!(matches!(joel.work().await, Some(Ran::Finished(_))));

    let handed = joel.postfix.handed();
    assert_eq!(handed.len(), 1);
    assert!(
        handed[0].mail.starts_with("MAIL FROM:<joel@example.com> "),
        "{}",
        handed[0].mail
    );
    assert_eq!(
        handed[0].recipients,
        ["ann@example.org", "bob@example.org", "cat@example.net"]
    );
    let without_bcc = MESSAGE.replace("Bcc: cat@example.net\r\n", "");
    assert_eq!(handed[0].message, without_bcc);
    assert_eq!(joel.state(delivery).await, "handed_over");
    assert_eq!(joel.work().await, None);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn what_is_stored_is_in_sent_and_keeps_its_bcc_header(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    joel.send(MESSAGE).await.unwrap();

    let (hash, read, role): (Vec<u8>, bool, String) = sqlx::query_as(
        "SELECT m.raw_hash, m.read, l.role
         FROM deliveries d
         JOIN messages m ON m.mailbox_id = d.mailbox_id AND m.id = d.message_id
         JOIN message_labels ml ON ml.mailbox_id = m.mailbox_id AND ml.message_id = m.id
         JOIN labels l ON l.mailbox_id = ml.mailbox_id AND l.id = ml.label_id
         WHERE m.mailbox_id = $1",
    )
    .bind(joel.mailbox)
    .fetch_one(&db)
    .await
    .unwrap();
    assert!(read);
    assert_eq!(role, "sent");

    let storage = joel.stand_ins.storage();
    let mut conn = db.acquire().await.unwrap();
    let key = storage.key(&mut conn, joel.workspace).await.unwrap();
    let stored = storage
        .find(&key.unwrap(), &hash.try_into().unwrap())
        .await
        .unwrap()
        .unwrap();
    let raw = storage.read(&stored, 0..stored.len()).await.unwrap();
    assert_eq!(String::from_utf8(raw).unwrap(), MESSAGE);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn the_same_file_sent_twice_is_one_message_and_two_deliveries(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    joel.send(MESSAGE).await.unwrap();
    joel.send(MESSAGE).await.unwrap();

    let counts: (i64, i64) =
        sqlx::query_as("SELECT (SELECT count(*) FROM messages), (SELECT count(*) FROM deliveries)")
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(counts, (1, 2));
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_workspace_sends_only_while_it_is_allowed_to(db: PgPool) {
    let joel = Sender::new(&db).await;
    assert!(matches!(joel.send(MESSAGE).await, Err(Refused::NotAllowed)));

    assert_eq!(joel.allow().await, Some(0));
    joel.send(MESSAGE).await.unwrap();

    assert!(joel.pause().await);
    assert!(matches!(joel.send(MESSAGE).await, Err(Refused::NotAllowed)));
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn allowing_and_pausing_are_audited_and_the_first_time_is_kept(db: PgPool) {
    let first = async || -> Option<String> {
        sqlx::query_scalar("SELECT sending_first_allowed_at::text FROM workspaces")
            .fetch_one(&db)
            .await
            .unwrap()
    };
    let joel = Sender::new(&db).await;
    assert_eq!(first().await, None);
    joel.allow().await;
    let allowed_at = first().await;
    assert!(allowed_at.is_some());
    joel.pause().await;
    joel.allow().await;
    assert_eq!(first().await, allowed_at);
    // Neither changes anything when it is so already.
    assert_eq!(joel.allow().await, None);

    let entries: Vec<(String, Value)> = sqlx::query_as(
        "SELECT actor, after - 'sending_first_allowed_at' FROM audit_entries
         WHERE table_name = 'workspaces' AND action = 'update' AND workspace_id = $1
         ORDER BY at, id",
    )
    .bind(joel.workspace)
    .fetch_all(&db)
    .await
    .unwrap();
    let allowed = (
        "operator: placement tests".to_owned(),
        json!({ "sending_allowed": true }),
    );
    let paused = (
        "operator: looks like spam".to_owned(),
        json!({ "sending_allowed": false }),
    );
    assert_eq!(entries, [allowed.clone(), paused, allowed]);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_workspace_is_found_by_its_id_or_a_proven_domain(db: PgPool) {
    let joel = Sender::new(&db).await;
    let find = async |name: &str| {
        let mut conn = db.acquire().await.unwrap();
        sending::find_workspace(&mut conn, name).await.unwrap()
    };
    assert_eq!(
        find(&joel.workspace.to_string()).await,
        Some(joel.workspace)
    );
    assert_eq!(find("Example.com").await, Some(joel.workspace));
    joel.stage("unverified").await;
    assert_eq!(find("example.com").await, None);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn the_from_address_must_be_the_workspaces_own_at_a_ready_domain(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let from = |header: &str| MESSAGE.replace("From: Joel <joel@example.com>", header);

    for wrong in [
        "From: ann@example.org",
        "From: joel@example.com, ann@example.org",
        "From: joel@example.com\r\nFrom: ann@example.org",
        "Sender: joel@example.com",
    ] {
        let sent = joel.send(&from(wrong)).await;
        assert!(matches!(sent, Err(Refused::From)), "{wrong}: {sent:?}");
    }

    let (actor, storage) = (Actor::CleanUp, joel.stand_ins.storage());
    let unknown = from("From: nobody@example.com");
    let sent = deliver::send(&db, &storage, &actor, "nobody@example.com", unknown.into()).await;
    assert!(matches!(sent, Err(Refused::NoSuchAddress)), "{sent:?}");

    joel.stage("verified").await;
    let sent = joel.send(MESSAGE).await;
    assert!(matches!(sent, Err(Refused::NotSendingReady)), "{sent:?}");
    joel.stage("receiving").await;
    joel.send(MESSAGE).await.unwrap();
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_message_needs_recipients_mail_can_be_sent_to(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let to = |header: &str| format!("From: joel@example.com\r\n{header}\r\n\r\nHello\r\n");

    let sent = joel.send(&to("Subject: To nobody")).await;
    assert!(matches!(sent, Err(Refused::NoRecipients)), "{sent:?}");

    let sent = joel
        .send(&to(
            "To: ann@example.org, joel@localhost, \"a> SIZE=1\"@example.org",
        ))
        .await;
    assert!(matches!(sent, Err(Refused::BadRecipients(2))), "{sent:?}");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn nobody_is_sent_a_message_when_one_recipient_is_refused(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let delivery = joel.send(MESSAGE).await.unwrap();

    joel.postfix.refuse(Some("bob@example.org"));
    assert!(matches!(joel.work().await, Some(Ran::Failed { .. })));
    assert_eq!(joel.postfix.handed(), []);
    assert_eq!(joel.state(delivery).await, "waiting");
    // Postfix's reply names the recipient, and the error mustn't.
    let error = "the outbound Postfix refused a recipient: 550 5.1.1".to_owned();
    assert_eq!(joel.jobs().await, [(1, Some(error), false)]);

    // The next try goes to everyone.
    joel.postfix.refuse(None);
    sqlx::query("UPDATE jobs SET run_at = now()")
        .execute(&db)
        .await
        .unwrap();
    joel.work().await;
    assert_eq!(joel.postfix.handed()[0].recipients.len(), 3);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_delivery_fails_once_its_job_is_dead(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let delivery = joel.send(MESSAGE).await.unwrap();
    joel.postfix.refuse(Some("bob@example.org"));
    sqlx::query("UPDATE jobs SET attempts = $1")
        .bind(jobs::MAX_ATTEMPTS - 1)
        .execute(&db)
        .await
        .unwrap();

    assert!(matches!(
        joel.work().await,
        Some(Ran::Failed { dead: true, .. })
    ));
    assert_eq!(joel.state(delivery).await, "failed");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_paused_workspaces_deliveries_are_held_until_it_is_allowed(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let delivery = joel.send(MESSAGE).await.unwrap();
    joel.pause().await;

    assert!(matches!(joel.work().await, Some(Ran::Finished(_))));
    assert_eq!(joel.postfix.handed(), []);
    assert_eq!(joel.state(delivery).await, "waiting");
    // Its next run is queued for later, and no try was used up.
    assert_eq!(joel.jobs().await, [(0, None, false)]);

    assert_eq!(joel.allow().await, Some(1));
    assert!(matches!(joel.work().await, Some(Ran::Finished(_))));
    assert_eq!(joel.postfix.handed().len(), 1);
    assert_eq!(joel.state(delivery).await, "handed_over");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_delivery_is_held_while_its_domain_isnt_sending_ready(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let delivery = joel.send(MESSAGE).await.unwrap();
    joel.stage("verified").await;

    joel.work().await;

    assert_eq!(joel.postfix.handed(), []);
    assert_eq!(joel.state(delivery).await, "waiting");
    assert_eq!(joel.jobs().await, [(0, None, false)]);
}

/// The Delivery keeps the ID the draft had, so a draft is never sent twice.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_delivery_outlives_its_message(db: PgPool) {
    let joel = Sender::allowed(&db).await;
    let delivery = joel.send(MESSAGE).await.unwrap();
    let message: Uuid = sqlx::query_scalar("SELECT id FROM messages")
        .fetch_one(&db)
        .await
        .unwrap();

    delete_message(&db, joel.mailbox, message).await;

    let kept: Uuid = sqlx::query_scalar("SELECT message_id FROM deliveries WHERE id = $1")
        .bind(delivery)
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(kept, message);
}
