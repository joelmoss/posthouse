//! The Check of a Domain's records (docs/build-plan.md, step 6).
//!
//! It finds the domain's nameservers through the resolver, then asks them
//! directly, with no recursion and no cache, so a record added a minute ago
//! is found. Nameservers at loopback, private, link-local or other
//! non-public addresses are never asked. Queries run in parallel, 2 seconds
//! each and 8 seconds for the whole Check; what goes unanswered couldn't be
//! checked.
//!
//! The lookups run first, holding no lock; applying their result then locks
//! the Domain's row. A Check moves the Domain to the highest stage its
//! records earn. After 3 Checks in a row with a clear failure, or 7 days in
//! which none could reach its nameservers, it drops to the highest stage
//! still right, never below Verified (docs/adr/0014).

use futures_util::StreamExt;
use futures_util::future::join_all;
use futures_util::stream::FuturesUnordered;
use serde_json::json;
use sqlx::{Connection, PgConnection, PgPool};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;
use tokio::time::{Instant, timeout, timeout_at};
use uuid::Uuid;

use super::dbl::{self, Dbl};
use super::dns::{Answer, DnsFailed, Kind, Record, RecordDns};
use super::records::{self, Findings, Stage};
use super::reviews::{self, Reason};
use super::{Checks, registered_domain};
use crate::jobs::{self, Job};

/// The job that checks a Domain and queues its own next run.
pub const JOB: &str = "domain-check";

/// How long one query may take.
const QUERY_TIMEOUT: Duration = Duration::from_secs(2);
/// How long a whole Check may take.
pub const CHECK_TIMEOUT: Duration = Duration::from_secs(8);
/// The most nameserver hosts, and addresses, a Check uses.
const MOST_NAMESERVERS: usize = 4;

/// Clear failures in a row that drop a Domain back.
pub const FAILURES_TO_DROP: i32 = 3;
/// Days of Checks that couldn't reach the nameservers that drop it back.
pub const UNREACHABLE_DAYS: i32 = 7;
/// Days after a Domain is added or changes stage in which it is checked
/// hourly, rather than daily.
pub const HOURLY_DAYS: i32 = 7;

/// Where a Check asks.
#[derive(Clone, Debug)]
pub enum Nameservers {
    /// The domain's own nameservers, found through the resolver.
    Own,
    /// This DNS server, for every query, such as the local stack's CoreDNS.
    Pinned(SocketAddr),
}

/// Whether an address is on the public internet. Loopback, private,
/// shared (CGNAT), link-local, documentation, benchmarking, multicast,
/// reserved and unspecified addresses aren't. An IPv6 address is only if
/// it is global unicast (2000::/3) and not documentation, 6to4 or Teredo,
/// which carry an IPv4 address we can't vouch for; or if it maps or NAT64
/// translates to a public IPv4 address.
pub fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => is_public_v4(ip),
        IpAddr::V6(ip) => is_public_v6(ip),
    }
}

fn is_public_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    !(ip.is_unspecified()
        || ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_multicast()
        || ip.is_broadcast()
        || ip.is_documentation()
        || a == 0
        || (a == 100 && (64..128).contains(&b))
        || (a == 192 && b == 0 && c == 0)
        || (a == 198 && (b == 18 || b == 19))
        || a >= 240)
}

fn is_public_v6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_public_v4(v4);
    }
    let segments = ip.segments();
    // NAT64's well-known prefix, 64:ff9b::/96, embeds an IPv4 address.
    if segments[..6] == [0x64, 0xff9b, 0, 0, 0, 0] {
        let [a, b] = segments[6].to_be_bytes();
        let [c, d] = segments[7].to_be_bytes();
        return is_public_v4(Ipv4Addr::new(a, b, c, d));
    }
    let global_unicast = segments[0] & 0xe000 == 0x2000;
    let documentation = segments[0] == 0x2001 && segments[1] == 0x0db8;
    let six_to_four = segments[0] == 0x2002;
    let teredo = segments[0] == 0x2001 && segments[1] == 0;
    global_unicast && !(documentation || six_to_four || teredo)
}

