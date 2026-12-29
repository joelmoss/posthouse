//! Spamhaus's domain blocklist (DBL), through its Data Query Service.
//!
//! A name is looked up as an A record under the zone, and the answer's
//! address says why it is listed (<https://www.spamhaus.org/faq/section/Spamhaus%20DBL>).
//! No such name means it isn't listed. Any other answer, such as the
//! `127.255.255.x` errors, is a failed lookup, never a clean one.

use futures_util::StreamExt;
use futures_util::stream::FuturesUnordered;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::PgConnection;
use std::net::Ipv4Addr;
use std::time::Duration;
use uuid::Uuid;

use super::dns::DnsFailed;
use super::reviews::{self, Reason};
use super::{Checks, registered_domain};
use crate::jobs::{self, Job};

/// The job that retries a lookup that failed at sign-up.
pub const JOB: &str = "dbl-lookup";

/// How long the whole lookup may take, during a sign-up or a job.
pub const TIMEOUT: Duration = Duration::from_secs(2);

/// Why a name is listed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Listing {
    Spam,
    Phishing,
    Malware,
    Botnet,
    /// A legitimate domain abused to send spam.
    AbusedSpam,
    /// A legitimate domain's redirector, abused in spam.
    AbusedRedirector,
    AbusedPhishing,
    AbusedMalware,
    AbusedBotnet,
}

impl Listing {
    /// The listing an answer's address stands for.
    fn from_answer(answer: Ipv4Addr) -> Option<Self> {
        let [127, 0, 1, code] = answer.octets() else {
            return None;
        };
        Some(match code {
            2 => Self::Spam,
            4 => Self::Phishing,
            5 => Self::Malware,
            6 => Self::Botnet,
            102 => Self::AbusedSpam,
            103 => Self::AbusedRedirector,
            104 => Self::AbusedPhishing,
            105 => Self::AbusedMalware,
            106 => Self::AbusedBotnet,
            _ => return None,
        })
    }

    /// Whether it is a legitimate domain that was abused, which is let
    /// through for review.
    pub fn abused(self) -> bool {
        matches!(
            self,
            Self::AbusedSpam
                | Self::AbusedRedirector
                | Self::AbusedPhishing
                | Self::AbusedMalware
                | Self::AbusedBotnet
        )
    }
}

/// One name that is listed, and why.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Listed {
    pub name: String,
    pub listing: Listing,
}

/// What is listed of a Domain's name and its registered domain, in one order
/// whichever answered first. A Review keeps it as its details.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Listings {
    #[serde(flatten)]
    pub first: Listed,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub also: Vec<Listed>,
    /// The other name, if its lookup failed, so nobody knows if it is listed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unanswered: Option<String>,
}

impl Listings {
    /// Nothing if there are none. The registered domain's come first, and one
    /// of the Domain's own name goes when that is listed for the same reason: a
    /// listed domain lists every name under it.
    pub fn of(mut found: Vec<Listed>, unanswered: Option<String>) -> Option<Self> {
        found.sort_by_key(|one| (one.name.len(), one.listing));
        found.dedup();
        let all = found.clone();
        found.retain(|one| !all.iter().any(|other| other != one && covers(other, one)));
        let mut found = found.into_iter();
        Some(Self {
            first: found.next()?,
            also: found.collect(),
            unanswered,
        })
    }

    pub fn all(&self) -> impl Iterator<Item = &Listed> {
        std::iter::once(&self.first).chain(&self.also)
    }

    /// Whether this is the same listing as one of these: of the same name, of
    /// the registered domain above it, or of the name whose lookup failed as
    /// these were found.
    fn has(&self, one: &Listed) -> bool {
        self.all().any(|known| {
            covers(known, one)
                || known.listing == one.listing && self.unanswered.as_ref() == Some(&one.name)
        })
    }

    /// Those that none of these has.
    pub fn but_for(&self, known: &[&Self]) -> Option<Self> {
        let news = self
            .all()
            .filter(|one| !known.iter().any(|known| known.has(one)))
            .cloned()
            .collect();
        Self::of(news, self.unanswered.clone())
    }

