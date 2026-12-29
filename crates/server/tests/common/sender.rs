//! Someone who sends mail, and the outbound Postfix's stand-in.

use super::checks::StandIns;
use super::mail::{label, mailbox, primary_address, workspace};
use super::postfix::{OnData, Postfix};
use super::setup;
use posthouse_server::audit::Actor;
use posthouse_server::daily_limit::DailyLimits;
use posthouse_server::deliver::{self, Edge, Refused, Settle, Settling};
use posthouse_server::dkim::{KEY_BITS, MasterKey, Sealed, signing::SIGNING};
use posthouse_server::jobs::{self, Kinds, Ran};
use posthouse_server::rspamd::Rspamd;
use posthouse_server::sending;
use sqlx::PgPool;
use std::sync::LazyLock;
use std::time::Duration;
use tokio::task::JoinHandle;
use uuid::Uuid;

pub const FROM: &str = "joel@example.com";

/// To, Cc and Bcc, one of them twice, and a line that starts with a dot.
pub const MESSAGE: &str = "From: Joel <joel@example.com>\r\n\
    To: Ann <ann@example.org>\r\n\
    Cc: bob@example.org, ANN@example.org\r\n\
    Bcc: cat@example.net\r\n\
    Subject: Lunch\r\n\
    Message-ID: <lunch@example.com>\r\n\
    \r\n\
    Hello\r\n\
    .. and goodbye\r\n";

/// The key every sender's Domain signs with. Making one takes a while.
static KEY: LazyLock<rsa::PrivateKey> =
    LazyLock::new(|| rsa::PrivateKey::new(&mut getrandom::SysRng, KEY_BITS).unwrap());

/// A Workspace with a Mailbox that joel@example.com delivers into, at a
/// Sending-ready Domain with a published key, and the outbound Postfix's
/// stand-in. Nothing plays Rspamd unless a test does.
pub struct Sender {
    pub db: PgPool,
    pub stand_ins: StandIns,
    pub postfix: Postfix,
    pub rspamd: Rspamd,
    pub workspace: Uuid,
    pub mailbox: Uuid,
    pub inbox: Uuid,
}

impl Sender {
    /// One that hasn't been allowed to send.
    pub async fn new(db: &PgPool) -> Self {
        sending::turn_on(db, "tests").await.unwrap();
        Self::on_a_new_server(db).await
    }

    /// One on a server whose sending has never been turned on.
    pub async fn on_a_new_server(db: &PgPool) -> Self {
        let workspace = workspace(db, "Moss household").await;
        let mailbox = mailbox(db, workspace).await;
        primary_address(db, workspace, mailbox, FROM).await;
        label(db, mailbox, "Sent", Some("sent")).await;
        let inbox = label(db, mailbox, "Inbox", Some("inbox")).await;
        let sender = Self {
            db: db.clone(),
            stand_ins: StandIns::default(),
            postfix: Postfix::start().await,
            // Nothing listens at port 1.
            rspamd: Rspamd::at("127.0.0.1:1").unwrap(),
            workspace,
            mailbox,
            inbox,
        };
        sender.publish_key(&KEY).await;
        sender.stage("sending_ready").await;
        sender
    }

    pub async fn allowed(db: &PgPool) -> Self {
        let sender = Self::new(db).await;
        sender.allow().await;
        sender
    }

    pub async fn allow(&self) -> Option<usize> {
        sending::allow(&self.db, self.workspace, "placement tests")
            .await
            .unwrap()
    }

    pub async fn pause(&self) -> bool {
        sending::pause(&self.db, self.workspace, "looks like spam")
            .await
            .unwrap()
    }

    /// Makes the pause it is in one that began this long ago.
    pub async fn paused_for(&self, how_long: &str) {
        sqlx::query("UPDATE workspaces SET sending_paused_at = now() - $1::interval")
            .bind(how_long)
            .execute(&mut setup(&self.db).await)
            .await
            .unwrap();
    }

    pub async fn stage(&self, stage: &str) {
        sqlx::query("UPDATE domains SET stage = $1, dbl_clean_at = now()")
            .bind(stage)
            .execute(&mut setup(&self.db).await)
            .await
            .unwrap();
    }

    pub async fn send(&self, message: &str) -> Result<Uuid, Refused> {
        let actor = Actor::Operator("send a message file".into());
        let storage = self.stand_ins.storage();
        let limits = DailyLimits::LOCAL;
        deliver::send(&self.db, &storage, limits, &actor, FROM, message.into()).await
    }

    /// Runs the next due job.
    pub async fn work(&self) -> Option<Ran> {
        jobs::run_next(&self.db, &self.kinds()).await.unwrap()
    }

    pub fn kinds(&self) -> Kinds {
        deliver::kinds(
            Kinds::default(),
            &self.db,
            &self.stand_ins.storage(),
            &self.edge(),
        )
    }

    pub fn edge(&self) -> Edge {
        Edge {
            outbound: self.postfix.outbound.clone(),
            rspamd: self.rspamd.clone(),
        }
    }

