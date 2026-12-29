//! The records page: the DNS records a Domain needs, and what the latest
//! Check found of each (docs/build-plan.md, step 6). Only the members of the
//! Domain's Workspace can open it.
//!
//! Loading the page checks the Domain, reusing a result less than a minute
//! old, and "Check now" checks it again, at most once every 10 seconds per
//! Domain. The page's script re-checks every 15 seconds while any record
//! isn't right, asking for the records section alone.

use askama::Template;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{Html, IntoResponse, Redirect, Response};
use serde::Deserialize;
use std::time::Duration;
use uuid::Uuid;

use super::session::WebSession;
use super::{PageError, render};
use crate::audit::{self, Caller};
use crate::checks::checker::{self, Applied, By};
use crate::checks::records::{
    self, DMARC_RECORD, Finding, Findings, MX_HOSTS, SPF_RECORD, Stage, Status,
};
use crate::checks::reviews::Hold;
use crate::dkim;
use crate::state::AppState;

/// How old a result may be and still be shown on loading the page.
const REUSE: Duration = Duration::from_secs(60);
/// How often the website may start a Check of one Domain.
pub const CHECK_EVERY: Duration = Duration::from_secs(10);

/// The Domain, as its Workspace's members see it.
struct Domain {
    id: Uuid,
    name: String,
    stage: Stage,
    token: String,
    findings: Option<Findings>,
    /// Seconds since the latest Check.
    age: Option<f64>,
    dbl_clean: bool,
    dropped: Option<(Stage, String)>,
    taken: bool,
    /// The name the blocklist lists, while that keeps the Domain Unverified.
    listed: Option<String>,
    /// Whether its DKIM keys are published.
    dkim_keys: bool,
    /// How its Reviews stop it sending.
    hold: Option<Hold>,
}

fn not_found() -> PageError {
    PageError::new(StatusCode::NOT_FOUND, "We couldn't find that domain.")
}

/// The Domain, if the User is a member of its Workspace.
async fn domain(state: &AppState, user_id: Uuid, id: &str) -> Result<Domain, PageError> {
    let id: Uuid = id.parse().map_err(|_| not_found())?;
    let row = sqlx::query!(
        r#"SELECT d.name, d.stage, d.ownership_token, d.last_check,
                  extract(epoch FROM clock_timestamp() - d.checked_at)::float8 AS age,
                  d.dbl_clean_at IS NOT NULL AS "dbl_clean!",
                  d.dropped_from, to_char(d.dropped_at, 'FMDD Mon YYYY') AS dropped_on,
                  d.stage = 'unverified' AND EXISTS (
                      SELECT 1 FROM domains o
                      WHERE o.name = d.name AND o.id <> d.id AND o.stage <> 'unverified'
                  ) AS "taken!",
                  (SELECT r.details ->> 'name' FROM domain_reviews r
                   WHERE r.domain_id = d.id AND r.reason = 'dbl_listed'
                     AND r.state <> 'cleared' AND d.stage = 'unverified'
                   ORDER BY r.raised_at LIMIT 1) AS listed,
                  EXISTS (SELECT 1 FROM dkim_keys k WHERE k.domain_id = d.id) AS "dkim_keys!",
                  held_by_review(d.id) AS hold
           FROM domains d
           JOIN workspace_members m ON m.workspace_id = d.workspace_id
           WHERE d.id = $1 AND m.user_id = $2"#,
        id,
        user_id
    )
    .fetch_optional(&state.db)
    .await?
    .ok_or_else(not_found)?;
    let stage = Stage::parse(&row.stage)
        .ok_or_else(|| PageError::internal(format!("unknown Domain stage {}", row.stage)))?;
    // A result kept by an older version of the server may not read: it is
    // only shown, so it is ignored, and the next Check replaces it.
    let findings = row
        .last_check
        .and_then(|check| serde_json::from_value(check).ok());
    let dropped = row
        .dropped_from
        .as_deref()
        .and_then(Stage::parse)
        .zip(row.dropped_on);
    Ok(Domain {
        id,
        name: row.name,
        stage,
        token: row.ownership_token,
        findings,
        age: row.age,
        dbl_clean: row.dbl_clean,
        dropped,
        taken: row.taken,
        listed: row.listed,
        dkim_keys: row.dkim_keys,
        hold: Hold::parse(row.hold.as_deref()),
    })
}

