//! A registered domain's age, from its registry's RDAP record (RFC 9083),
//! found through IANA's bootstrap list (RFC 9224). Looked up by a job queued
//! at sign-up, so a slow registry never holds a sign-up up.

use futures_util::future::BoxFuture;
use jiff::{SignedDuration, Timestamp};
use serde::Deserialize;
use serde_json::json;
use sqlx::PgConnection;
use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use url::Url;

use super::reviews::{self, Reason};
use super::{Checks, registry_domain};
use crate::jobs::{self, Job, NewJob};

/// The job that looks up a Domain's age.
pub const JOB: &str = "rdap-age";

/// A domain younger than this is flagged.
pub const NEW_DAYS: i64 = 30;

/// What a registry says about a domain.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Registration {
    /// It was registered then.
    On(Timestamp),
    /// Its record has no registration date.
    NoDate,
    /// The registry has no record of it.
    NotFound,
    /// Its registry has no RDAP server.
    NoServer,
}

/// Why a lookup got no answer, to try again later.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RdapFailed(pub String);

impl fmt::Display for RdapFailed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for RdapFailed {}

/// Looks up when domains were registered.
pub trait Rdap: Send + Sync {
    /// What the registry of `domain`, a registered domain, says about it.
    fn registration<'a>(
        &'a self,
        domain: &'a str,
    ) -> BoxFuture<'a, Result<Registration, RdapFailed>>;
}

/// IANA's list of RDAP servers.
pub const IANA_BOOTSTRAP: &str = "https://data.iana.org/rdap/dns.json";

/// How long IANA's list is kept in memory.
const BOOTSTRAP_LIFE: Duration = Duration::from_secs(24 * 60 * 60);

/// How long one request may take.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// The registries' own RDAP servers, found through IANA's list.
pub struct Registries {
    http: reqwest::Client,
    bootstrap: Url,
    servers: Mutex<Option<(Instant, Arc<Servers>)>>,
}

/// Each set of TLDs and the RDAP servers that answer for them.
type Servers = Vec<(Vec<String>, Vec<Url>)>;

#[derive(Deserialize)]
struct Bootstrap {
    services: Vec<(Vec<String>, Vec<String>)>,
}

#[derive(Deserialize)]
struct Record {
    #[serde(default)]
    events: Vec<Event>,
}

#[derive(Deserialize)]
struct Event {
    #[serde(rename = "eventAction")]
    action: String,
    #[serde(rename = "eventDate")]
    date: Option<String>,
}

impl Registries {
    /// Finds servers through the list at `bootstrap`, which is IANA's
    /// ([`IANA_BOOTSTRAP`]) but in tests.
    pub fn new(bootstrap: Url) -> Result<Self, reqwest::Error> {
        let http = reqwest::Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .user_agent("Posthouse")
            .build()?;
        Ok(Self {
            http,
            bootstrap,
            servers: Mutex::new(None),
        })
    }

    /// IANA's list, fetched at most once a day.
    async fn servers(&self) -> Result<Arc<Servers>, RdapFailed> {
        if let Some((fetched, servers)) = &*self.servers.lock().expect("not poisoned")
            && fetched.elapsed() < BOOTSTRAP_LIFE
        {
            return Ok(servers.clone());
        }
        let failed = |error: reqwest::Error| {
            RdapFailed(format!(
                "couldn't fetch IANA's list of RDAP servers: {error}"
            ))
        };
        let bootstrap: Bootstrap = self
            .http
            .get(self.bootstrap.clone())
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(failed)?
            .json()
            .await
            .map_err(failed)?;
        let servers: Servers = bootstrap
            .services
            .into_iter()
            .map(|(tlds, urls)| {
                let tlds = tlds
                    .into_iter()
                    .map(|tld| tld.to_ascii_lowercase())
                    .collect();
                let mut urls: Vec<Url> =
                    urls.iter().filter_map(|url| Url::parse(url).ok()).collect();
                // HTTPS first, as RFC 9224 says.
                urls.sort_by_key(|url| url.scheme() != "https");
                (tlds, urls)
            })
            .collect();
        let servers = Arc::new(servers);
        *self.servers.lock().expect("not poisoned") = Some((Instant::now(), servers.clone()));
        Ok(servers)
    }
}

/// The server for the longest of the domain's suffixes on the list.
fn server_for(servers: &Servers, domain: &str) -> Option<Url> {
    let mut suffix = domain;
    while let Some((_, rest)) = suffix.split_once('.') {
        suffix = rest;
        let found = servers
            .iter()
            .find(|(tlds, _)| tlds.iter().any(|tld| tld == suffix))
            .and_then(|(_, urls)| urls.first());
        if let Some(url) = found {
            return Some(url.clone());
        }
    }
    None
}