/// The nameservers to ask about the domain and, on a subdomain, its
/// registered domain, or what made that impossible.
enum Servers {
    Found {
        own: Vec<SocketAddr>,
        parent: Option<(String, Vec<SocketAddr>)>,
    },
    Gone,
    Unreachable(&'static str),
}

/// The names from `name` up to its registered domain: `a.b.example.com`,
/// `b.example.com`, `example.com`.
fn levels(name: &str) -> Vec<&str> {
    let top = registered_domain(name).unwrap_or(name);
    let mut levels = vec![name];
    let mut rest = name;
    while rest != top {
        match rest.split_once('.') {
            Some((_, up)) => {
                rest = up;
                levels.push(rest);
            }
            None => break,
        }
    }
    levels
}

/// The public addresses of these nameserver hosts, as many as a Check uses.
async fn addresses(dns: &dyn RecordDns, hosts: &[String]) -> Result<Vec<SocketAddr>, &'static str> {
    let looked_up = join_all(
        hosts
            .iter()
            .take(MOST_NAMESERVERS)
            .map(|host| timeout(QUERY_TIMEOUT, dns.addresses(host))),
    )
    .await;
    let mut found = Vec::new();
    let mut any = false;
    for addresses in looked_up.into_iter().flatten().flatten() {
        any = any || !addresses.is_empty();
        found.extend(addresses.into_iter().filter(|ip| is_public(*ip)));
    }
    // IPv4 first: a server without IPv6 fails those quickly anyway.
    found.sort_by_key(|ip| (ip.is_ipv6(), *ip));
    found.dedup();
    found.truncate(MOST_NAMESERVERS);
    if found.is_empty() {
        return Err(if any {
            "Its nameservers are only at private or other non-public addresses, which we never ask."
        } else {
            "We couldn't find its nameservers' addresses."
        });
    }
    Ok(found
        .into_iter()
        .map(|ip| SocketAddr::new(ip, 53))
        .collect())
}

/// Finds the nameservers of the zone each name is in: the closest name
/// above it, up to its registered domain, that has its own.
async fn servers(dns: &dyn RecordDns, name: &str) -> Servers {
    let levels = levels(name);
    let answers = join_all(
        levels
            .iter()
            .map(|level| timeout(QUERY_TIMEOUT, dns.nameservers(level))),
    )
    .await;
    let answers: Vec<Result<Answer<String>, DnsFailed>> = answers
        .into_iter()
        .map(|answer| answer.unwrap_or(Err(DnsFailed("the lookup took too long"))))
        .collect();
    let registered = levels.len() - 1;
    match &answers[registered] {
        Ok(Answer::NoSuchName) => return Servers::Gone,
        Ok(Answer::Found(_)) => {}
        Ok(Answer::Empty) | Err(_) => {
            return Servers::Unreachable("We couldn't find its nameservers.");
        }
    }
    // The closest zone, unless a closer level failed to answer, which might
    // have been it.
    let mut own_hosts = None;
    for answer in &answers {
        match answer {
            Ok(Answer::Found(hosts)) => {
                own_hosts = Some(hosts.clone());
                break;
            }
            Ok(_) => {}
            Err(_) => return Servers::Unreachable("We couldn't find its nameservers."),
        }
    }
    let own_hosts = own_hosts.expect("the registered domain has nameservers");
    let own = match addresses(dns, &own_hosts).await {
        Ok(own) => own,
        Err(why) => return Servers::Unreachable(why),
    };
    let parent = if registered == 0 {
        None
    } else {
        let Ok(Answer::Found(parent_hosts)) = &answers[registered] else {
            unreachable!("checked above")
        };
        let addresses = if *parent_hosts == own_hosts {
            own.clone()
        } else {
            addresses(dns, parent_hosts).await.unwrap_or_default()
        };
        Some((levels[registered].to_owned(), addresses))
    };
    Servers::Found { own, parent }
}

