//! The audit trail: who created, changed or removed a Workspace's people and
//! setup, and every sign-in and sign-out (docs/build-plan.md, step 5).
//!
//! Postgres triggers write the entries for changed rows (docs/adr/0015). All
//! the code does is name who is acting, with [`act`], at the start of every
//! transaction that writes to an audited table; the trigger refuses a write
//! without one. Events that aren't row changes, such as a sign-in, are
//! written here with [`record`], and an operator's action on a Delivery
//! or a job with [`record_change`].
//!
//! Entries are kept 12 months (docs/adr/0016). [`keep_months`] adds and drops
//! their month partitions, as the one role allowed to.

use axum::extract::FromRequestParts;
use axum::http::HeaderMap;
use axum::http::header::USER_AGENT;
use axum::http::request::Parts;
use serde_json::Value;
use sqlx::{PgConnection, PgPool, Postgres, Transaction};
use std::fmt;
use std::net::IpAddr;
use uuid::Uuid;

use crate::auth::limits::ClientIp;
use crate::problem::Problem;

/// How a signed-in User reached the server.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Via {
    /// An app, on this Device.
    Device(Uuid),
    /// A browser, in this Website session.
    WebSession(Uuid),
}

impl Via {
    fn table(self) -> &'static str {
        match self {
            Self::Device(_) => "devices",
            Self::WebSession(_) => "web_sessions",
        }
    }

    fn id(self) -> Uuid {
        match self {
            Self::Device(id) | Self::WebSession(id) => id,
        }
    }
}

/// Who is acting, as each entry records it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Actor {
    /// A signed-in User.
    User { user_id: Uuid, via: Via },
    /// Someone signing up, from this IP.
    SignUp(IpAddr),
    /// Someone signing in, not yet known, from this IP.
    SignIn(IpAddr),
    /// A background job, of this kind.
    Job { kind: String, id: Uuid },
    /// The ingest worker, delivering the message Postfix queued under this
    /// ID, or under one it couldn't read.
    Ingest(Option<String>),
    /// The hourly clean-up.
    CleanUp,
    /// A fix made by hand, and why.
    Operator(String),
}

impl Actor {
    /// A User, through `via`.
    pub fn user(user_id: Uuid, via: Via) -> Self {
        Self::User { user_id, via }
    }

    /// A User, through an app on this Device.
    pub fn device(user_id: Uuid, device_id: Uuid) -> Self {
        Self::user(user_id, Via::Device(device_id))
    }

    /// A User, through the website in this session.
    pub fn web_session(user_id: Uuid, session_id: Uuid) -> Self {
        Self::user(user_id, Via::WebSession(session_id))
    }

    /// The ingest worker, delivering the message with this Postfix queue
    /// ID. An ID that isn't only letters and digits, as Postfix's are, is
    /// left out.
    pub fn ingest(queue_id: Option<&str>) -> Self {
        Self::Ingest(
            queue_id
                .filter(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric()))
                .map(str::to_owned),
        )
    }

    /// This actor, in a request from `caller`.
    pub fn by(self, caller: &Caller) -> Acting<'_> {
        Acting {
            actor: self,
            caller: Some(caller),
        }
    }
}

/// Who is acting, and the request that made them, if one did: what every
/// entry records about its origin.
#[derive(Clone, Debug)]
pub struct Acting<'a> {
    pub actor: Actor,
    pub caller: Option<&'a Caller>,
}

impl Acting<'_> {
    fn ip(&self) -> Option<String> {
        self.caller.map(|caller| caller.ip.to_string())
    }

    fn user_agent(&self) -> Option<&str> {
        self.caller.and_then(|caller| caller.user_agent.as_deref())
    }
}

/// An actor not acting for any request, such as the clean-up.
impl From<Actor> for Acting<'_> {
    fn from(actor: Actor) -> Self {
        Self {
            actor,
            caller: None,
        }
    }
}