impl Rdap for Registries {
    fn registration<'a>(
        &'a self,
        domain: &'a str,
    ) -> BoxFuture<'a, Result<Registration, RdapFailed>> {
        Box::pin(async move {
            let servers = self.servers().await?;
            let Some(mut url) = server_for(&servers, domain) else {
                return Ok(Registration::NoServer);
            };
            // Base URLs end in a slash, but not every one on the list does.
            if !url.path().ends_with('/') {
                url.set_path(&format!("{}/", url.path()));
            }
            let url = url
                .join(&format!("domain/{domain}"))
                .map_err(|error| RdapFailed(format!("a bad RDAP server address: {error}")))?;
            let failed = |error: reqwest::Error| {
                RdapFailed(format!("the registry's RDAP server failed: {error}"))
            };
            let response = self
                .http
                .get(url)
                .header("accept", "application/rdap+json")
                .send()
                .await
                .map_err(failed)?;
            if response.status() == reqwest::StatusCode::NOT_FOUND {
                return Ok(Registration::NotFound);
            }
            let record: Record = response
                .error_for_status()
                .map_err(failed)?
                .json()
                .await
                .map_err(failed)?;
            Ok(registered_on(&record))
        })
    }
}

fn registered_on(record: &Record) -> Registration {
    record
        .events
        .iter()
        .find(|event| event.action == "registration")
        .and_then(|event| event.date.as_deref())
        .and_then(parse_date)
        .map_or(Registration::NoDate, Registration::On)
}

/// A date as RFC 3339 writes it, or with no time zone, which some
/// registries leave out, taken as UTC.
fn parse_date(date: &str) -> Option<Timestamp> {
    date.parse().ok().or_else(|| {
        let civil = date.parse::<jiff::civil::DateTime>().ok()?;
        jiff::tz::TimeZone::UTC.to_timestamp(civil).ok()
    })
}

/// The local stack's stand-in for the registries: names to try each answer
/// with, and every other domain registered long ago.
pub struct StandIn;

impl StandIn {
    /// Each test name, and what it shows.
    pub const NAMES: [(&str, &str); 4] = [
        ("rdap-young.test", "registered 3 days ago"),
        ("rdap-no-date.test", "a record with no registration date"),
        ("rdap-no-server.test", "a registry with no RDAP server"),
        ("rdap-fails.test", "a registry whose server always fails"),
    ];
}

impl Rdap for StandIn {
    fn registration<'a>(
        &'a self,
        domain: &'a str,
    ) -> BoxFuture<'a, Result<Registration, RdapFailed>> {
        Box::pin(async move {
            match domain {
                "rdap-young.test" => Ok(Registration::On(
                    Timestamp::now() - SignedDuration::from_hours(3 * 24),
                )),
                "rdap-no-date.test" => Ok(Registration::NoDate),
                "rdap-no-server.test" => Ok(Registration::NoServer),
                "rdap-fails.test" => Err(RdapFailed("the stand-in always fails for it".into())),
                _ => Ok(Registration::On(
                    "2010-01-01T00:00:00Z".parse().expect("a valid time"),
                )),
            }
        })
    }
}

pub fn job(domain_id: uuid::Uuid) -> NewJob {
    super::job(JOB, domain_id)
}

/// The `rdap-age` job: flags a domain younger than 30 days, or one whose age
/// its registry won't say. A registry that fails is tried again, and only
/// once the job is dead is the age unknown ([`gave_up`]).
pub async fn look_up_age(
    conn: &mut PgConnection,
    job: &Job,
    checks: &Checks,
) -> Result<(), jobs::Error> {
    let Some((domain_id, name)) = super::domain(conn, job).await? else {
        return Ok(());
    };
    // Signed up before public suffixes were refused: no registry holds it.
    let Some(registered) = registry_domain(&name) else {
        let (reason, details) = unknown(&name, "it is a public suffix, not a registered domain");
        reviews::raise(conn, domain_id, reason, details).await?;
        return Ok(());
    };
    let (reason, details) = match checks.rdap.registration(registered).await? {
        Registration::On(at)
            if at > Timestamp::now() - SignedDuration::from_hours(NEW_DAYS * 24) =>
        {
            (
                Reason::NewDomain,
                json!({ "registered_domain": registered, "registered_at": at.to_string() }),
            )
        }
        Registration::On(_) => return Ok(()),
        Registration::NoDate => unknown(registered, "its RDAP record has no registration date"),
        Registration::NotFound => unknown(registered, "its registry has no RDAP record of it"),
        Registration::NoServer => unknown(registered, "its registry has no RDAP server"),
    };
    reviews::raise(conn, domain_id, reason, details).await?;
    Ok(())
}

fn unknown(registered: &str, why: &str) -> (Reason, serde_json::Value) {
    (
        Reason::AgeUnknown,
        json!({ "registered_domain": registered, "why": why }),
    )
}

/// What a dead `rdap-age` job leaves: the age is unknown.
pub async fn gave_up(conn: &mut PgConnection, job: &Job, error: &str) -> Result<(), jobs::Error> {
    let domain_id = super::domain_id(job)?;
    let details = json!({ "why": "its registry's RDAP server kept failing", "last_error": error });
    reviews::raise(conn, domain_id, Reason::AgeUnknown, details).await?;
    Ok(())
}
