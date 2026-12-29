//! Spamhaus's domain blocklist (DBL), through its Data Query Service.
//!
//! A name is looked up as an A record under the zone, and the answer's
//! address says why it is listed (<https://www.spamhaus.org/faq/section/Spamhaus%20DBL>).
//! No such name means it isn't listed. Any other answer, such as the
//! `127.255.255.x` errors, is a failed lookup, never a clean one.

use futures_util::StreamExt;
use futures_util::stream::FuturesUnordered;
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
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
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

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Spam => "spam",
            Self::Phishing => "phishing",
            Self::Malware => "malware",
            Self::Botnet => "botnet",
            Self::AbusedSpam => "abused_spam",
            Self::AbusedRedirector => "abused_redirector",
            Self::AbusedPhishing => "abused_phishing",
            Self::AbusedMalware => "abused_malware",
            Self::AbusedBotnet => "abused_botnet",
        }
    }
}

/// What the blocklist says about a Domain's name and its registered domain.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Dbl {
    /// Neither is listed.
    Clean,
    /// One is listed as an abused legitimate domain, and neither as worse.
    Abused { name: String, listing: Listing },
    /// One is listed as spam, phishing, malware or botnet.
    Listed { name: String, listing: Listing },
    /// The lookup failed, and nothing listed was found.
    Failed(String),
}

impl Dbl {
    /// Whether the Domain may become Verified on this answer.
    pub fn clean_enough(&self) -> bool {
        matches!(self, Self::Clean | Self::Abused { .. })
    }
}

/// The longest name DNS can look up, in characters.
const LONGEST_NAME: usize = 253;

/// Looks up the name and its registered domain, within [`TIMEOUT`]. A
/// listing is acted on as soon as it is found, even if the other lookup
/// never answers.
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
    let mut found = Found::default();
    let listed = tokio::time::timeout(TIMEOUT, async {
        while let Some((name, answer)) = answers.next().await {
            if let Some(listed) = found.add(name, answer) {
                return Some(listed);
            }
        }
        None
    })
    .await;
    match listed {
        Ok(Some(listed)) => listed,
        Ok(None) => found.outcome(),
        Err(_) => Dbl::Failed(format!(
            "the lookup took longer than {} seconds",
            TIMEOUT.as_secs()
        )),
    }
}

/// What the lookups have found so far, short of a listing that refuses.
#[derive(Default)]
struct Found<'a> {
    abused: Option<(&'a str, Listing)>,
    failed: Option<String>,
}

impl<'a> Found<'a> {
    /// Adds one name's answer. Returns the outcome when it is a listing
    /// that refuses, which no other answer can change.
    fn add(&mut self, name: &'a str, answer: Result<Vec<Ipv4Addr>, DnsFailed>) -> Option<Dbl> {
        let addresses = match answer {
            Ok(addresses) => addresses,
            Err(error) => {
                self.failed = Some(error.to_string());
                return None;
            }
        };
        for address in addresses {
            match Listing::from_answer(address) {
                Some(listing) if !listing.abused() => {
                    return Some(Dbl::Listed {
                        name: name.to_owned(),
                        listing,
                    });
                }
                Some(listing) => {
                    self.abused.get_or_insert((name, listing));
                }
                // Its own words, never the name: that holds the key.
                None => self.failed = Some(format!("the blocklist answered {address}")),
            }
        }
        None
    }

    /// The outcome once every answer is in.
    fn outcome(self) -> Dbl {
        match (self.failed, self.abused) {
            (Some(error), _) => Dbl::Failed(error),
            (None, Some((name, listing))) => Dbl::Abused {
                name: name.to_owned(),
                listing,
            },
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
    .execute(conn)
    .await?;
    Ok(())
}

/// Records what a lookup found about a Domain: a review for a listing, and
/// queues a retry for a failure. What it says of the Domain itself is the
/// caller's to note.
pub async fn record(conn: &mut PgConnection, domain_id: Uuid, dbl: &Dbl) -> sqlx::Result<()> {
    match dbl {
        Dbl::Clean => {}
        Dbl::Abused { name, listing } | Dbl::Listed { name, listing } => {
            reviews::raise_listing(conn, domain_id, name, *listing).await?;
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