/// Asks the nameservers in parallel, and takes the first answer.
async fn ask(
    dns: &dyn RecordDns,
    servers: &[SocketAddr],
    name: &str,
    kind: Kind,
) -> Result<Answer<Record>, DnsFailed> {
    let mut asking: FuturesUnordered<_> = servers
        .iter()
        .map(|server| async move {
            timeout(QUERY_TIMEOUT, dns.ask(*server, name, kind))
                .await
                .unwrap_or(Err(DnsFailed("the nameserver took too long")))
        })
        .collect();
    let mut failed = DnsFailed("no nameserver to ask");
    while let Some(answer) = asking.next().await {
        match answer {
            Ok(answer) => return Ok(answer),
            Err(error) => failed = error,
        }
    }
    Err(failed)
}

/// A Domain as a Check needs it.
#[derive(Clone, Debug)]
pub struct Target {
    pub id: Uuid,
    pub name: String,
    pub token: String,
    /// Whether the blocklist is due a lookup: while there has been no clean
    /// one, and once a day after.
    pub dbl_due: bool,
    /// Whether the Domain's DKIM keys are published, so its CNAMEs are
    /// checked.
    pub dkim_keys: bool,
    /// Whether its DKIM CNAMEs are still new: no keys yet, or keys
    /// published less than `DKIM_GRACE_DAYS` ago.
    pub dkim_new: bool,
}

/// What a Check's lookups found.
#[derive(Clone, Debug)]
pub struct Looked {
    pub findings: Findings,
    pub dbl: Option<Dbl>,
}

/// Looks up the Domain's records, and the blocklist if it is due.
pub async fn look(checks: &Checks, target: &Target) -> Looked {
    let deadline = Instant::now() + CHECK_TIMEOUT;
    let records = timeout_at(deadline, findings(checks, target));
    let dbl = async {
        if target.dbl_due {
            Some(dbl::look_up(checks, &target.name).await)
        } else {
            None
        }
    };
    let (findings, dbl) = tokio::join!(records, dbl);
    let mut findings = findings
        .unwrap_or_else(|_| Findings::unreachable("Its nameservers didn't answer in time."));
    findings.dkim_new = target.dkim_new;
    // So "couldn't check" means just that once the keys are published.
    findings.dkim_checked = target.dkim_keys;
    Looked { findings, dbl }
}