    /// These, once a later lookup has had an answer for the name that had none:
    /// what it is listed for is added, if that is the same as these. Nothing if
    /// there is nothing to change.
    pub fn answered_by(&self, later: &Self) -> Option<Self> {
        let name = self.unanswered.as_ref()?;
        if later.unanswered.as_ref() == Some(name) {
            return None;
        }
        let same = later
            .all()
            .filter(|one| one.name == *name && self.has(one))
            .cloned();
        Self::of(self.all().cloned().chain(same).collect(), None)
    }
}

/// Whether one listing is another, or takes it in.
fn covers(one: &Listed, other: &Listed) -> bool {
    one.listing == other.listing
        && (one.name == other.name || registered_domain(&other.name) == Some(&one.name))
}

/// What the blocklist says about a Domain's name and its registered domain.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Dbl {
    /// Neither is listed.
    Clean,
    /// One is listed as an abused legitimate domain, and neither as worse.
    Abused(Listings),
    /// One is listed as spam, phishing, malware or botnet. Only such listings
    /// are here.
    Listed(Listings),
    /// The lookup failed, and nothing listed was found that would refuse it.
    Failed(String),
}

impl Dbl {
    /// Whether the Domain may become Verified on this answer.
    pub fn clean_enough(&self) -> bool {
        matches!(self, Self::Clean | Self::Abused(_))
    }
}

/// The longest name DNS can look up, in characters.
const LONGEST_NAME: usize = 253;

/// Looks up the name and its registered domain, within [`TIMEOUT`]. It waits
/// for both, so that what it finds is the same whichever is first. A listing
/// counts even if the other lookup fails, or never answers.
pub async fn look_up(checks: &Checks, name: &str) -> Dbl {
    let mut names = vec![name];
    if let Some(registered) = registered_domain(name).filter(|registered| *registered != name) {
        names.push(registered);
    }
    // A name too long to look up under the zone is left to its registered
    // domain: a listed domain lists every name under it too.
    let queries: Vec<(&str, String)> = names
        .into_iter()
        .map(|name| (name, format!("{name}.{}", checks.dbl_zone)))
        .filter(|(_, query)| query.len() <= LONGEST_NAME)
        .collect();
    if queries.is_empty() {
        return Dbl::Failed("the name is too long to look up".into());
    }
    let mut answers: FuturesUnordered<_> = queries
        .iter()
        .map(|(name, query)| async move { (*name, checks.dns.a(query).await) })
        .collect();
    let mut found = Found {
        listed: Vec::new(),
        unanswered: queries.iter().map(|(name, _)| *name).collect(),
        failed: None,
    };
    let in_time = tokio::time::timeout(TIMEOUT, async {
        while let Some((name, answer)) = answers.next().await {
            found.add(name, answer);
        }
    })
    .await;
    if in_time.is_err() {
        found.failed = Some(format!(
            "the lookup took longer than {} seconds",
            TIMEOUT.as_secs()
        ));
    }
    found.outcome()
}

/// What the lookups have found so far.
struct Found<'a> {
    listed: Vec<Listed>,
    /// The names with no answer yet, or none that can be read whole.
    unanswered: Vec<&'a str>,
    /// Why, if a lookup failed.
    failed: Option<String>,
}

impl Found<'_> {
    /// Adds one name's answer.
    fn add(&mut self, name: &str, answer: Result<Vec<Ipv4Addr>, DnsFailed>) {
        let addresses = match answer {
            Ok(addresses) => addresses,
            Err(error) => {
                self.failed = Some(error.to_string());
                return;
            }
        };
        let mut whole = true;
        for address in addresses {
            match Listing::from_answer(address) {
                Some(listing) => self.listed.push(Listed {
                    name: name.to_owned(),
                    listing,
                }),
                // Its own words, never the name: that holds the key.
                None => {
                    self.failed = Some(format!("the blocklist answered {address}"));
                    whole = false;
                }
            }
        }
        if whole {
            self.unanswered.retain(|unanswered| *unanswered != name);
        }
    }

    /// The outcome once every answer is in, or the time is up.
    fn outcome(self) -> Dbl {
        let unanswered = self
            .unanswered
            .into_iter()
            .find(|name| self.listed.iter().all(|one| one.name != *name))
            .map(str::to_owned);
        let (abused, refused) = self
            .listed
            .into_iter()
            .partition(|one| one.listing.abused());
        if let Some(refused) = Listings::of(refused, unanswered) {
            return Dbl::Listed(refused);
        }
        match (self.failed, Listings::of(abused, None)) {
            (Some(error), _) => Dbl::Failed(error),
            (None, Some(abused)) => Dbl::Abused(abused),
            (None, None) => Dbl::Clean,
        }
    }
}

