//! The domain checks at sign-up (docs/build-plan.md, step 6): Spamhaus's
//! domain blocklist, looked up during the sign-up, and the registered
//! domain's age, looked up by a job it queues. What they find that a person
//! should look at becomes a Review.
//!
//! DNS and RDAP each sit behind a seam, [`Dns`] and [`Rdap`], so tests and
//! the local stack can answer for them.

pub mod dbl;
pub mod dns;
pub mod rdap;
pub mod reviews;

use std::sync::Arc;

pub use dns::Dns;
pub use rdap::Rdap;

use crate::jobs::Kinds;

/// What the checks look things up through.
#[derive(Clone)]
pub struct Checks {
    pub dns: Arc<dyn Dns>,
    /// The blocklist's zone, under which a name is looked up, such as
    /// `<key>.dbl.dq.spamhaus.net`.
    pub dbl_zone: Arc<str>,
    pub rdap: Arc<dyn Rdap>,
}

/// The kinds of job the checks queue, added to `kinds`.
pub fn kinds(kinds: Kinds, checks: &Checks) -> Kinds {
    let dbl = checks.clone();
    let rdap = checks.clone();
    kinds
        .add(dbl::JOB, move |conn, job| {
            let checks = dbl.clone();
            Box::pin(async move { dbl::retry(conn, job, &checks).await })
        })
        .add(rdap::JOB, move |conn, job| {
            let checks = rdap.clone();
            Box::pin(async move { rdap::look_up_age(conn, job, &checks).await })
        })
        .on_death(rdap::JOB, |conn, job, error| {
            Box::pin(rdap::gave_up(conn, job, error))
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

/// The Domain a check job is about, from its payload.
fn domain_id(job: &crate::jobs::Job) -> Result<uuid::Uuid, crate::jobs::Error> {
    job.payload["domain_id"]
        .as_str()
        .and_then(|id| id.parse().ok())
        .ok_or_else(|| format!("no domain_id in {}", job.payload).into())
}
