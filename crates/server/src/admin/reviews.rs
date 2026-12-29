//! Reviews: what the domain checks found that a person should look at, and deciding each
//! (docs/domain-checks.md).

use askama::Template;
use axum::extract::rejection::{FormRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use axum::{Extension, Form};
use serde::Deserialize;
use serde_json::Value;
use sqlx::PgConnection;
use uuid::Uuid;

use super::{Operator, REASON_LENGTH, wrong_with_reason};
use crate::checks::records::Stage;
use crate::checks::reviews::{self, Decided, Decision, Hold, Reason, State as Progress};
use crate::state::AppState;
use crate::web::{PageError, render};

/// How many Reviews a page holds.
const PAGE: i64 = 50;

/// A Review, and its Domain as it is now. It holds nothing from mail: only how many of the Domain's
/// Deliveries wait.
struct Review {
    id: Uuid,
    domain: String,
    workspace_id: Uuid,
    workspace: String,
    stage: String,
    reason: String,
    details: Value,
    state: String,
    raised_at: String,
    decided_at: Option<String>,
    /// Who last decided it and why, while the audit trail has it.
    actor: Option<String>,
    waiting: i64,
    /// Whether the Domain has ever had a clean blocklist lookup.
    dbl_clean: bool,
    /// How the Domain's other Reviews stop it sending.
    others: Option<String>,
    /// Whether another is of a listing that stops the Domain becoming Verified.
    other_listed: bool,
}

impl Review {
    fn progress(&self) -> Progress {
        // Postgres allows no other.
        Progress::parse(&self.state).unwrap_or(Progress::Open)
    }

    fn is_open(&self) -> bool {
        self.progress() == Progress::Open
    }

    fn is_cleared(&self) -> bool {
        self.progress() == Progress::Cleared
    }

    fn progress_name(&self) -> &'static str {
        match self.progress() {
            Progress::Open => "Open",
            Progress::Cleared => "Cleared",
            Progress::DecidedAgainst => "Decided against",
        }
    }

    fn stage_name(&self) -> &str {
        match Stage::parse(&self.stage) {
            Some(stage) => stage.name(),
            None => &self.stage,
        }
    }

    /// Who decided it, and why, as the admin pages record it.
    fn decided_by(&self) -> &str {
        match &self.actor {
            Some(actor) => actor.strip_prefix("operator: ").unwrap_or(actor),
            None => "The audit trail no longer says.",
        }
    }

    fn reason(&self) -> Option<Reason> {
        Reason::parse(&self.reason)
    }

    /// The name the blocklist lists, for a Review of a listing.
    fn listed(&self) -> Option<&str> {
        self.reason()
            .is_some_and(Reason::is_listing)
            .then(|| self.details["name"].as_str().unwrap_or(&self.domain))
    }

    /// Whether clearing it stands in for a clean blocklist lookup.
    fn stands_in(&self) -> bool {
        !self.dbl_clean && self.reason().is_some_and(Reason::stands_in_for_clean)
    }

    /// Whether it is one of what stops its Domain becoming Verified.
    fn stops_verifying(&self) -> bool {
        self.stage == Stage::Unverified.as_str()
            && (self.stands_in() || self.reason() == Some(Reason::DblListed))
    }

    fn others(&self) -> Option<Hold> {
        Hold::parse(self.others.as_deref())
    }

    /// What was found, in plain words.
    fn found(&self) -> String {
        let detail = |key: &str| self.details[key].as_str();
        let registered = detail("registered_domain").unwrap_or(&self.domain);
        match self.reason() {
            Some(Reason::DblAbused | Reason::DblListed) => {
                let also = self.details["also"].as_array();
                let all: Vec<String> = std::iter::once(&self.details)
                    .chain(also.into_iter().flatten())
                    .map(|one| {
                        let name = one["name"].as_str().unwrap_or(&self.domain);
                        format!("{name} {}", listed_for(one["listing"].as_str()))
                    })
                    .collect();
                format!("Spamhaus's domain blocklist has {}.", all.join(", and "))
            }
            Some(Reason::DblUnknown) => format!(
                "We couldn't look {} up in Spamhaus's domain blocklist: every try failed.",
                self.domain
            ),
            Some(Reason::NewDomain) => {
                let on = detail("registered_at").and_then(|at| at.get(..10));
                match on {
                    Some(on) => format!(
                        "{registered} was registered on {on}, less than 30 days before we looked."
                    ),
                    None => {
                        format!("{registered} was registered less than 30 days before we looked.")
                    }
                }
            }
            Some(Reason::AgeUnknown) => match detail("why") {
                Some(why) => {
                    format!("We couldn't find out when {registered} was registered: {why}.")
                }
                None => format!("We couldn't find out when {registered} was registered."),
            },
            None => self.reason.clone(),
        }
    }
}