/// Whether the website started a Check.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Checking {
    Started,
    /// A Check began in the last 10 seconds, or one finished within the
    /// time its result may be reused.
    TooSoon,
}

/// Checks the Domain for the User, unless a Check began in the last 10
/// seconds, or one finished within `reuse`. The 10 seconds are claimed in
/// one statement, so two requests can't both start one.
async fn check(
    state: &AppState,
    session: &WebSession,
    caller: &Caller,
    domain_id: Uuid,
    reuse: Duration,
) -> Result<Checking, PageError> {
    let acting = session.actor().by(caller);
    let mut tx = audit::begin(&state.db, &acting).await?;
    let began = sqlx::query_scalar!(
        r#"UPDATE domains SET check_claimed_at = clock_timestamp()
           WHERE id = $1
             AND (check_claimed_at IS NULL
                  OR check_claimed_at <= clock_timestamp() - make_interval(secs => $2))
             AND (checked_at IS NULL
                  OR checked_at <= clock_timestamp() - make_interval(secs => $3))
           RETURNING extract(epoch FROM clock_timestamp())::float8 AS "began!""#,
        domain_id,
        CHECK_EVERY.as_secs_f64(),
        reuse.as_secs_f64()
    )
    .fetch_optional(&mut *tx)
    .await?;
    tx.commit().await?;
    let Some(began) = began else {
        return Ok(Checking::TooSoon);
    };
    let mut conn = state.db.acquire().await?;
    let Some(Ok(target)) = checker::target(&mut conn, domain_id).await? else {
        return Ok(Checking::Started);
    };
    drop(conn);
    let looked = checker::look(&state.checks, &target).await;
    let mut tx = audit::begin(&state.db, &acting).await?;
    let applied = checker::apply(&mut tx, domain_id, began, By::Website, &looked).await?;
    tx.commit().await?;
    if let Applied::At { from, .. } = applied {
        checker::keep_checking(&state.db, domain_id, from.is_some()).await?;
    }
    Ok(Checking::Started)
}

#[derive(Deserialize)]
pub struct PageQuery {
    /// Set when "Check now" was pressed too soon after the last Check.
    #[serde(default)]
    checked: Option<String>,
}

/// The records page.
pub async fn page(
    State(state): State<AppState>,
    session: WebSession,
    caller: Caller,
    Path(id): Path<String>,
    Query(query): Query<PageQuery>,
) -> Result<Response, PageError> {
    let mut domain = domain(&state, session.user_id, &id).await?;
    if !domain.taken && domain.listed.is_none() {
        check(&state, &session, &caller, domain.id, REUSE).await?;
        domain = self::domain(&state, session.user_id, &id).await?;
    }
    let too_soon = query.checked.as_deref() == Some("recently");
    let records = section(&domain, too_soon)?;
    Ok(render(&DomainPage {
        notices: page_notices(&domain),
        domain,
        records,
    }))
}

#[derive(Deserialize)]
pub struct CheckQuery {
    /// Set by the page's script, which wants the records section alone.
    #[serde(default)]
    section: Option<String>,
}

/// "Check now", and the page's script.
pub async fn check_now(
    State(state): State<AppState>,
    session: WebSession,
    caller: Caller,
    Path(id): Path<String>,
    Query(query): Query<CheckQuery>,
) -> Result<Response, PageError> {
    let domain = domain(&state, session.user_id, &id).await?;
    let mut checking = Checking::Started;
    if !domain.taken && domain.listed.is_none() {
        checking = check(&state, &session, &caller, domain.id, Duration::ZERO).await?;
    }
    if query.section.is_none() {
        let to = match checking {
            Checking::Started => format!("/domains/{}", domain.id),
            Checking::TooSoon => format!("/domains/{}?checked=recently#check-now", domain.id),
        };
        return Ok(Redirect::to(&to).into_response());
    }
    let domain = self::domain(&state, session.user_id, &id).await?;
    if domain.taken || domain.listed.is_some() {
        // The page shows a notice in place of the records: it reloads.
        return Ok(Html("<section data-records data-reload></section>").into_response());
    }
    Ok(Html(section(&domain, false)?).into_response())
}

#[derive(Template)]
#[template(path = "domain.html")]
struct DomainPage {
    domain: Domain,
    notices: Vec<String>,
    /// The records section, rendered on its own for the script too.
    records: String,
}

