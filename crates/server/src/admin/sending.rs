//! Whether the server sends, and settling the uncertain Deliveries (docs/sending-mail.md). Nothing
//! here says who a message is from or to, nor its subject.

use askama::Template;
use axum::extract::rejection::{FormRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use axum::{Extension, Form};
use serde::Deserialize;
use sqlx::PgConnection;
use uuid::Uuid;

use super::{Operator, REASON_LENGTH, Server, TIMES, who_and_why, wrong_with_reason_about_mail};
use crate::deliver::{self, Settle, Settling, Uncertain};
use crate::history;
use crate::state::AppState;
use crate::web::{PageError, render};

/// How many Deliveries a page holds.
const PAGE: i64 = 50;

/// Whether the server sends, in the history the database is in.
struct Sending {
    /// When it was turned on, if it is on.
    turned_on_at: Option<String>,
    /// Who turned it on and why, while the audit trail has it.
    turned_on_by: Option<String>,
    /// Whether a restore began this history, and not a new server.
    restored: bool,
    began_at: String,
    /// The day it began, for a reason to give.
    began_on: String,
    uncertain: i64,
    waiting: i64,
}

impl Sending {
    fn by(&self) -> &str {
        who_and_why(self.turned_on_by.as_deref())
    }
}

async fn whether_on(conn: &mut PgConnection) -> sqlx::Result<Sending> {
    // If the database was just restored, this makes its older Deliveries uncertain first.
    let history = history::current(conn).await?;
    sqlx::query_as!(
        Sending,
        r#"SELECT to_char(s.turned_on_at AT TIME ZONE 'UTC', $2) AS turned_on_at,
                  (SELECT e.actor FROM audit_entries e
                   WHERE e.table_name = 'sending_histories' AND e.row_id = h.id::text
                     AND e.action = 'create'
                   ORDER BY e.id DESC LIMIT 1) AS turned_on_by,
                  EXISTS (SELECT 1 FROM histories o WHERE o.id <> h.id) AS "restored!",
                  to_char(h.began_at AT TIME ZONE 'UTC', $2) AS "began_at!",
                  to_char(h.began_at AT TIME ZONE 'UTC', 'YYYY-MM-DD') AS "began_on!",
                  (SELECT count(*) FROM deliveries WHERE state = 'uncertain') AS "uncertain!",
                  (SELECT count(*) FROM deliveries WHERE state = 'waiting') AS "waiting!"
           FROM histories h LEFT JOIN sending_histories s ON s.history_id = h.id
           WHERE h.id = $1"#,
        history,
        TIMES
    )
    .fetch_one(conn)
    .await
}

/// What a person can do with an uncertain Delivery, as the pages' addresses have it.
#[derive(Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Choice {
    Resend,
    CloseAsSent,
    CloseAsNotSent,
}

impl Choice {
    const ALL: [Self; 3] = [Self::Resend, Self::CloseAsSent, Self::CloseAsNotSent];

    fn as_str(self) -> &'static str {
        match self {
            Self::Resend => "resend",
            Self::CloseAsSent => "close-as-sent",
            Self::CloseAsNotSent => "close-as-not-sent",
        }
    }

    fn how(self) -> Settle {
        match self {
            Self::Resend => Settle::Resend,
            Self::CloseAsSent => Settle::Sent,
            Self::CloseAsNotSent => Settle::NotSent,
        }
    }

    /// What to say when no reason is given.
    fn blank(self) -> &'static str {
        match self {
            Self::Resend => "Say why you're sending it again.",
            Self::CloseAsSent => "Say why you're closing it as sent.",
            Self::CloseAsNotSent => "Say why you're closing it as not sent.",
        }
    }
}

#[derive(Template)]
#[template(path = "admin/sending.html")]
struct SendingPage {
    sending: Sending,
    deliveries: Vec<Uncertain>,
    page: u32,
    more: bool,
    /// How one was just settled.
    done: Option<Choice>,
    server: Server,
}

#[derive(Deserialize)]
pub struct ListQuery {
    page: Option<u32>,
    done: Option<Choice>,
}

pub async fn list(
    State(state): State<AppState>,
    Extension(server): Extension<Server>,
    query: Result<Query<ListQuery>, QueryRejection>,
) -> Result<Response, PageError> {
    let Query(query) = query
        .map_err(|_| PageError::new(StatusCode::BAD_REQUEST, "That page address isn't right."))?;
    let page = query.page.unwrap_or(1).max(1);
    let mut conn = state.db.acquire().await?;
    let sending = whether_on(&mut conn).await?;
    let offset = i64::from(page - 1) * PAGE;
    // One more than a page holds, to know if there are more.
    let mut deliveries =
        deliver::find_uncertain(&mut conn, None, Some(PAGE + 1), offset, TIMES).await?;
    let more = deliveries.len() as i64 > PAGE;
    deliveries.truncate(PAGE as usize);
    Ok(render(&SendingPage {
        sending,
        deliveries,
        page,
        more,
        done: query.done,
        server,
    }))
}