/// Why the blocklist lists a name, in plain words.
fn listed_for(listing: Option<&str>) -> &'static str {
    match listing.unwrap_or_default() {
        "spam" => "for spam",
        "phishing" => "for phishing",
        "malware" => "for malware",
        "botnet" => "for controlling a botnet",
        "abused_spam" => "as a legitimate domain that was abused to send spam",
        "abused_redirector" => "as a legitimate domain whose redirects were abused in spam",
        "abused_phishing" => "as a legitimate domain that was abused for phishing",
        "abused_malware" => "as a legitimate domain that was abused for malware",
        "abused_botnet" => "as a legitimate domain that was abused to control a botnet",
        _ => "for a reason we don't know",
    }
}

/// The Reviews on a page, the open ones first and oldest first, and then those decided, the latest
/// first. Or the one with this ID.
async fn find(
    conn: &mut PgConnection,
    id: Option<Uuid>,
    limit: i64,
    offset: i64,
) -> sqlx::Result<Vec<Review>> {
    sqlx::query_as!(
        Review,
        r#"SELECT r.id, d.name AS domain, w.id AS workspace_id, w.name AS workspace, d.stage,
                  r.reason, r.details, r.state,
                  to_char(r.raised_at AT TIME ZONE 'UTC', 'FMDD Mon YYYY, HH24:MI:SS')
                      AS "raised_at!",
                  to_char(r.decided_at AT TIME ZONE 'UTC', 'FMDD Mon YYYY, HH24:MI:SS')
                      AS decided_at,
                  (SELECT e.actor FROM audit_entries e
                   WHERE e.table_name = 'domain_reviews' AND e.row_id = r.id::text
                     AND e.action = 'update' AND e.after ? 'state'
                   -- Not by `at`, when its transaction began: another may have been made since.
                   ORDER BY e.id DESC LIMIT 1) AS actor,
                  (SELECT count(*) FROM deliveries q
                   WHERE q.workspace_id = d.workspace_id AND q.state = 'waiting'
                     AND lower(split_part(q.sender, '@', 2)) = d.name) AS "waiting!",
                  d.dbl_clean_at IS NOT NULL AS "dbl_clean!",
                  held_by_review(d.id, r.id) AS others,
                  EXISTS (SELECT 1 FROM domain_reviews o
                          WHERE o.domain_id = r.domain_id AND o.id <> r.id
                            AND o.reason = 'dbl_listed' AND o.state <> 'cleared')
                      AS "other_listed!"
           FROM domain_reviews r
           JOIN domains d ON d.id = r.domain_id
           JOIN workspaces w ON w.id = r.workspace_id
           WHERE $1::uuid IS NULL OR r.id = $1
           ORDER BY r.state <> 'open', CASE WHEN r.state = 'open' THEN r.raised_at END,
                    r.decided_at DESC, r.id
           LIMIT $2 OFFSET $3"#,
        id,
        limit,
        offset
    )
    .fetch_all(conn)
    .await
}

#[derive(Template)]
#[template(path = "admin/reviews.html")]
struct ReviewsPage {
    open: Vec<Review>,
    decided: Vec<Review>,
    page: u32,
    more: bool,
    /// What was just decided.
    done: Option<Choice>,
}

/// What a person can decide, as the pages' addresses have it.
#[derive(Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Choice {
    Clear,
    DecideAgainst,
}

#[derive(Deserialize)]
pub struct ListQuery {
    page: Option<u32>,
    done: Option<Choice>,
}