    /// Gives its Domain this key to sign with, as if it had been published,
    /// in place of any it had.
    pub async fn publish_key(&self, key: &rsa::PrivateKey) {
        self.remove_key().await;
        let domain = sqlx::query_scalar("SELECT id FROM domains WHERE workspace_id = $1")
            .bind(self.workspace)
            .fetch_one(&self.db)
            .await
            .unwrap();
        let key = Sealed::new(&MasterKey::local(), domain, SIGNING, key).unwrap();
        assert!(key.store(&mut setup(&self.db).await).await.unwrap());
    }

    pub async fn remove_key(&self) {
        let mut conn = setup(&self.db).await;
        // The removal of its record, which no test here runs, isn't queued.
        for sql in [
            "SET session_replication_role = replica",
            "DELETE FROM dkim_keys",
        ] {
            sqlx::query(sql).execute(&mut conn).await.unwrap();
        }
    }

    pub async fn state(&self, delivery: Uuid) -> String {
        sqlx::query_scalar("SELECT state FROM deliveries WHERE id = $1")
            .bind(delivery)
            .fetch_one(&self.db)
            .await
            .unwrap()
    }

    /// Each job's failed tries and last error, and whether it is due.
    pub async fn jobs(&self) -> Vec<(i32, Option<String>, bool)> {
        sqlx::query_as("SELECT attempts, last_error, run_at <= now() FROM jobs")
            .fetch_all(&self.db)
            .await
            .unwrap()
    }

    /// Runs a job in the background, so a test can stop it part-way.
    pub fn start(&self) -> JoinHandle<Option<Ran>> {
        let (db, kinds) = (self.db.clone(), self.kinds());
        tokio::spawn(async move { jobs::run_next(&db, &kinds).await.unwrap() })
    }

    /// Runs the job once it can be claimed: a run just stopped lets go of it
    /// a moment later.
    pub async fn work_again(&self) -> Ran {
        for _ in 0..200 {
            self.make_due().await;
            if let Some(ran) = self.work().await {
                return ran;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("no job to run");
    }

    /// Makes every pending job due now.
    pub async fn make_due(&self) {
        // Not one a run holds, which this would wait for.
        sqlx::query(
            "UPDATE jobs SET run_at = now() WHERE id IN (
                 SELECT id FROM jobs WHERE dead_at IS NULL FOR UPDATE SKIP LOCKED)",
        )
        .execute(&self.db)
        .await
        .unwrap();
    }

    /// Makes the next run of the job its last.
    pub async fn last_attempt(&self) {
        sqlx::query("UPDATE jobs SET run_at = now(), attempts = $1 WHERE dead_at IS NULL")
            .bind(jobs::MAX_ATTEMPTS - 1)
            .execute(&self.db)
            .await
            .unwrap();
    }

    /// Waits for the Delivery to be in this state.
    pub async fn until(&self, delivery: Uuid, state: &str) {
        for _ in 0..500 {
            if self.state(delivery).await == state {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("it is {}, not {state}", self.state(delivery).await);
    }

    /// Moves the Delivery's clock on, as if it had waited this long already.
    pub async fn waited(&self, delivery: Uuid, how_long: &str) {
        sqlx::query(
            "UPDATE deliveries SET trying_since = trying_since - $2::text::interval WHERE id = $1",
        )
        .bind(delivery)
        .bind(how_long)
        .execute(&self.db)
        .await
        .unwrap();
    }

    /// A Delivery that is uncertain as of its first handover.
    pub async fn uncertain(&self) -> Uuid {
        let delivery = self.send(MESSAGE).await.unwrap();
        self.postfix.on_data(OnData::CloseAfter);
        // Other jobs may be due before it.
        for _ in 0..5 {
            self.work_again().await;
            if self.state(delivery).await != "waiting" {
                break;
            }
        }
        assert_eq!(self.state(delivery).await, "uncertain", "after 5 runs");
        self.postfix.on_data(OnData::Take);
        delivery
    }

    /// Settles the Delivery as Joel would, and says whether it did.
    pub async fn settle(&self, delivery: Uuid, handover: i32, how: Settle) -> bool {
        let acting = Actor::Operator("looked in the log".into()).into();
        let settled = deliver::settle(&self.db, delivery, handover, how, None, &acting).await;
        settled.unwrap() == Settling::Done
    }

    /// Runs SQL that sets up a fault, or takes one away.
    pub async fn sql(&self, sql: &'static str) {
        sqlx::raw_sql(sql).execute(&self.db).await.unwrap();
    }
}

/// The value of the message's one `DKIM-Signature` header, unfolded, and the
/// message without it.
pub fn take_out_signature(message: &str) -> (String, String) {
    let (before, rest) = message
        .split_once("DKIM-Signature:")
        .expect("it has a signature");
    let end = rest
        .match_indices("\r\n")
        .map(|(i, line_ending)| i + line_ending.len())
        .find(|&end| !rest[end..].starts_with([' ', '\t']))
        .unwrap();
    let value = rest[..end].split_whitespace().collect();
    (value, before.to_owned() + &rest[end..])
}