/// What the page says above the records.
fn page_notices(domain: &Domain) -> Vec<String> {
    let mut notices = Vec::new();
    if let Some((from, on)) = &domain.dropped {
        notices.push(format!(
            "{} dropped back from {} to {} on {on}, because records it needs stopped being right. Fix what's marked below, and it moves up again on its own.",
            domain.name,
            from.name(),
            domain.stage.name()
        ));
    }
    notices
}

/// One record to add.
struct Entry {
    kind: &'static str,
    host: String,
    value: String,
    /// The value isn't ready to add yet.
    waiting: bool,
    /// What the latest Check found of this record, in a card of several
    /// records checked one by one, such as DKIM's two CNAMEs.
    state: Option<CardState>,
}

impl Entry {
    fn label(&self) -> &'static str {
        self.state.map_or("", CardState::label)
    }

    fn class(&self) -> &'static str {
        self.state.map_or("", CardState::class)
    }
}

/// One record's card.
struct Card {
    key: &'static str,
    title: &'static str,
    why: String,
    /// A mark beside the title, such as "Add this first".
    flag: Option<&'static str>,
    state: CardState,
    entries: Vec<Entry>,
    problem: Option<String>,
    found: Vec<String>,
    note: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CardState {
    Right,
    Missing,
    Wrong,
    Unknown,
    Waiting,
    /// Ready to check, but not checked yet.
    Checking,
}

impl CardState {
    fn of(status: Status) -> Self {
        match status {
            Status::Right => Self::Right,
            Status::Missing => Self::Missing,
            Status::Wrong => Self::Wrong,
            Status::Unknown => Self::Unknown,
        }
    }

    fn class(self) -> &'static str {
        match self {
            Self::Right => "right",
            Self::Missing => "missing",
            Self::Wrong => "wrong",
            Self::Unknown => "unknown",
            Self::Waiting | Self::Checking => "waiting",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Right => "Found",
            Self::Missing => "Not found",
            Self::Wrong => "Needs a fix",
            Self::Unknown => "Couldn't check",
            Self::Waiting => "Not yet",
            Self::Checking => "Checking",
        }
    }
}

impl Card {
    /// The record, named for a copy button's label: "the SPF record", but
    /// "the Ownership record", whose title says it already.
    fn record(&self) -> String {
        if self.title.ends_with(" record") {
            self.title.to_owned()
        } else {
            format!("{} record", self.title)
        }
    }

    fn from(
        key: &'static str,
        title: &'static str,
        why: String,
        entries: Vec<Entry>,
        finding: Option<&Finding>,
    ) -> Self {
        let state = finding.map_or(CardState::Unknown, |f| CardState::of(f.status));
        Self {
            key,
            title,
            why,
            flag: None,
            state,
            entries,
            problem: finding.and_then(|f| f.problem.clone()),
            found: finding.map(|f| f.found.clone()).unwrap_or_default(),
            note: None,
        }
    }

    fn label(&self) -> &'static str {
        self.state.label()
    }

    fn class(&self) -> &'static str {
        self.state.class()
    }
}

/// A group of cards.
struct Group {
    title: &'static str,
    intro: String,
    cards: Vec<Card>,
}

#[derive(Template)]
#[template(path = "domain_records.html")]
struct RecordsSection<'a> {
    domain: &'a Domain,
    groups: Vec<Group>,
    summary: String,
    all_right: bool,
    checked: String,
    too_soon: bool,
    unreachable: Option<String>,
}

fn entry(kind: &'static str, host: &str, value: &str) -> Entry {
    Entry {
        kind,
        host: host.to_owned(),
        value: value.to_owned(),
        waiting: false,
        state: None,
    }
}

/// When the latest Check ran, in words.
fn checked(age: Option<f64>) -> String {
    let Some(age) = age else {
        return "Not checked yet".into();
    };
    let minutes = (age / 60.0).floor() as i64;
    match minutes {
        ..1 => "Checked just now".into(),
        1 => "Checked a minute ago".into(),
        2..60 => format!("Checked {minutes} minutes ago"),
        60..120 => "Checked an hour ago".into(),
        _ if minutes < 48 * 60 => format!("Checked {} hours ago", minutes / 60),
        _ => format!("Checked {} days ago", minutes / (24 * 60)),
    }
}