async fn findings(checks: &Checks, target: &Target) -> Findings {
    let dns = &*checks.records;
    let name = &target.name;
    let (own, parent) = match &checks.nameservers {
        Nameservers::Pinned(server) => {
            let parent = registered_domain(name)
                .filter(|registered| registered != name)
                .map(|registered| (registered.to_owned(), vec![*server]));
            (vec![*server], parent)
        }
        Nameservers::Own => match servers(dns, name).await {
            Servers::Found { own, parent } => (own, parent),
            Servers::Gone => return Findings::gone(),
            Servers::Unreachable(why) => return Findings::unreachable(why),
        },
    };
    let ownership_name = records::ownership_name(name);
    let dmarc_name = format!("_dmarc.{name}");
    let parent_dmarc = parent
        .as_ref()
        .map(|(parent, _)| format!("_dmarc.{parent}"));
    let dkim_names = crate::dkim::SELECTORS.map(|selector| crate::dkim::cname(selector, name));
    let dkim = async {
        if target.dkim_keys {
            let [ph1, ph2] = &dkim_names;
            let (ph1, ph2) = tokio::join!(
                ask(dns, &own, ph1, Kind::Cname),
                ask(dns, &own, ph2, Kind::Cname)
            );
            Some([ph1, ph2])
        } else {
            None
        }
    };
    let (ownership, txt, dmarc, parent_answer, mx, dkim) = tokio::join!(
        ask(dns, &own, &ownership_name, Kind::Txt),
        ask(dns, &own, name, Kind::Txt),
        ask(dns, &own, &dmarc_name, Kind::Txt),
        async {
            match (&parent, &parent_dmarc) {
                (Some((_, servers)), Some(dmarc)) => {
                    Some(ask(dns, servers, dmarc, Kind::Txt).await)
                }
                _ => None,
            }
        },
        ask(dns, &own, name, Kind::Mx),
        dkim,
    );
    let answered = [&ownership, &txt, &dmarc, &mx]
        .iter()
        .any(|answer| answer.is_ok());
    if !answered {
        return Findings::unreachable("Its nameservers didn't answer.");
    }
    let unknown = |_| records::Finding::unknown();
    let spf = match &txt {
        Ok(answer) => records::spf(dns, answer).await,
        Err(_) => records::Finding::unknown(),
    };
    let parent_name = parent.as_ref().map(|(parent, _)| parent.as_str());
    let dmarc = match &dmarc {
        Ok(own) => records::dmarc(own, parent_name.zip(parent_answer.as_ref())),
        Err(error) => unknown(error),
    };
    // Unchecked until the keys are published, though the CNAMEs' targets
    // are known before: a Domain can't be Sending-ready without its keys.
    let dkim = match dkim {
        None => [records::Finding::unknown(), records::Finding::unknown()],
        Some(answers) => {
            let mut selectors = crate::dkim::SELECTORS.into_iter();
            answers.map(|answer| {
                let selector = selectors.next().expect("a selector for each answer");
                answer.as_ref().map_or_else(
                    |_| records::Finding::unknown(),
                    |answer| records::dkim(answer, &crate::dkim::target(selector, target.id)),
                )
            })
        }
    };
    Findings {
        unreachable: None,
        gone: false,
        ownership: ownership
            .as_ref()
            .map_or_else(unknown, |answer| records::ownership(answer, &target.token)),
        spf,
        dkim,
        dkim_checked: target.dkim_keys,
        dmarc,
        mx: mx.as_ref().map_or_else(unknown, records::mx),
        dkim_new: target.dkim_new,
    }
}

/// Who started a Check.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum By {
    /// The `domain-check` job: the only Checks that can drop a Domain.
    Background,
    /// The records page: loading it, "Check now", or its script.
    Website,
}

/// What applying a Check did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Applied {
    /// The Domain is at this stage, having moved from `from` if it changed.
    At { stage: Stage, from: Option<Stage> },
    /// Another Workspace proved the name first.
    Taken,
    /// The Domain is gone, or a newer result was kept already.
    Nothing,
}

