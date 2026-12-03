//! The audit trail: who created, changed or removed a Workspace's people and
//! setup, and every sign-in and sign-out (docs/build-plan.md, step 5).
//!
//! Postgres triggers write the entries for changed rows (docs/adr/0015). All
//! the code does is name who is acting, with [`act`], at the start of every
//! transaction that writes to an audited table; the trigger refuses a write
//! without one. Events that aren't row changes, such as a sign-in, are
//! written here with [`record`].
//!
//! Entries are kept 12 months (docs/adr/0016). [`keep_months`] adds and drops
//! their month partitions, as the one role allowed to.

use axum::extract::FromRequestParts;
use axum::http::header::USER_AGENT;
use axum::http::request::Parts;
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
    /// The hourly clean-up.
    CleanUp,
    /// A fix made by hand, and why.
    Operator(String),
}

impl Actor {
    /// A User, through an app on this Device.
    pub fn device(user_id: Uuid, device_id: Uuid) -> Self {
        Self::User {
            user_id,
            via: Via::Device(device_id),
        }
    }

    /// A User, through the website in this session.
    pub fn web_session(user_id: Uuid, session_id: Uuid) -> Self {
        Self::User {
            user_id,
            via: Via::WebSession(session_id),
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
            Self::CleanUp => f.write_str("clean-up"),
            Self::Operator(reason) => write!(f, "operator: {reason}"),
        }
    }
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
        let user_agent = parts
            .headers
            .get(USER_AGENT)
            .and_then(|value| value.to_str().ok())
            .map(|value| value.chars().take(USER_AGENT_LENGTH).collect());
        Ok(Self { ip, user_agent })
    }
}

/// Names who is acting for the rest of the transaction, and the request that
/// made them, if one did. It takes a transaction because outside one the
/// setting would last only for this statement.
pub async fn act(
    tx: &mut Transaction<'_, Postgres>,
    actor: &Actor,
    caller: Option<&Caller>,
) -> sqlx::Result<()> {
    let ip = caller.map(|caller| caller.ip.to_string());
    let user_agent = caller.and_then(|caller| caller.user_agent.as_deref());
    sqlx::query!(
        "SELECT set_config('posthouse.actor', $1, true) AS actor,
                set_config('posthouse.ip', coalesce($2, ''), true) AS ip,
                set_config('posthouse.user_agent', coalesce($3, ''), true) AS user_agent",
        actor.to_string(),
        ip,
        user_agent
    )
    .fetch_one(&mut **tx)
    .await?;
    Ok(())
}

/// Begins a transaction, acting as `actor`.
pub async fn begin(
    db: &PgPool,
    actor: &Actor,
    caller: Option<&Caller>,
) -> sqlx::Result<Transaction<'static, Postgres>> {
    let mut tx = db.begin().await?;
    act(&mut tx, actor, caller).await?;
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

/// Records an event, by `actor`, and the request that made it, if one did.
pub async fn record(
    conn: &mut PgConnection,
    actor: &Actor,
    caller: Option<&Caller>,
    event: Event,
) -> sqlx::Result<()> {
    let (action, user_id, via) = match event {
        Event::SignIn { user_id, via } => ("sign_in", user_id, via),
        Event::SignOut { user_id, via } => ("sign_out", user_id, via),
    };
    sqlx::query!(
        "INSERT INTO audit_entries (actor, user_id, table_name, row_id, action, ip, user_agent)
         VALUES ($1, $2, $3, $4, $5, $6::text::inet, $7)",
        actor.to_string(),
        user_id,
        via.table(),
        via.id().to_string(),
        action,
        caller.map(|caller| caller.ip.to_string()),
        caller.and_then(|caller| caller.user_agent.as_deref())
    )
    .execute(conn)
    .await?;
    Ok(())
}

/// Whose sign-in failed.
pub enum FailedSignIn<'a> {
    /// Whoever has this sign-in address, if anyone does.
    Address(&'a str),
    /// This User, if they still exist.
    User(Uuid),
}

/// Records a failed sign-in against the User it was for. Nothing is recorded
/// when there is no such User, so addresses strangers type are never kept.
/// The same query runs either way, but only a real User's writes a row, so
/// it takes slightly longer; the password check, far slower, hides that.
pub async fn record_failed_sign_in(
    db: &PgPool,
    caller: &Caller,
    failed: FailedSignIn<'_>,
) -> sqlx::Result<()> {
    let (address, user_id) = match failed {
        FailedSignIn::Address(address) => (Some(address), None),
        FailedSignIn::User(user_id) => (None, Some(user_id)),
    };
    sqlx::query!(
        "INSERT INTO audit_entries (actor, user_id, action, ip, user_agent)
         SELECT $1, id, 'sign_in_failed', $4::text::inet, $5 FROM users
         WHERE sign_in_address = $2 OR id = $3",
        Actor::SignIn(caller.ip).to_string(),
        address,
        user_id,
        caller.ip.to_string(),
        caller.user_agent
    )
    .execute(db)
    .await?;
    Ok(())
}

/// Adds the partitions for this month and the next three, and drops those
/// whose entries are all over 12 months old. `db` signs in as
/// `posthouse_audit_prune`, or as a superuser on the local stack: no other
/// role may.
pub async fn keep_months(db: &PgPool) -> sqlx::Result<()> {
    let mut tx = db.begin().await?;
    sqlx::query!("SET LOCAL ROLE posthouse_audit_prune")
        .execute(&mut *tx)
        .await?;
    sqlx::query!("SELECT audit_add_months(current_date), audit_drop_months(current_date)")
        .execute(&mut *tx)
        .await?;
    tx.commit().await
}