/// The records section: every record at once, in the order they are added.
/// The records section. `too_soon` says "Check now" was pressed too soon
/// after the last Check, which the section then says.
fn section(domain: &Domain, too_soon: bool) -> Result<String, PageError> {
    let name = &domain.name;
    let f = domain.findings.as_ref();
    let verified = domain.stage >= Stage::Verified;

    let mut ownership = Card::from(
        "ownership",
        "Ownership record",
        "Proves the domain is yours. It's needed once: when we find it, the domain is Verified."
            .into(),
        vec![entry(
            "TXT",
            &records::ownership_name(name),
            &records::ownership_value(&domain.token),
        )],
        f.map(|f| &f.ownership),
    );
    if verified {
        ownership.state = CardState::Right;
        ownership.problem = None;
        ownership.found = Vec::new();
        ownership.note = Some("Proven. You can leave this record in place or remove it.".into());
    } else {
        ownership.flag = Some("Add this first");
        if ownership.state == CardState::Right && !domain.dbl_clean {
            ownership.note = Some(
                "Found. We're waiting for Spamhaus's blocklist to answer before the domain is Verified."
                    .into(),
            );
        }
    }

    let spf_finding = f.map(|f| &f.spf);
    let spf_value = spf_finding
        .and_then(|f| f.suggested.clone())
        .unwrap_or_else(|| SPF_RECORD.into());
    let spf = Card::from(
        "spf",
        "SPF",
        "Tells other mail servers that Posthouse may send mail as this domain. A domain has only one SPF record, so if it has one already, change that one.".into(),
        vec![entry("TXT", name, &spf_value)],
        spf_finding,
    );

    let dkim = dkim_card(domain);

    let dmarc_finding = f.map(|f| &f.dmarc);
    let mut dmarc = Card::from(
        "dmarc",
        "DMARC",
        "Tells receivers what to do with mail that claims to be from this domain but isn't. p=none only asks them to deliver it as usual.".into(),
        vec![entry("TXT", &format!("_dmarc.{name}"), DMARC_RECORD)],
        dmarc_finding,
    );
    if let Some(parent) = dmarc_finding.and_then(|f| f.inherited_from.as_deref()) {
        dmarc.note = Some(format!(
            "Inherited from {parent}, whose DMARC record covers this domain too. You don't need one of your own."
        ));
        dmarc.found = Vec::new();
    }

    let mx = Card::from(
        "mx",
        "MX",
        "Sends mail for this domain to Posthouse. Change these last: until you do, mail keeps arriving wherever it does now.".into(),
        MX_HOSTS
            .iter()
            .map(|(preference, host)| entry("MX", name, &format!("{preference} {host}")))
            .collect(),
        f.map(|f| &f.mx),
    );

    let groups = vec![
        Group {
            title: "Prove it's yours",
            intro: format!(
                "Add these at your DNS provider, wherever {name}'s DNS is managed. Some providers add {name} to the end of a name for you: if yours does, enter only the part before it."
            ),
            cards: vec![ownership],
        },
        Group {
            title: "Send mail as your domain",
            intro: "These let Posthouse send mail for you without it landing in spam.".into(),
            cards: vec![spf, dkim, dmarc],
        },
        Group {
            title: "When you're ready for mail to arrive here",
            intro: "Move these last, once your addresses are set up and your old mail is in."
                .into(),
            cards: vec![mx],
        },
    ];
    let cards: Vec<&Card> = groups.iter().flat_map(|group| group.cards.iter()).collect();
    let right = cards
        .iter()
        .filter(|card| card.state == CardState::Right)
        .count();
    let waiting = cards
        .iter()
        .filter(|card| card.state == CardState::Waiting)
        .count();
    // An Unverified Domain whose records are all found may still be waiting
    // for the blocklist, so it is re-checked until it is Verified, and a
    // Verified one waiting for its DKIM keys until they show.
    let all_right = right == cards.len() && domain.stage >= Stage::Verified;
    let summary = format!("{right} of {} records found", cards.len() - waiting);
    let unreachable = f.and_then(|f| {
        if f.gone {
            Some(format!("{name} doesn't seem to exist in DNS any more. If it has expired, renew it with your registrar."))
        } else {
            f.unreachable.as_ref().map(|why| format!("We couldn't check {name}'s records. {why} We'll keep trying."))
        }
    });
    RecordsSection {
        domain,
        groups,
        summary,
        all_right,
        checked: checked(domain.age),
        too_soon,
        unreachable,
    }
    .render()
    .map_err(PageError::internal)
}