/// A Delivery that isn't uncertain as of the handover its page is about, and what is known of how
/// that was settled.
struct Settled {
    id: Uuid,
    handover: i32,
    workspace_id: Uuid,
    workspace: String,
    recipients: i32,
    made_at: String,
    /// Its state by now, and since when.
    state: String,
    since: String,
    /// Its latest handover by now.
    handovers: i32,
    /// Whether this handover is known to have settled it, with nobody's help: Postfix is known to
    /// have taken it, and the audit trail would still have what a person did.
    by_postfix: bool,
    /// Whether the audit trail has that someone settled the Delivery, and not at which handover, as
    /// an older build recorded it.
    unnumbered: bool,
    /// The state a person put it in at this handover, when, and who and why, while the audit trail
    /// has it.
    settled_as: Option<String>,
    settled_at: Option<String>,
    actor: Option<String>,
}

impl Settled {
    fn state_name(&self) -> &str {
        match self.state.as_str() {
            "waiting" => "Waiting",
            "handing_over" => "Being handed over",
            "handed_over" => "Handed over",
            "uncertain" => "Uncertain again",
            "failed" => "Failed",
            other => other,
        }
    }

    /// What the person who settled it did.
    fn what(&self) -> Option<&str> {
        Some(match self.settled_as.as_deref()? {
            "waiting" => "Sent again",
            "handed_over" => "Closed as sent",
            "failed" => "Closed as not sent",
            other => other,
        })
    }

    fn by(&self) -> &str {
        match &self.actor {
            None if self.unnumbered => {
                "The audit trail has a settlement of this Delivery, but doesn't say of which handover."
            }
            None if self.by_postfix => {
                "Nobody. Postfix said that it has the message, in its answer or in a report."
            }
            actor => who_and_why(actor.as_deref()),
        }
    }
}

async fn find_settled(
    conn: &mut PgConnection,
    id: Uuid,
    handover: i32,
) -> sqlx::Result<Option<Settled>> {
    sqlx::query_as!(
        Settled,
        r#"SELECT d.id, $2::int AS "handover!", d.workspace_id, w.name AS workspace,
                  cardinality(d.recipients) AS "recipients!",
                  to_char(d.created_at AT TIME ZONE 'UTC', $3) AS "made_at!",
                  d.state, to_char(d.state_changed_at AT TIME ZONE 'UTC', $3) AS "since!",
                  d.handovers,
                  -- Entries are kept for 12 months at least (docs/adr/0016).
                  d.state = 'handed_over' AND $2 = ANY(d.taken_handovers)
                      AND d.created_at > now() - interval '12 months' AS "by_postfix!",
                  EXISTS (SELECT 1 FROM audit_entries o
                          WHERE o.table_name = 'deliveries' AND o.row_id = d.id::text
                            AND NOT o.after ? 'handovers') AS "unnumbered!",
                  e.after ->> 'state' AS settled_as,
                  to_char(e.at AT TIME ZONE 'UTC', $3) AS settled_at,
                  e.actor AS "actor?"
           FROM deliveries d
           JOIN workspaces w ON w.id = d.workspace_id
           LEFT JOIN audit_entries e
                  ON e.table_name = 'deliveries' AND e.row_id = d.id::text
                 -- One handover is uncertain once at most, so it has one entry at most.
                 AND e.after @> jsonb_build_object('handovers', $2::int)
           WHERE d.id = $1 AND $2 BETWEEN 1 AND d.handovers"#,
        id,
        handover,
        TIMES
    )
    .fetch_optional(conn)
    .await
}

/// What a Delivery's page is about.
enum Delivery {
    Uncertain(Uncertain),
    Settled(Settled),
}

#[derive(Template)]
#[template(path = "admin/uncertain.html")]
struct UncertainPage {
    delivery: Uncertain,
    /// The history the database is in, which its forms name (`deliver::settle`).
    history: Uuid,
    server: Server,
    /// Whether the database was restored since the page that was sent, so nothing was changed.
    restored: bool,
    /// The reason given for a choice that wasn't made, and which that was.
    reason: String,
    choice: Option<Choice>,
    /// What is wrong with the reason.
    error: Option<String>,
    reason_length: usize,
}

impl UncertainPage {
    /// The reason to show again in this choice's form.
    fn reason_for(&self, choice: &Choice) -> &str {
        if self.choice.as_ref() == Some(choice) {
            &self.reason
        } else {
            ""
        }
    }

    /// What is wrong with it.
    fn error_for(&self, choice: &Choice) -> Option<&str> {
        self.error
            .as_deref()
            .filter(|_| self.choice.as_ref() == Some(choice))
    }
}