pub async fn list(
    State(state): State<AppState>,
    query: Result<Query<ListQuery>, QueryRejection>,
) -> Result<Response, PageError> {
    let Query(query) = query
        .map_err(|_| PageError::new(StatusCode::BAD_REQUEST, "That page address isn't right."))?;
    let page = query.page.unwrap_or(1).max(1);
    let mut conn = state.db.acquire().await?;
    // One more than a page holds, to know if there are more.
    let mut found = find(&mut conn, None, PAGE + 1, i64::from(page - 1) * PAGE).await?;
    let more = found.len() as i64 > PAGE;
    found.truncate(PAGE as usize);
    let (open, decided) = found.into_iter().partition(Review::is_open);
    Ok(render(&ReviewsPage {
        open,
        decided,
        page,
        more,
        done: query.done,
    }))
}

#[derive(Template)]
#[template(path = "admin/review.html")]
struct ReviewPage {
    review: Review,
    /// The reason given for a decision that wasn't made, and which that was.
    reason: String,
    choice: Option<Choice>,
    /// What is wrong with the reason.
    error: Option<String>,
    /// Whether it had been decided since its page was opened, so nothing was changed.
    already: bool,
    reason_length: usize,
}

impl ReviewPage {
    /// The reason to show again in this decision's form.
    fn reason_for(&self, choice: Choice) -> &str {
        if self.choice == Some(choice) {
            &self.reason
        } else {
            ""
        }
    }

    /// What is wrong with it.
    fn error_for(&self, choice: Choice) -> Option<&str> {
        self.error
            .as_deref()
            .filter(|_| self.choice == Some(choice))
    }
}

fn gone() -> PageError {
    PageError::new(
        StatusCode::NOT_FOUND,
        "There's no such Review. One goes when its Domain does.",
    )
}

async fn load(conn: &mut PgConnection, id: &str) -> Result<ReviewPage, PageError> {
    let id: Uuid = id.parse().map_err(|_| gone())?;
    let review = find(conn, Some(id), 1, 0).await?.pop().ok_or_else(gone)?;
    Ok(ReviewPage {
        review,
        reason: String::new(),
        choice: None,
        error: None,
        already: false,
        reason_length: REASON_LENGTH,
    })
}

pub async fn page(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Response, PageError> {
    let mut conn = state.db.acquire().await?;
    Ok(render(&load(&mut conn, &id).await?))
}

#[derive(Deserialize)]
pub struct DecideForm {
    #[serde(default)]
    reason: String,
    /// The state that the page showed.
    seen: String,
}

/// Decides a Review, for the reason given.
pub async fn decide(
    State(state): State<AppState>,
    Extension(operator): Extension<Operator>,
    Path((id, choice)): Path<(String, Choice)>,
    form: Result<Form<DecideForm>, FormRejection>,
) -> Result<Response, PageError> {
    let unread = || PageError::new(StatusCode::BAD_REQUEST, "We couldn't read that form.");
    let Form(form) = form.map_err(|_| unread())?;
    let seen = Progress::parse(&form.seen).ok_or_else(unread)?;
    let reason = form.reason.trim();
    let (decision, blank, done) = match choice {
        Choice::Clear => (
            Decision::Clear,
            "Say why you're clearing it.",
            "/reviews?done=clear",
        ),
        Choice::DecideAgainst => (
            Decision::Against,
            "Say why you're deciding against it.",
            "/reviews?done=decide-against",
        ),
    };
    let error = wrong_with_reason(reason, blank);
    let mut already = false;
    if error.is_none() {
        let review_id: Uuid = id.parse().map_err(|_| gone())?;
        let acting = operator.acting(reason);
        match reviews::decide(&state.db, review_id, seen, decision, &acting).await? {
            Decided::Done => return Ok(Redirect::to(done).into_response()),
            Decided::Already(_) => already = true,
            Decided::Gone => return Err(gone()),
        }
    }
    let mut conn = state.db.acquire().await?;
    let mut page = load(&mut conn, &id).await?;
    page.already = already || page.review.progress() != seen;
    page.reason = reason.to_owned();
    page.choice = Some(choice);
    // What happened matters more than what is wrong with the reason.
    page.error = error.filter(|_| !page.already);
    let status = match page.already {
        true => StatusCode::CONFLICT,
        false => StatusCode::UNPROCESSABLE_ENTITY,
    };
    Ok((status, render(&page)).into_response())
}
