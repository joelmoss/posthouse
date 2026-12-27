//! The job queue: what is waiting, failing and dead, and running a dead job
//! again (docs/job-queue.md).

use askama::Template;
use axum::extract::rejection::{FormRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use axum::{Extension, Form};
use serde::Deserialize;
use serde_json::Value;
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use super::Operator;
use crate::jobs::{self, RunAgain};
use crate::state::AppState;
use crate::web::{PageError, render};
use crate::{checks, deliver, dkim, storage};

/// How many jobs a page holds.
const PAGE: usize = 50;

/// The longest reason for running a job again, in characters.
const REASON_LENGTH: usize = 200;

/// The kinds of job that never read mail, so their keys, payloads and errors
/// can't hold any. Those of any other kind aren't shown: an error can quote
/// what the job was reading, such as a mail server's answer naming a
/// recipient, or a panic naming the text it was in. Add a kind here only once
/// that has been checked.
///
/// `deliver` isn't here. Its key and payload hold only a Delivery's random ID,
/// and the errors it returns only codes and IDs. But it runs the mail parser
/// over the raw message, to take its Bcc out, and what a panic there says is
/// out of our hands: it could quote a header, such as the Bcc itself.
const NO_MAIL: &[&str] = &[
    checks::checker::JOB,
    checks::dbl::JOB,
    checks::rdap::JOB,
    dkim::PUBLISH_JOB,
    dkim::UNPUBLISH_JOB,
    storage::DELETE_JOB,
    storage::clean_up::JOB,
];

/// Which jobs to list.
#[derive(Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Show {
    Dead,
    Failing,
    Waiting,
}

impl Show {
    fn as_str(self) -> &'static str {
        match self {
            Self::Dead => "dead",
            Self::Failing => "failing",
            Self::Waiting => "waiting",
        }
    }
}

struct Tab {
    show: Show,
    name: &'static str,
    count: i64,
}

struct Job {
    id: Uuid,
    kind: String,
    key: Option<String>,
    payload: Value,
    attempts: i32,
    last_error: Option<String>,
    created_at: String,
    run_at: String,
    dead_at: Option<String>,
    overdue: bool,
}

impl Job {
    /// Whether its key, payload and error can be shown.
    fn no_mail(&self) -> bool {
        NO_MAIL.contains(&self.kind.as_str())
    }

    /// Whether it can be run again, once dead.
    fn can_run_again(&self) -> bool {
        jobs::can_run_again(&self.kind)
    }

    fn state(&self) -> &'static str {
        match (&self.dead_at, self.attempts) {
            (Some(_), _) => "Dead",
            (None, 0) => "Waiting",
            (None, _) => "Failing",
        }
    }

    fn tries(&self) -> String {
        format!("{} of {}", self.attempts, jobs::MAX_ATTEMPTS)
    }
}

#[derive(Template)]
#[template(path = "admin/jobs.html")]
struct JobsPage {
    show: Show,
    tabs: [Tab; 3],
    jobs: Vec<Job>,
    page: u32,
    more: bool,
    /// The job that running a dead one again just made due.
    due: Option<MadeDue>,
}

/// Which job running a dead one again made due.
#[derive(Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum MadeDue {
    /// The dead job itself.
    Dead,
    /// The one waiting with its key.
    Waiting,
}

#[derive(Deserialize)]
pub struct ListQuery {
    show: Option<Show>,
    page: Option<u32>,
    due: Option<MadeDue>,
}

pub async fn list(
    State(state): State<AppState>,
    query: Result<Query<ListQuery>, QueryRejection>,
) -> Result<Response, PageError> {
    let Query(query) = query
        .map_err(|_| PageError::new(StatusCode::BAD_REQUEST, "That page address isn't right."))?;
    let show = query.show.unwrap_or(Show::Dead);
    let page = query.page.unwrap_or(1).max(1);
    let mut conn = state.db.acquire().await?;
    let counts = sqlx::query!(
        r#"SELECT count(*) FILTER (WHERE dead_at IS NOT NULL) AS "dead!",
                  count(*) FILTER (WHERE dead_at IS NULL AND attempts > 0) AS "failing!",
                  count(*) FILTER (WHERE dead_at IS NULL AND attempts = 0) AS "waiting!"
           FROM jobs"#
    )
    .fetch_one(&mut *conn)
    .await?;
    let mut jobs = sqlx::query_as!(
        Job,
        r#"SELECT id, kind, key, payload, attempts, last_error,
                  to_char(created_at AT TIME ZONE 'UTC', 'FMDD Mon YYYY, HH24:MI:SS') AS "created_at!",
                  to_char(run_at AT TIME ZONE 'UTC', 'FMDD Mon YYYY, HH24:MI:SS') AS "run_at!",
                  to_char(dead_at AT TIME ZONE 'UTC', 'FMDD Mon YYYY, HH24:MI:SS') AS dead_at,
                  dead_at IS NULL AND run_at < now() - interval '1 minute' AS "overdue!"
           FROM jobs
           WHERE CASE $1::text
                     WHEN 'dead' THEN dead_at IS NOT NULL
                     WHEN 'failing' THEN dead_at IS NULL AND attempts > 0
                     ELSE dead_at IS NULL AND attempts = 0
                 END
           ORDER BY jobs.dead_at DESC, jobs.run_at, id
           LIMIT $2 OFFSET $3"#,
        show.as_str(),
        PAGE as i64 + 1,
        i64::from(page - 1) * PAGE as i64
    )
    .fetch_all(&mut *conn)
    .await?;
    // One more than a page holds was asked for, to know if there are more.
    let more = jobs.len() > PAGE;
    jobs.truncate(PAGE);
    let tab = |show, name, count| Tab { show, name, count };
    Ok(render(&JobsPage {
        show,
        tabs: [
            tab(Show::Dead, "Dead", counts.dead),
            tab(Show::Failing, "Failing", counts.failing),
            tab(Show::Waiting, "Waiting", counts.waiting),
        ],
        jobs,
        page,
        more,
        due: query.due,
    }))
}

