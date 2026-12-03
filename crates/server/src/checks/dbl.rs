//! Spamhaus's domain blocklist (DBL), through its Data Query Service.
//!
//! A name is looked up as an A record under the zone, and the answer's
//! address says why it is listed (<https://www.spamhaus.org/faq/section/Spamhaus%20DBL>).
//! No such name means it isn't listed. Any other answer, such as the
//! `127.255.255.x` errors, is a failed lookup, never a clean one.

use serde_json::json;
use sqlx::PgConnection;
use std::net::Ipv4Addr;
use std::time::Duration;

use super::reviews::{self, Reason};
use super::{Checks, registered_domain};
use crate::jobs::{self, Job, NewJob};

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

/// Looks up the name and its registered domain, within [`TIMEOUT`].
pub async fn look_up(checks: &Checks, name: &str) -> Dbl {
    match tokio::time::timeout(TIMEOUT, look_up_names(checks, name)).await {
        Ok(dbl) => dbl,
        Err(_) => Dbl::Failed(format!(
            "the lookup took longer than {} seconds",
            TIMEOUT.as_secs()
        )),
    }
}

async fn look_up_names(checks: &Checks, name: &str) -> Dbl {
    let mut names = vec![name];
    if let Some(registered) = registered_domain(name).filter(|registered| *registered != name) {
        names.push(registered);
    }
    let queries: Vec<String> = names
        .iter()
        .map(|name| format!("{name}.{}", checks.dbl_zone))
        .collect();
    let answers =
        futures_util::future::join_all(queries.iter().map(|query| checks.dns.a(query))).await;
    let (mut abused, mut failed) = (None, None);
    for (name, answer) in names.into_iter().zip(answers) {
        let addresses = match answer {
            Ok(addresses) => addresses,
            Err(error) => {
                failed = Some(error.to_string());
                continue;
            }
        };
        for address in addresses {
            match Listing::from_answer(address) {
                Some(listing) if !listing.abused() => {
                    return Dbl::Listed {
                        name: name.to_owned(),
                        listing,
                    };
                }
                Some(listing) => {
                    abused.get_or_insert((name, listing));
                }
                // Its own words, never the name: that holds the key.
                None => failed = Some(format!("the blocklist answered {address}")),
            }
        }
    }
    match (failed, abused) {
        (Some(error), _) => Dbl::Failed(error),
        (None, Some((name, listing))) => Dbl::Abused {
            name: name.to_owned(),
            listing,
        },
        (None, None) => Dbl::Clean,
    }
}

/// Records what a lookup found about a Domain: a review for a listing, and
/// queues a retry for a failure. The Domain's `dbl_clean_at` is the
/// caller's to set, when [`Dbl::clean_enough`].
pub async fn record(conn: &mut PgConnection, domain_id: uuid::Uuid, dbl: &Dbl) -> sqlx::Result<()> {
    match dbl {
        Dbl::Clean => {}
        Dbl::Abused { name, listing } => {
            let details = json!({ "name": name, "listing": listing.as_str() });
            reviews::raise(conn, domain_id, Reason::DblAbused, details).await?;
        }
        Dbl::Listed { name, listing } => {
            let details = json!({ "name": name, "listing": listing.as_str() });
            reviews::raise(conn, domain_id, Reason::DblListed, details).await?;
        }
        Dbl::Failed(_) => {
            jobs::queue(conn, retry_job(domain_id)).await?;
        }
    }
    Ok(())
}

pub fn retry_job(domain_id: uuid::Uuid) -> NewJob {
    NewJob::new(JOB)
        .payload(json!({ "domain_id": domain_id }))
        .key(format!("{JOB}:{domain_id}"))
}

/// The `dbl-lookup` job: looks the Domain up again, and fails, to be
/// retried, until the lookup gets an answer. A listing found now raises a
/// `dbl_listed` review, and the Domain is never Verified.
pub async fn retry(conn: &mut PgConnection, job: &Job, checks: &Checks) -> Result<(), jobs::Error> {
    let domain_id = super::domain_id(job)?;
    let name = sqlx::query_scalar!("SELECT name FROM domains WHERE id = $1", domain_id)
        .fetch_optional(&mut *conn)
        .await?;
    // Deleted since, so there is nothing to check.
    let Some(name) = name else {
        return Ok(());
    };
    let dbl = look_up(checks, &name).await;
    if let Dbl::Failed(error) = dbl {
        return Err(error.into());
    }
    if dbl.clean_enough() {
        sqlx::query!(
            "UPDATE domains SET dbl_clean_at = now() WHERE id = $1",
            domain_id
        )
        .execute(&mut *conn)
        .await?;
    }
    record(conn, domain_id, &dbl).await?;
    Ok(())
}