/// Seconds since 1970 by the database's clock: when a Check began.
pub async fn database_now(conn: &mut PgConnection) -> sqlx::Result<f64> {
    sqlx::query_scalar!(r#"SELECT extract(epoch FROM clock_timestamp())::float8 AS "now!""#)
        .fetch_one(conn)
        .await
}

/// Applies what a Check begun at `began` found, on the caller's transaction,
/// which names who is acting. Locks the Domain's row. `checked_at` keeps
/// when the Check began, so a result from a Check that began earlier than
/// the one kept is discarded.
pub async fn apply(
    conn: &mut PgConnection,
    domain_id: Uuid,
    began: f64,
    by: By,
    looked: &Looked,
) -> Result<Applied, sqlx::Error> {
    let Some(domain) = sqlx::query!(
        r#"SELECT name, stage, failures_in_a_row, dbl_clean_at IS NOT NULL AS "dbl_clean!",
                  coalesce(checked_at > to_timestamp($2), false) AS "newer!",
                  coalesce(unreachable_since <= now() - make_interval(days => $3), false)
                      AS "unreachable_long!"
           FROM domains WHERE id = $1 FOR UPDATE"#,
        domain_id,
        began,
        UNREACHABLE_DAYS
    )
    .fetch_optional(&mut *conn)
    .await?
    else {
        return Ok(Applied::Nothing);
    };
    if domain.newer {
        return Ok(Applied::Nothing);
    }
    let current = Stage::parse(&domain.stage)
        .ok_or_else(|| sqlx::Error::Protocol(format!("unknown Domain stage {}", domain.stage)))?;
    let dbl_clean = record_dbl(conn, domain_id, &domain.name, domain.dbl_clean, looked).await?;

    let findings = &looked.findings;
    let reached = findings.reached(current, dbl_clean);
    let mut failures = domain.failures_in_a_row;
    // Whether the 7 days of "couldn't check" start or go on, end, or, for
    // a website Check, stay as they are.
    let mut unreachable = Some(false);
    let stage = if reached >= current {
        failures = 0;
        reached
    } else if by == By::Website {
        // Only background Checks drop a Domain: a page open for a minute
        // re-checks it several times, and a DNS change in flight would
        // otherwise count as three failures.
        if findings.unreachable.is_some() {
            unreachable = None;
        }
        current
    } else if findings.clearly_short(reached, current) {
        failures += 1;
        if failures >= FAILURES_TO_DROP {
            failures = 0;
            reached.max(Stage::Verified)
        } else {
            current
        }
    } else if findings.unreachable.is_none() {
        // The nameservers answered, but a lookup beyond them, such as a
        // domain an SPF record includes, didn't. That is neither a clear
        // failure nor an outage.
        current
    } else if domain.unreachable_long {
        reached.max(Stage::Verified)
    } else {
        unreachable = Some(true);
        current
    };

    if stage != current {
        // A savepoint, so losing the name to another Workspace leaves the
        // transaction usable.
        let mut savepoint = conn.begin().await?;
        let moved = sqlx::query!(
            "UPDATE domains SET stage = $2, stage_changed_at = now(),
                 dropped_from = CASE WHEN $4 THEN $3 END,
                 dropped_at = CASE WHEN $4 THEN now() END
             WHERE id = $1",
            domain_id,
            stage.as_str(),
            current.as_str(),
            stage < current
        )
        .execute(&mut *savepoint)
        .await;
        match moved {
            Ok(_) => savepoint.commit().await?,
            Err(sqlx::Error::Database(error)) if error.is_unique_violation() => {
                savepoint.rollback().await?;
                return Ok(Applied::Taken);
            }
            Err(error) => return Err(error),
        }
        if current == Stage::Unverified {
            // Becoming Verified gives the Domain its DKIM keys. Queued with
            // the Domain locked, against `jobs::queue`'s advice: a
            // `dkim-publish` job, which locks the Domain too, only runs for
            // a Domain already Verified, so none is running for this one.
            jobs::queue(conn, crate::dkim::publish_job(domain_id)).await?;
        }
        if stage < current {
            tracing::warn!(
                %domain_id,
                domain = domain.name,
                from_stage = current.as_str(),
                to_stage = stage.as_str(),
                "a domain dropped back a stage"
            );
        } else {
            tracing::info!(
                %domain_id,
                domain = domain.name,
                from_stage = current.as_str(),
                to_stage = stage.as_str(),
                "a domain moved up a stage"
            );
        }
    }
    if stage >= Stage::Verified {
        // Every Check of a Verified Domain makes sure it has its Required
        // addresses, postmaster@ and abuse@, so mail to them is taken
        // (docs/adr/0021). Not only on becoming Verified: a Workspace may
        // have had no Mailbox for them then. Once made, this changes
        // nothing.
        sqlx::query!("SELECT create_required_addresses($1)", domain_id)
            .execute(&mut *conn)
            .await?;
    }
    let last_check =
        serde_json::to_value(findings).map_err(|error| sqlx::Error::Encode(error.into()))?;
    sqlx::query!(
        "UPDATE domains SET last_check = $2, checked_at = to_timestamp($5), failures_in_a_row = $3,
             unreachable_since = CASE
                 WHEN $4::bool IS NULL THEN unreachable_since
                 WHEN $4 THEN coalesce(unreachable_since, now())
             END
         WHERE id = $1",
        domain_id,
        last_check,
        failures,
        unreachable,
        began
    )
    .execute(&mut *conn)
    .await?;
    Ok(Applied::At {
        stage,
        from: (stage != current).then_some(current),
    })
}

/// Records a blocklist lookup the Check made, and returns whether the
/// Domain has had a clean one. While it hasn't, a clean answer sets
/// `dbl_clean_at`, and a listing raises a Review. After, a listing is only
/// logged, in M1.
async fn record_dbl(
    conn: &mut PgConnection,
    domain_id: Uuid,
    name: &str,
    was_clean: bool,
    looked: &Looked,
) -> sqlx::Result<bool> {
    let Some(dbl) = &looked.dbl else {
        return Ok(was_clean);
    };
    if matches!(dbl, Dbl::Failed(_)) {
        return Ok(was_clean);
    }
    let clean = was_clean || dbl.clean_enough();
    sqlx::query!(
        "UPDATE domains SET dbl_checked_at = now(),
             dbl_clean_at = CASE WHEN $2 THEN coalesce(dbl_clean_at, now()) END
         WHERE id = $1",
        domain_id,
        clean
    )
    .execute(&mut *conn)
    .await?;
    match (was_clean, dbl) {
        (
            true,
            Dbl::Listed {
                name: listed,
                listing,
            }
            | Dbl::Abused {
                name: listed,
                listing,
            },
        ) => {
            tracing::warn!(
                %domain_id,
                domain = name,
                listed,
                listing = listing.as_str(),
                "a domain is on Spamhaus's blocklist"
            );
        }
        (false, Dbl::Abused { name, listing }) => {
            let details = json!({ "name": name, "listing": listing.as_str() });
            reviews::raise(conn, domain_id, Reason::DblAbused, details).await?;
        }
        (false, Dbl::Listed { name, listing }) => {
            let details = json!({ "name": name, "listing": listing.as_str() });
            reviews::raise(conn, domain_id, Reason::DblListed, details).await?;
        }
        _ => {}
    }
    Ok(clean)
}

/// Why a Domain isn't checked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Unchecked {
    /// Another Workspace has proved the name.
    Taken,
    /// The blocklist lists it, so it is never Verified.
    Listed(String),
}