/// The DKIM card: a CNAME for each key, each with what the latest Check
/// found of it once the keys are published.
fn dkim_card(domain: &Domain) -> Card {
    let name = &domain.name;
    let findings = domain
        .findings
        .as_ref()
        .filter(|f| domain.dkim_keys && f.dkim_checked)
        .map(|f| &f.dkim);
    let entries: Vec<Entry> = dkim::SELECTORS
        .into_iter()
        .enumerate()
        .map(|(i, selector)| {
            let host = dkim::cname(selector, name);
            if !domain.dkim_keys {
                return Entry {
                    kind: "CNAME",
                    host,
                    value: if domain.stage >= Stage::Verified {
                        "Being prepared. It will show here once it's ready."
                    } else {
                        "Available once the domain is verified"
                    }
                    .into(),
                    waiting: true,
                    state: None,
                };
            }
            Entry {
                state: Some(findings.map_or(CardState::Checking, |f| CardState::of(f[i].status))),
                ..entry("CNAME", &host, &dkim::target(selector, domain.id))
            }
        })
        .collect();
    let states: Vec<CardState> = entries.iter().filter_map(|entry| entry.state).collect();
    let state = if states.is_empty() {
        CardState::Waiting
    } else if states.contains(&CardState::Checking) {
        CardState::Checking
    } else if states.iter().all(|state| *state == CardState::Right) {
        CardState::Right
    } else if states.contains(&CardState::Wrong) {
        CardState::Wrong
    } else if states.contains(&CardState::Missing) {
        CardState::Missing
    } else {
        CardState::Unknown
    };
    // The CNAMEs pointing elsewhere: what they point to, and which they are.
    let wrong: Vec<(&str, &Finding)> = findings
        .map(|f| {
            dkim::SELECTORS
                .into_iter()
                .zip(f.iter())
                .filter(|(_, f)| f.status == Status::Wrong)
                .collect()
        })
        .unwrap_or_default();
    let found = wrong
        .iter()
        .flat_map(|(_, f)| f.found.iter().cloned())
        .collect();
    let problem = match wrong.as_slice() {
        [] => None,
        [(selector, _)] => Some(format!(
            "The {selector} record points somewhere else. Change it to point at its value below, where we publish this domain's key."
        )),
        _ => Some(
            "The ph1 and ph2 records point somewhere else. Change each to point at its value below, where we publish this domain's keys."
                .into(),
        ),
    };
    Card {
        key: "dkim",
        title: "DKIM",
        why: "Two records that let receivers check our signature on the mail we send for you. Both are needed: the second is the key we move to next."
            .into(),
        flag: None,
        state,
        entries,
        problem,
        found,
        note: None,
    }
}

impl Domain {
    fn stage_name(&self) -> &'static str {
        self.stage.name()
    }

    /// How its Reviews stop it sending, for the page's script, which reloads when that changes.
    fn hold_name(&self) -> &'static str {
        match self.hold {
            Some(Hold::InReview) => "in-review",
            Some(Hold::Refused) => "refused",
            None => "",
        }
    }

    /// What to do next, at this stage.
    fn next_step(&self) -> String {
        let name = &self.name;
        match self.stage {
            Stage::Unverified => format!(
                "Add the records below to prove {name} is yours, then set up sending. Each turns green as soon as we find it."
            ),
            Stage::Verified => {
                format!("{name} is yours. Next, the records that let Posthouse send mail as it.")
            }
            // Its Reviews stop it sending, which the page says itself.
            Stage::SendingReady if self.hold.is_some() => format!(
                "The records for sending mail as {name} are in place. Move its MX records when you're ready for mail to arrive here."
            ),
            Stage::Receiving if self.hold.is_some() => {
                format!("Every record is in place: mail for {name} arrives at Posthouse.")
            }
            Stage::SendingReady => format!(
                "Posthouse can send mail as {name}. Move its MX records when you're ready for mail to arrive here."
            ),
            Stage::Receiving => {
                format!("Everything is in place: mail for {name} arrives at Posthouse.")
            }
        }
    }
}