/// A pending job with the same key as a dead one.
struct Twin {
    id: Uuid,
    run_at: String,
    /// Whether it is due already, and so may be running.
    due: bool,
}

#[derive(Template)]
#[template(path = "admin/job.html")]
struct JobPage {
    job: Job,
    /// Its payload, laid out.
    payload: String,
    /// The pending job that will do a dead one's work, and is brought forward in its place.
    twin: Option<Twin>,
    /// The Delivery a `deliver` job is for.
    delivery: Option<deliver::Subject>,
    reason: String,
    /// What is wrong with the reason.
    error: Option<String>,
    /// Why the job wasn't run again.
    refused: Option<&'static str>,
    reason_length: usize,
}

fn gone() -> PageError {
    PageError::new(
        StatusCode::NOT_FOUND,
        "That job isn't in the queue. A job leaves it once it has finished, and a dead one is deleted after 30 days.",
    )
}

async fn load(conn: &mut PgConnection, id: &str) -> Result<JobPage, PageError> {
    let id: Uuid = id.parse().map_err(|_| gone())?;
    let job = sqlx::query_as!(
        Job,
        r#"SELECT id, kind, key, payload, attempts, last_error,
                  to_char(created_at AT TIME ZONE 'UTC', 'FMDD Mon YYYY, HH24:MI:SS') AS "created_at!",
                  to_char(run_at AT TIME ZONE 'UTC', 'FMDD Mon YYYY, HH24:MI:SS') AS "run_at!",
                  to_char(dead_at AT TIME ZONE 'UTC', 'FMDD Mon YYYY, HH24:MI:SS') AS dead_at,
                  dead_at IS NULL AND run_at < now() - interval '1 minute' AS "overdue!"
           FROM jobs WHERE id = $1"#,
        id
    )
    .fetch_optional(&mut *conn)
    .await?
    .ok_or_else(gone)?;
    let twin = match &job.dead_at {
        Some(_) => {
            sqlx::query_as!(
                Twin,
                r#"SELECT id,
                          to_char(run_at AT TIME ZONE 'UTC', 'FMDD Mon YYYY, HH24:MI:SS') AS "run_at!",
                          run_at <= now() AS "due!"
                   FROM jobs WHERE key = $1 AND dead_at IS NULL"#,
                job.key
            )
            .fetch_optional(&mut *conn)
            .await?
        }
        None => None,
    };
    let delivery = if job.kind == deliver::DELIVER_JOB {
        deliver::subject(conn, &job.payload).await?
    } else {
        None
    };
    Ok(JobPage {
        payload: format!("{:#}", job.payload),
        job,
        twin,
        delivery,
        reason: String::new(),
        error: None,
        refused: None,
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
pub struct RunAgainForm {
    #[serde(default)]
    reason: String,
}

/// Runs a dead job again, for the reason given.
pub async fn run_again(
    State(state): State<AppState>,
    Extension(operator): Extension<Operator>,
    Path(id): Path<String>,
    form: Result<Form<RunAgainForm>, FormRejection>,
) -> Result<Response, PageError> {
    let Form(form) =
        form.map_err(|_| PageError::new(StatusCode::BAD_REQUEST, "We couldn't read that form."))?;
    let reason = form.reason.trim();
    let error = if reason.is_empty() {
        Some("Say why you're running it again.".to_owned())
    } else if reason.chars().count() > REASON_LENGTH {
        Some(format!("Keep the reason to {REASON_LENGTH} characters."))
    } else if reason.chars().any(char::is_control) {
        Some("Keep the reason to one line of plain text.".to_owned())
    } else {
        None
    };
    if let Some(error) = error {
        return with_problem(&state.db, &id, StatusCode::UNPROCESSABLE_ENTITY, |page| {
            page.reason = reason.to_owned();
            page.error = Some(error);
        })
        .await;
    }
    let job_id: Uuid = id.parse().map_err(|_| gone())?;
    let refused = match jobs::run_again(&state.db, job_id, &operator.acting(reason)).await? {
        // Not the job's own page: it may finish, and be gone, at any moment.
        RunAgain::Queued => return Ok(Redirect::to("/jobs?due=dead").into_response()),
        RunAgain::BroughtForward => {
            return Ok(Redirect::to("/jobs?due=waiting").into_response());
        }
        RunAgain::NotDead => {
            "This job isn't dead any more, so nothing was changed. Someone may have run it again a moment ago."
        }
        RunAgain::NotThisKind => {
            "This kind of job can't be run again, so nothing was changed. What to do instead is below."
        }
        RunAgain::SomeoneElse => {
            "Someone else is running this job again right now, so nothing was changed. Look at the job queue in a few seconds."
        }
        RunAgain::AlreadyDue => {
            "Another job with the same key is due already, so nothing was changed. It will do the same work."
        }
        RunAgain::Busy => {
            "A job with the same key is running, or was queued or finished a moment ago, so nothing was changed. Look again in a few minutes."
        }
    };
    with_problem(&state.db, &id, StatusCode::CONFLICT, |page| {
        page.reason = reason.to_owned();
        page.refused = Some(refused);
    })
    .await
}

/// The job's page again, saying what went wrong.
async fn with_problem(
    db: &PgPool,
    id: &str,
    status: StatusCode,
    say: impl FnOnce(&mut JobPage),
) -> Result<Response, PageError> {
    let mut conn = db.acquire().await?;
    let mut page = load(&mut conn, id).await?;
    say(&mut page);
    Ok((status, render(&page)).into_response())
}