/// The Domain as a Check needs it, or why it isn't checked, or nothing if
/// it is gone.
pub async fn target(
    conn: &mut PgConnection,
    domain_id: Uuid,
) -> sqlx::Result<Option<Result<Target, Unchecked>>> {
    let Some(domain) = sqlx::query!(
        r#"SELECT d.name, d.ownership_token,
                  -- Nothing when it has no keys.
                  (SELECT min(k.created_at) > now() - make_interval(days => $2)
                   FROM dkim_keys k WHERE k.domain_id = d.id HAVING count(*) > 0) AS dkim_keys_new,
                  d.dbl_clean_at IS NULL
                      OR d.dbl_checked_at IS NULL
                      OR d.dbl_checked_at <= now() - interval '1 day' AS "dbl_due!",
                  d.stage = 'unverified' AND EXISTS (
                      SELECT 1 FROM domains o
                      WHERE o.name = d.name AND o.id <> d.id AND o.stage <> 'unverified'
                  ) AS "taken!",
                  (SELECT r.details ->> 'name' FROM domain_reviews r
                   WHERE r.domain_id = d.id AND r.reason = 'dbl_listed'
                   ORDER BY r.raised_at LIMIT 1) AS listed
           FROM domains d WHERE d.id = $1"#,
        domain_id,
        records::DKIM_GRACE_DAYS
    )
    .fetch_optional(conn)
    .await?
    else {
        return Ok(None);
    };
    if domain.taken {
        return Ok(Some(Err(Unchecked::Taken)));
    }
    if let Some(listed) = domain.listed {
        return Ok(Some(Err(Unchecked::Listed(listed))));
    }
    Ok(Some(Ok(Target {
        id: domain_id,
        name: domain.name,
        token: domain.ownership_token,
        dbl_due: domain.dbl_due,
        dkim_keys: domain.dkim_keys_new.is_some(),
        dkim_new: domain.dkim_keys_new.unwrap_or(true),
    })))
}