impl fmt::Display for Actor {
    /// The forms the `audit_entries.actor` check allows.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::User {
                user_id,
                via: Via::Device(id),
            } => write!(f, "user:{user_id} device:{id}"),
            Self::User {
                user_id,
                via: Via::WebSession(id),
            } => write!(f, "user:{user_id} web-session:{id}"),
            Self::SignUp(ip) => write!(f, "sign-up: {ip}"),
            Self::SignIn(ip) => write!(f, "sign-in: {ip}"),
            Self::Job { kind, id } => write!(f, "job: {kind} {id}"),
            Self::Ingest(Some(queue_id)) => write!(f, "ingest: {queue_id}"),
            Self::Ingest(None) => f.write_str("ingest"),
            Self::CleanUp => f.write_str("clean-up"),
            Self::Operator(reason) => write!(f, "operator: {reason}"),
        }
    }
}

/// Whether an operator's reason names somebody by address, so it can't be kept: a reason about mail
/// must never say who a message was from or to (docs/adr/0028).
pub fn names_an_address(reason: &str) -> bool {
    reason.contains('@')
}

/// The longest user agent kept, in characters.
const USER_AGENT_LENGTH: usize = 512;

/// Where a request came from, for its entries.
#[derive(Clone, Debug)]
pub struct Caller {
    pub ip: IpAddr,
    pub user_agent: Option<String>,
}

impl<S: Send + Sync> FromRequestParts<S> for Caller {
    type Rejection = Problem;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Problem> {
        let ClientIp(ip) = ClientIp::from_request_parts(parts, state).await?;
        Ok(Self::new(ip, &parts.headers))
    }
}

impl Caller {
    /// A caller at `ip`, with the user agent these headers name.
    pub fn new(ip: IpAddr, headers: &HeaderMap) -> Self {
        let user_agent = headers
            .get(USER_AGENT)
            .and_then(|value| value.to_str().ok())
            .map(|value| value.chars().take(USER_AGENT_LENGTH).collect());
        Self { ip, user_agent }
    }
}

/// Names who is acting for the rest of the transaction. It takes a
/// transaction because outside one the setting would last only for this
/// statement.
pub async fn act(tx: &mut Transaction<'_, Postgres>, acting: &Acting<'_>) -> sqlx::Result<()> {
    sqlx::query!(
        "SELECT set_config('posthouse.actor', $1, true) AS actor,
                set_config('posthouse.ip', coalesce($2, ''), true) AS ip,
                set_config('posthouse.user_agent', coalesce($3, ''), true) AS user_agent",
        acting.actor.to_string(),
        acting.ip(),
        acting.user_agent()
    )
    .fetch_one(&mut **tx)
    .await?;
    Ok(())
}

/// Begins a transaction, acting as `acting` says.
pub async fn begin(
    db: &PgPool,
    acting: &Acting<'_>,
) -> sqlx::Result<Transaction<'static, Postgres>> {
    let mut tx = db.begin().await?;
    act(&mut tx, acting).await?;
    Ok(tx)
}

/// An event that isn't a row change.
#[derive(Clone, Copy, Debug)]
pub enum Event {
    /// The User signed in: a Device was added, or a Website session started.
    SignIn { user_id: Uuid, via: Via },
    /// The User was signed out: their Device was revoked or removed, or a
    /// Website session ended or expired.
    SignOut { user_id: Uuid, via: Via },
}

/// Records an event, as `acting` says.
pub async fn record(
    conn: &mut PgConnection,
    acting: &Acting<'_>,
    event: Event,
) -> sqlx::Result<()> {
    let (action, user_id, via) = match event {
        Event::SignIn { user_id, via } => ("sign_in", user_id, via),
        Event::SignOut { user_id, via } => ("sign_out", user_id, via),
    };
    sqlx::query!(
        "INSERT INTO audit_entries (actor, user_id, table_name, row_id, action, ip, user_agent)
         VALUES ($1, $2, $3, $4, $5, $6::text::inet, $7)",
        acting.actor.to_string(),
        user_id,
        via.table(),
        via.id().to_string(),
        action,
        acting.ip(),
        acting.user_agent()
    )
    .execute(conn)
    .await?;
    Ok(())
}