#[derive(Template)]
#[template(path = "admin/settled.html")]
struct SettledPage {
    delivery: Settled,
    /// Whether someone just tried to settle it, so nothing was changed.
    already: bool,
    /// Whether the database was restored since the page they did it from.
    restored: bool,
}

fn gone() -> PageError {
    PageError::new(
        StatusCode::NOT_FOUND,
        "There's no such handover of a Delivery. A Delivery goes when its Mailbox does, and a restore can lose one.",
    )
}

/// The Delivery and the handover that a page's address names, as Postfix's log does.
fn parse(name: &str) -> Result<(Uuid, i32), PageError> {
    name.split_once(':')
        .and_then(|(id, handover)| Some((id.parse().ok()?, handover.parse().ok()?)))
        .ok_or_else(gone)
}

/// The Delivery as of this handover, or nothing if there is no such one.
async fn load(conn: &mut PgConnection, id: Uuid, handover: i32) -> sqlx::Result<Option<Delivery>> {
    loop {
        let found = deliver::find_uncertain(conn, Some(id), None, 0, TIMES).await?;
        if let Some(uncertain) = found.into_iter().find(|d| d.handover == handover) {
            return Ok(Some(Delivery::Uncertain(uncertain)));
        }
        let Some(settled) = find_settled(conn, id, handover).await? else {
            return Ok(None);
        };
        // Unless it came to be uncertain between the two.
        if settled.state != "uncertain" || settled.handovers != handover {
            return Ok(Some(Delivery::Settled(settled)));
        }
    }
}

pub async fn page(
    State(state): State<AppState>,
    Extension(server): Extension<Server>,
    Path(name): Path<String>,
) -> Result<Response, PageError> {
    let (id, handover) = parse(&name)?;
    let mut conn = state.db.acquire().await?;
    let history = history::current(&mut conn).await?;
    let delivery = load(&mut conn, id, handover).await?.ok_or_else(gone)?;
    Ok(match delivery {
        Delivery::Uncertain(delivery) => render(&UncertainPage {
            delivery,
            history,
            server,
            restored: false,
            reason: String::new(),
            choice: None,
            error: None,
            reason_length: REASON_LENGTH,
        }),
        Delivery::Settled(delivery) => render(&SettledPage {
            delivery,
            already: false,
            restored: false,
        }),
    })
}

#[derive(Deserialize)]
pub struct SettleForm {
    /// The history the database was in as the page was made.
    history: Uuid,
    #[serde(default)]
    reason: String,
}

/// Settles an uncertain Delivery, for the reason given.
pub async fn settle(
    State(state): State<AppState>,
    Extension(operator): Extension<Operator>,
    Extension(server): Extension<Server>,
    Path((name, choice)): Path<(String, Choice)>,
    form: Result<Form<SettleForm>, FormRejection>,
) -> Result<Response, PageError> {
    let Form(form) =
        form.map_err(|_| PageError::new(StatusCode::BAD_REQUEST, "We couldn't read that form."))?;
    let (id, handover) = parse(&name)?;
    let reason = form.reason.trim();
    let error = wrong_with_reason_about_mail(reason, choice.blank());
    if error.is_none() {
        let acting = operator.acting(reason);
        let seen_in = Some(form.history);
        let settled =
            deliver::settle(&state.db, id, handover, choice.how(), seen_in, &acting).await?;
        if settled == Settling::Done {
            let done = format!("/sending?done={}", choice.as_str());
            return Ok(Redirect::to(&done).into_response());
        }
    }
    let mut conn = state.db.acquire().await?;
    let history = history::current(&mut conn).await?;
    let restored = history != form.history;
    // What happened matters more than what is wrong with the reason, and after a restore the reason
    // is for what they found before it.
    Ok(match load(&mut conn, id, handover).await? {
        None if restored => PageError::new(
            StatusCode::CONFLICT,
            "The database was restored since that page was opened, and has no such handover any more, so nothing was changed.",
        )
        .into_response(),
        None => gone().into_response(),
        Some(Delivery::Uncertain(delivery)) => {
            let page = UncertainPage {
                delivery,
                history,
                server,
                restored,
                reason: if restored { "" } else { reason }.to_owned(),
                choice: Some(choice),
                error: error.filter(|_| !restored),
                reason_length: REASON_LENGTH,
            };
            let status = match restored {
                true => StatusCode::CONFLICT,
                false => StatusCode::UNPROCESSABLE_ENTITY,
            };
            (status, render(&page)).into_response()
        }
        Some(Delivery::Settled(delivery)) => {
            let page = SettledPage {
                delivery,
                already: true,
                restored,
            };
            (StatusCode::CONFLICT, render(&page)).into_response()
        }
    })
}