/// The Domain's next `domain-check` job.
fn next_check(domain_id: Uuid, after: Duration) -> jobs::NewJob {
    super::job(JOB, domain_id).after(after)
}

/// How long until the Domain's next background Check: an hour for 7 days
/// after it was added or last changed stage, then a day.
async fn wait(conn: &mut PgConnection, domain_id: Uuid) -> sqlx::Result<Duration> {
    let recent = sqlx::query_scalar!(
        r#"SELECT stage_changed_at > now() - make_interval(days => $2) AS "recent!"
           FROM domains WHERE id = $1"#,
        domain_id,
        HOURLY_DAYS
    )
    .fetch_optional(conn)
    .await?;
    Ok(match recent {
        Some(false) => Duration::from_secs(24 * 60 * 60),
        _ => Duration::from_secs(60 * 60),
    })
}

/// The `domain-check` job: checks the Domain, and queues its next Check,
/// unless the Domain is gone, its name is another Workspace's, or the
/// blocklist lists it.
pub async fn run(conn: &mut PgConnection, job: &Job, checks: &Checks) -> Result<(), jobs::Error> {
    let domain_id = super::domain_id(job)?;
    let Some(Ok(target)) = target(conn, domain_id).await? else {
        return Ok(());
    };
    let began = database_now(conn).await?;
    let looked = look(checks, &target).await;
    match apply(conn, domain_id, began, By::Background, &looked).await? {
        Applied::Taken => return Ok(()),
        Applied::At { .. } | Applied::Nothing => {}
    }
    let wait = wait(conn, domain_id).await?;
    jobs::queue(conn, next_check(domain_id, wait)).await?;
    Ok(())
}

/// What a dead `domain-check` job leaves: a fresh one a day later, so a
/// run of failures, such as the database being down, doesn't end the
/// Domain's background Checks for good.
pub async fn gave_up(conn: &mut PgConnection, job: &Job) -> Result<(), jobs::Error> {
    let domain_id = super::domain_id(job)?;
    jobs::queue(
        conn,
        next_check(domain_id, Duration::from_secs(24 * 60 * 60)),
    )
    .await?;
    Ok(())
}

/// Queues the Domain's first background Check, an hour after sign-up: the
/// records page checks it before then.
pub fn first(domain_id: Uuid) -> jobs::NewJob {
    next_check(domain_id, Duration::from_secs(60 * 60))
}

/// Queues the Domain's background Check to run now, or brings its waiting
/// one forward.
pub fn now(domain_id: Uuid) -> jobs::NewJob {
    next_check(domain_id, Duration::ZERO)
}

/// After a Check from the website, makes sure the Domain's next background
/// Check is queued, and within the hour if the stage just changed. Run it
/// after the Check's transaction commits, outside any other, since it waits
/// for a running `domain-check` job, which locks the Domain.
pub async fn keep_checking(db: &PgPool, domain_id: Uuid, stage_changed: bool) -> sqlx::Result<()> {
    let mut conn = db.acquire().await?;
    let job = first(domain_id);
    if stage_changed {
        jobs::queue_or_bring_forward(&mut conn, job).await?;
    } else {
        jobs::queue(&mut conn, job).await?;
    }
    Ok(())
}