/// Records a change to a row of a table with no audit trigger, as `acting`
/// says: the columns that changed, before and after, and the Workspace it is
/// about, if it is about one. For an operator's action on a Delivery or a job,
/// which the code records itself (docs/adr/0028).
pub async fn record_change(
    conn: &mut PgConnection,
    acting: &Acting<'_>,
    workspace_id: Option<Uuid>,
    table: &str,
    row_id: &str,
    before: Value,
    after: Value,
) -> sqlx::Result<()> {
    sqlx::query!(
        "INSERT INTO audit_entries
             (actor, workspace_id, table_name, row_id, action, before, after, ip, user_agent)
         VALUES ($1, $2, $3, $4, 'update', $5, $6, $7::text::inet, $8)",
        acting.actor.to_string(),
        workspace_id,
        table,
        row_id,
        before,
        after,
        acting.ip(),
        acting.user_agent()
    )
    .execute(conn)
    .await?;
    Ok(())
}

/// Records a failed sign-in against the User it was for, if they still
/// exist. Only a real User's failures are recorded, so addresses strangers
/// type are never kept. The entry is written after the answer goes, so the
/// time a refusal takes never says whether the address was a User's, and a
/// failed write is only logged: it can't turn a refusal into an error.
pub fn record_failed_sign_in(db: &PgPool, caller: &Caller, user_id: Uuid) {
    let (db, caller) = (db.clone(), caller.clone());
    tokio::spawn(async move {
        let written = sqlx::query!(
            "INSERT INTO audit_entries (actor, user_id, action, ip, user_agent)
             SELECT $1, id, 'sign_in_failed', $3::text::inet, $4 FROM users WHERE id = $2",
            Actor::SignIn(caller.ip).to_string(),
            user_id,
            caller.ip.to_string(),
            caller.user_agent
        )
        .execute(&db)
        .await;
        if let Err(error) = written {
            tracing::error!(%user_id, %error, "couldn't record a failed sign-in");
        }
    });
}

/// Ends every Device and Website session of these Users, and records each
/// as signed out by the transaction's actor, before the Users are deleted.
/// Their rows are locked first, so no Device or session can be added for
/// them meanwhile, and only the ones this transaction deletes are recorded:
/// one another request ended first was recorded there. Fails if the
/// transaction names no actor.
pub async fn end_every_session(conn: &mut PgConnection, user_ids: &[Uuid]) -> sqlx::Result<()> {
    sqlx::query!(
        "SELECT id FROM users WHERE id = ANY($1) FOR UPDATE",
        user_ids
    )
    .fetch_all(&mut *conn)
    .await?;
    sqlx::query!(
        "WITH devices_ended AS (
             DELETE FROM devices WHERE user_id = ANY($1) RETURNING user_id, id
         ),
         sessions_ended AS (
             DELETE FROM web_sessions WHERE user_id = ANY($1) RETURNING user_id, id
         )
         INSERT INTO audit_entries (actor, user_id, table_name, row_id, action, ip, user_agent)
         SELECT current_setting('posthouse.actor'), ended.user_id, ended.table_name,
                ended.id::text, 'sign_out',
                nullif(current_setting('posthouse.ip', true), '')::inet,
                nullif(current_setting('posthouse.user_agent', true), '')
         FROM (SELECT user_id, id, 'devices' AS table_name FROM devices_ended
               UNION ALL
               SELECT user_id, id, 'web_sessions' FROM sessions_ended) ended",
        user_ids
    )
    .execute(conn)
    .await?;
    Ok(())
}

/// Adds the partitions for this month and the next three, and drops those
/// whose entries are all over 12 months old, by the UTC calendar their
/// bounds use. `db` signs in as
/// `posthouse_audit_prune`, or as a superuser on the local stack: no other
/// role may.
pub async fn keep_months(db: &PgPool) -> sqlx::Result<()> {
    let mut tx = db.begin().await?;
    sqlx::query!("SET LOCAL ROLE posthouse_audit_prune")
        .execute(&mut *tx)
        .await?;
    sqlx::query!(
        "SELECT audit_add_months(utc_today), audit_drop_months(utc_today)
         FROM (SELECT (now() AT TIME ZONE 'UTC')::date AS utc_today) today"
    )
    .execute(&mut *tx)
    .await?;
    tx.commit().await
}
