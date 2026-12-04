//! The domain checks (docs/build-plan.md, step 6): Spamhaus's domain
//! blocklist, looked up during the sign-up, the registered domain's age,
//! looked up by a job it queues, and the Checks of a Domain's DNS records,
//! which move it through its stages. What they find that a person should
//! look at becomes a Review.
//!
//! DNS and RDAP each sit behind a seam, [`Dns`], [`RecordDns`] and
//! [`Rdap`], so tests and the local stack can answer for them. Becoming
//! Verified gives a Domain its DKIM keys, through `crate::dkim`.

pub mod checker;
pub mod dbl;
pub mod dns;
pub mod rdap;
pub mod records;
pub mod reviews;

use std::sync::Arc;

pub use dns::{Dns, RecordDns};
pub use rdap::Rdap;

use serde_json::json;
use sqlx::PgConnection;
use uuid::Uuid;

use crate::jobs::{self, Job, Kinds, NewJob};

/// What the checks look things up through.
#[derive(Clone)]
pub struct Checks {
    pub dns: Arc<dyn Dns>,
    /// The blocklist's zone, under which a name is looked up, such as
    /// `<key>.dbl.dq.spamhaus.net`.
    pub dbl_zone: Arc<str>,
    pub rdap: Arc<dyn Rdap>,
    /// What a Check of a Domain's records looks up through.
    pub records: Arc<dyn RecordDns>,
    /// Where a Check asks for the records.
    pub nameservers: checker::Nameservers,
    /// What the DKIM jobs publish keys through, and encrypt them with.
    pub dkim: crate::dkim::Dkim,
}

/// The kinds of job the checks queue, added to `kinds`.
pub fn kinds(kinds: Kinds, checks: &Checks) -> Kinds {
    let dbl = checks.clone();
    let rdap = checks.clone();
    let check = checks.clone();
    crate::dkim::kinds(kinds, &checks.dkim)
        .add(checker::JOB, move |conn, job| {
            let checks = check.clone();
            Box::pin(async move { checker::run(conn, job, &checks).await })
        })
        .add(dbl::JOB, move |conn, job| {
            let checks = dbl.clone();
            Box::pin(async move { dbl::retry(conn, job, &checks).await })
        })
        .add(rdap::JOB, move |conn, job| {
            let checks = rdap.clone();
            Box::pin(async move { rdap::look_up_age(conn, job, &checks).await })
        })
        .on_death(dbl::JOB, |conn, job, error| {
            Box::pin(dbl::gave_up(conn, job, error))
        })
        .on_death(rdap::JOB, |conn, job, error| {
            Box::pin(rdap::gave_up(conn, job, error))
        })
        .on_death(checker::JOB, |conn, job, _error| {
            Box::pin(checker::gave_up(conn, job))
        })
}

/// The domain a name was registered as, under its public suffix, such as
/// `example.co.uk` for `mail.example.co.uk`. Nothing for a name that is
/// itself a public suffix, such as `co.uk` or `github.io`.
///
/// The public suffix list is built into the server, and kept current by
/// updating the `psl` crate.
pub fn registered_domain(name: &str) -> Option<&str> {
    psl::domain_str(name)
}

/// The domain a registry holds for a name: its registered domain under the
/// ICANN part of the public suffix list, such as `github.io` for
/// `joel.github.io`. The list's private part names suffixes, such as
/// `github.io`, that are domains in their own registry. Nothing for a name
/// that is itself an ICANN suffix, such as `co.uk`.
pub fn registry_domain(name: &str) -> Option<&str> {
    // The longest rule for the whole name, so wildcard and exception rules,
    // such as `*.kawasaki.jp` and `!city.kawasaki.jp`, see every label.
    let suffix = psl::suffix(name.as_bytes())?;
    if suffix.typ() != Some(psl::Type::Private) {
        return registered_domain(name);
    }
    // A private suffix is a domain in an ICANN suffix's registry: walk down
    // its endings, longest first, to the first ICANN suffix, and the ending
    // one label longer is the registry's domain.
    let private = &name[name.len() - suffix.as_bytes().len()..];
    let mut longer = None;
    for ending in std::iter::successors(Some(private), |ending| {
        ending.split_once('.').map(|(_, rest)| rest)
    }) {
        let icann = psl::suffix(ending.as_bytes()).is_some_and(|suffix| {
            suffix.as_bytes() == ending.as_bytes() && suffix.typ() != Some(psl::Type::Private)
        });
        if icann {
            return longer;
        }
        longer = Some(ending);
    }
    None
}

/// A check job about a Domain, keyed so each Domain has at most one of each
/// kind waiting.
fn job(kind: &'static str, domain_id: Uuid) -> NewJob {
    NewJob::new(kind)
        .payload(json!({ "domain_id": domain_id }))
        .key(format!("{kind}:{domain_id}"))
}

/// The Domain a check job is about, from its payload.
pub(crate) fn domain_id(job: &Job) -> Result<Uuid, jobs::Error> {
    job.payload["domain_id"]
        .as_str()
        .and_then(|id| id.parse().ok())
        .ok_or_else(|| format!("no domain_id in {}", job.payload).into())
}

/// The ID and name of the Domain a check job is about, or nothing if it has
/// been deleted since, leaving nothing to check.
pub(crate) async fn domain(
    conn: &mut PgConnection,
    job: &Job,
) -> Result<Option<(Uuid, String)>, jobs::Error> {
    let domain_id = domain_id(job)?;
    let name = sqlx::query_scalar!("SELECT name FROM domains WHERE id = $1", domain_id)
        .fetch_optional(&mut *conn)
        .await?;
    Ok(name.map(|name| (domain_id, name)))
}