/// Notes on the Domain that the blocklist answered: when, whether that lets it
/// become Verified, and whether it is on no list at all. That it once had a
/// clean answer is kept. A failed lookup is no answer.
pub(super) async fn answered(
    conn: &mut PgConnection,
    domain_id: Uuid,
    dbl: &Dbl,
) -> sqlx::Result<()> {
    // By the clock, as a Review is raised, since the two are compared.
    sqlx::query!(
        "UPDATE domains
         SET dbl_checked_at = now(),
             dbl_clean_at = CASE WHEN $2 THEN coalesce(dbl_clean_at, now()) ELSE dbl_clean_at END,
             dbl_unlisted_at = CASE WHEN $3 THEN clock_timestamp() ELSE dbl_unlisted_at END
         WHERE id = $1",
        domain_id,
        dbl.clean_enough(),
        *dbl == Dbl::Clean
    )
    .execute(&mut *conn)
    .await?;
    if *dbl == Dbl::Clean {
        reviews::every_name_answered(conn, domain_id).await?;
    }
    Ok(())
}

/// Records what a lookup found about a Domain: a review for a listing, and
/// queues a retry for a failure. What it says of the Domain itself is the
/// caller's to note.
pub async fn record(conn: &mut PgConnection, domain_id: Uuid, dbl: &Dbl) -> sqlx::Result<()> {
    match dbl {
        Dbl::Clean => {}
        Dbl::Abused(listings) | Dbl::Listed(listings) => {
            reviews::raise_listing(conn, domain_id, listings).await?;
        }
        Dbl::Failed(_) => {
            jobs::queue(conn, super::job(JOB, domain_id)).await?;
        }
    }
    Ok(())
}

/// The `dbl-lookup` job: looks the Domain up again, and fails, to be
/// retried, until the lookup gets an answer. A listing found now raises a
/// `dbl_listed` review, and the Domain isn't Verified until a person clears it.
pub async fn retry(conn: &mut PgConnection, job: &Job, checks: &Checks) -> Result<(), jobs::Error> {
    let Some((domain_id, name)) = super::domain(conn, job).await? else {
        return Ok(());
    };
    // A Check of the Domain's records looked it up since, and had a clean
    // answer: a listing now is the daily lookup's to find.
    if clean(conn, domain_id).await? {
        return Ok(());
    }
    let dbl = look_up(checks, &name).await;
    if let Dbl::Failed(error) = dbl {
        return Err(error.into());
    }
    answered(conn, domain_id, &dbl).await?;
    record(conn, domain_id, &dbl).await?;
    Ok(())
}

/// What a dead `dbl-lookup` job leaves: a `dbl_unknown` review, since the
/// Domain can't become Verified until a lookup is clean or a person clears it.
pub async fn gave_up(conn: &mut PgConnection, job: &Job, error: &str) -> Result<(), jobs::Error> {
    let domain_id = super::domain_id(job)?;
    if clean(conn, domain_id).await? {
        return Ok(());
    }
    let details = json!({ "why": "the blocklist lookup kept failing", "last_error": error });
    reviews::raise(conn, domain_id, Reason::DblUnknown, details).await?;
    Ok(())
}

/// Whether the Domain has had a clean lookup.
async fn clean(conn: &mut PgConnection, domain_id: Uuid) -> sqlx::Result<bool> {
    let clean = sqlx::query_scalar!(
        r#"SELECT dbl_clean_at IS NOT NULL AS "clean!" FROM domains WHERE id = $1"#,
        domain_id
    )
    .fetch_optional(conn)
    .await?;
    Ok(clean.unwrap_or(false))
}
