//! The records a Domain needs, and what a Check makes of what it finds:
//! each record right, missing, wrong or unchecked, and the stage that earns
//! (docs/build-plan.md, step 6).

use futures_util::future::{BoxFuture, join_all};
use serde::{Deserialize, Serialize};

use super::dns::{Answer, DnsFailed, Record, RecordDns};

/// A Domain's stage, in order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Stage {
    Unverified,
    Verified,
    SendingReady,
    Receiving,
}

impl Stage {
    /// As stored.
    pub fn parse(stored: &str) -> Option<Self> {
        match stored {
            "unverified" => Some(Self::Unverified),
            "verified" => Some(Self::Verified),
            "sending_ready" => Some(Self::SendingReady),
            "receiving" => Some(Self::Receiving),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unverified => "unverified",
            Self::Verified => "verified",
            Self::SendingReady => "sending_ready",
            Self::Receiving => "receiving",
        }
    }

    /// As the glossary names it.
    pub fn name(self) -> &'static str {
        match self {
            Self::Unverified => "Unverified",
            Self::Verified => "Verified",
            Self::SendingReady => "Sending-ready",
            Self::Receiving => "Receiving",
        }
    }
}

/// The host every Domain's SPF record includes.
pub const SPF_INCLUDE: &str = "_spf.posthousemail.net";
/// The SPF record for a domain that has none.
pub const SPF_RECORD: &str = "v=spf1 include:_spf.posthousemail.net ~all";
/// SPF's limit on the DNS lookups a record may need (RFC 7208, 4.6.4).
pub const SPF_LOOKUP_LIMIT: usize = 10;
/// The DMARC record for a domain that has none: reports wait until later.
pub const DMARC_RECORD: &str = "v=DMARC1; p=none";
/// Our MX records, in order of preference.
pub const MX_HOSTS: [(u16, &str); 2] =
    [(10, "mx1.posthousemail.net"), (20, "mx2.posthousemail.net")];
/// What an Ownership record's value starts with.
pub const OWNERSHIP_PREFIX: &str = "posthouse-verification=";

/// The name of a Domain's Ownership record.
pub fn ownership_name(domain: &str) -> String {
    format!("_posthouse.{domain}")
}

/// The value of a Domain's Ownership record.
pub fn ownership_value(token: &str) -> String {
    format!("{OWNERSHIP_PREFIX}{token}")
}

/// What a Check made of one record.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    /// Found, and right.
    Right,
    /// Not found.
    Missing,
    /// Found, but wrong.
    Wrong,
    /// Couldn't be checked: no nameserver answered in time.
    Unknown,
}

/// One record's result.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Finding {
    pub status: Status,
    /// The values found, when they matter to what is wrong.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub found: Vec<String>,
    /// What is wrong, for the person fixing it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub problem: Option<String>,
    /// The value to use in place of ours, such as a domain's own SPF record
    /// with our include added.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suggested: Option<String>,
    /// The parent domain whose record counts, for DMARC on a subdomain.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inherited_from: Option<String>,
}

impl Finding {
    fn new(status: Status) -> Self {
        Self {
            status,
            found: Vec::new(),
            problem: None,
            suggested: None,
            inherited_from: None,
        }
    }

    pub fn right() -> Self {
        Self::new(Status::Right)
    }

    pub fn missing() -> Self {
        Self::new(Status::Missing)
    }

    pub fn unknown() -> Self {
        Self::new(Status::Unknown)
    }

    fn wrong(found: Vec<String>, problem: impl Into<String>) -> Self {
        Self {
            found,
            problem: Some(problem.into()),
            ..Self::new(Status::Wrong)
        }
    }

    fn suggesting(mut self, value: impl Into<String>) -> Self {
        self.suggested = Some(value.into());
        self
    }

    /// Whether it is missing or wrong: a clear failure, unlike one that
    /// couldn't be checked.
    pub fn failed(&self) -> bool {
        matches!(self.status, Status::Missing | Status::Wrong)
    }
}

/// What a Check found, kept as JSON on the Domain.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Findings {
    /// Why nothing could be checked, such as no nameserver answering.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unreachable: Option<String>,
    /// The domain no longer exists.
    #[serde(default)]
    pub gone: bool,
    pub ownership: Finding,
    pub spf: Finding,
    /// The CNAMEs for `ph1` and `ph2`. Unchecked until the Domain's keys
    /// are published. A result kept before DKIM was checked has none.
    #[serde(default = "unchecked_dkim")]
    pub dkim: [Finding; 2],
    /// Whether the Check asked for the DKIM CNAMEs: it does once the keys
    /// are published. A result from before then says nothing of them.
    #[serde(default)]
    pub dkim_checked: bool,
    pub dmarc: Finding,
    pub mx: Finding,
    /// Whether the DKIM CNAMEs are still new, so missing or wrong is not
    /// yet a clear failure: from before the keys were published until
    /// [`DKIM_GRACE_DAYS`] after. Not kept.
    #[serde(skip)]
    pub dkim_new: bool,
}

fn unchecked_dkim() -> [Finding; 2] {
    [Finding::unknown(), Finding::unknown()]
}

/// Days after a Domain's DKIM keys are published in which a missing or
/// wrong CNAME doesn't count towards dropping it back. Domains already past
/// Sending-ready when DKIM joined it had none to add, so they get time to.
pub const DKIM_GRACE_DAYS: i32 = 14;

impl Findings {
    /// Nothing checked, for this reason.
    pub fn unreachable(why: impl Into<String>) -> Self {
        Self {
            unreachable: Some(why.into()),
            gone: false,
            ownership: Finding::unknown(),
            spf: Finding::unknown(),
            dkim: unchecked_dkim(),
            dkim_checked: false,
            dmarc: Finding::unknown(),
            mx: Finding::unknown(),
            dkim_new: false,
        }
    }

    /// The domain doesn't exist, so every record is missing.
    pub fn gone() -> Self {
        Self {
            unreachable: None,
            gone: true,
            ownership: Finding::missing(),
            spf: Finding::missing(),
            dkim: [Finding::missing(), Finding::missing()],
            dkim_checked: false,
            dmarc: Finding::missing(),
            mx: Finding::missing(),
            dkim_new: false,
        }
    }

    /// The records each stage needs beyond the one before it. Ownership is
    /// needed only to become Verified (docs/adr/0014).
    fn needs(&self, stage: Stage) -> Vec<&Finding> {
        match stage {
            Stage::Unverified => Vec::new(),
            Stage::Verified => vec![&self.ownership],
            Stage::SendingReady => vec![&self.spf, &self.dkim[0], &self.dkim[1], &self.dmarc],
            Stage::Receiving => vec![&self.mx],
        }
    }

    /// The records of a stage whose failure counts as a clear one: all it
    /// needs, but DKIM's while they are new.
    fn needs_clearly(&self, stage: Stage) -> Vec<&Finding> {
        match stage {
            Stage::SendingReady if self.dkim_new => vec![&self.spf, &self.dmarc],
            _ => self.needs(stage),
        }
    }

    /// The highest stage these records earn a Domain now at `current`:
    /// every record of that stage and each before it right, and Verified
    /// also needing a clean blocklist lookup. A Domain already Verified
    /// keeps it, and one already Sending-ready keeps that while its DKIM
    /// CNAMEs are new.
    pub fn reached(&self, current: Stage, dbl_clean: bool) -> Stage {
        let verified = current >= Stage::Verified
            || (dbl_clean
                && self
                    .needs(Stage::Verified)
                    .iter()
                    .all(|f| f.status == Status::Right));
        if !verified {
            return Stage::Unverified;
        }
        let mut reached = Stage::Verified;
        for stage in [Stage::SendingReady, Stage::Receiving] {
            // New DKIM CNAMEs keep a Domain at a stage it already holds,
            // but never lift one to it.
            let needs = if stage <= current {
                self.needs_clearly(stage)
            } else {
                self.needs(stage)
            };
            if !needs.iter().all(|f| f.status == Status::Right) {
                break;
            }
            reached = stage;
        }
        reached
    }

    /// Whether a Domain at `current` that only reached `reached` falls short
    /// clearly: a record it needs is missing or wrong, or the domain is
    /// gone. Otherwise it fell short only for records that couldn't be
    /// checked.
    pub fn clearly_short(&self, reached: Stage, current: Stage) -> bool {
        self.gone
            || [Stage::Verified, Stage::SendingReady, Stage::Receiving]
                .into_iter()
                .filter(|stage| *stage > reached && *stage <= current)
                .any(|stage| self.needs_clearly(stage).iter().any(|f| f.failed()))
    }
}

/// The Ownership record, from the TXT records at its name.
pub fn ownership(answer: &Answer<Record>, token: &str) -> Finding {
    let expected = ownership_value(token);
    let values = txt_values(answer);
    if values.iter().any(|value| value.trim() == expected) {
        return Finding::right();
    }
    let ours: Vec<String> = values
        .into_iter()
        .filter(|value| value.trim().starts_with(OWNERSHIP_PREFIX))
        .collect();
    if ours.is_empty() {
        return Finding::missing();
    }
    Finding::wrong(
        ours,
        "That isn't this domain's code. Copy the whole value again: each domain has its own.",
    )
}

fn txt_values(answer: &Answer<Record>) -> Vec<String> {
    answer
        .records()
        .iter()
        .filter_map(|record| match record {
            // Postgres can't keep a NUL in the JSON of the latest result.
            Record::Txt(value) => Some(value.replace('\0', "")),
            Record::Mx { .. } | Record::Cname(_) => None,
        })
        .collect()
}

/// Whether a TXT value is an SPF record.
fn is_spf(value: &str) -> bool {
    let value = value.trim().to_ascii_lowercase();
    value == "v=spf1" || value.starts_with("v=spf1 ")
}

/// The SPF records among TXT values.
fn spf_records(values: &[String]) -> Vec<String> {
    values
        .iter()
        .filter(|value| is_spf(value))
        .map(|value| value.trim().to_owned())
        .collect()
}

/// A term's name and its target, such as `include` and `example.com`,
/// without its qualifier.
fn term(term: &str) -> (String, Option<&str>) {
    let term = term.trim_start_matches(['+', '-', '~', '?']);
    let split = term.find([':', '=', '/']);
    let (name, rest) = match split {
        Some(at) => (&term[..at], Some(&term[at..])),
        None => (term, None),
    };
    let target = rest
        .filter(|rest| rest.starts_with(':') || rest.starts_with('='))
        .map(|rest| rest[1..].split('/').next().unwrap_or_default())
        .filter(|target| !target.is_empty());
    (name.to_ascii_lowercase(), target)
}

/// Whether the record includes ours.
/// Whether the record lets our include pass: it includes ours with no
/// qualifier or `+`, before any `all`, after which nothing is read.
fn includes_ours(record: &str) -> bool {
    for t in record.split_whitespace().skip(1) {
        let (name, target) = term(t);
        if name == "all" {
            return false;
        }
        let ours = name == "include"
            && target.is_some_and(|target| {
                target
                    .trim_end_matches('.')
                    .eq_ignore_ascii_case(SPF_INCLUDE)
            });
        if ours && !t.starts_with(['-', '~', '?']) {
            return true;
        }
    }
    false
}

/// The record with our include added, before its `all` or `redirect`.
fn with_ours(record: &str) -> String {
    let terms: Vec<&str> = record.split_whitespace().collect();
    let at = terms
        .iter()
        .position(|t| {
            let (name, _) = term(t);
            name == "all" || name == "redirect"
        })
        .unwrap_or(terms.len())
        .max(1);
    let mut terms: Vec<String> = terms.into_iter().map(str::to_owned).collect();
    terms.insert(at, format!("include:{SPF_INCLUDE}"));
    terms.join(" ")
}

/// How many DNS lookups an SPF record needs, counting those of every record
/// it includes. It stops once the count is over `budget`, the lookups left,
/// so an include that loops ends too. It adds each name the record includes
/// that has no SPF record to `missing`, except ours.
fn spf_lookups<'a>(
    dns: &'a dyn RecordDns,
    record: String,
    budget: usize,
    missing: &'a std::sync::Mutex<Vec<String>>,
) -> BoxFuture<'a, Result<usize, DnsFailed>> {
    Box::pin(async move {
        let mut count = 0;
        let mut follow = Vec::new();
        for t in record.split_whitespace().skip(1) {
            let (name, target) = term(t);
            match name.as_str() {
                "include" | "redirect" => {
                    count += 1;
                    // A target built from macros can't be followed.
                    if let Some(target) = target.filter(|target| !target.contains('%')) {
                        follow.push(target.trim_end_matches('.').to_ascii_lowercase());
                    }
                }
                "a" | "mx" | "ptr" | "exists" => count += 1,
                _ => {}
            }
        }
        if count > budget {
            return Ok(count);
        }
        let looked_up = join_all(follow.into_iter().map(|target| async move {
            let answer = dns.txt(&target).await?;
            let found = spf_records(answer.records());
            Ok::<_, DnsFailed>((target, found))
        }))
        .await;
        for answer in looked_up {
            let (target, found) = answer?;
            let Some(first) = found.into_iter().next() else {
                if !target.eq_ignore_ascii_case(SPF_INCLUDE) {
                    missing.lock().expect("not poisoned").push(target);
                }
                continue;
            };
            count += spf_lookups(dns, first, budget - count, missing).await?;
            if count > budget {
                return Ok(count);
            }
        }
        Ok(count)
    })
}

/// The SPF record, from the domain's TXT records. Following its includes
/// can fail, which leaves it unchecked.
pub async fn spf(dns: &dyn RecordDns, answer: &Answer<Record>) -> Finding {
    let records = spf_records(&txt_values(answer));
    let record = match records.as_slice() {
        [] => return Finding::missing().suggesting(SPF_RECORD),
        [record] => record.clone(),
        _ => {
            let count = records.len();
            return Finding::wrong(
                records,
                format!(
                    "There are {count} SPF records, and a domain can have only one. Merge them into one record that includes {SPF_INCLUDE}."
                ),
            );
        }
    };
    let ours = includes_ours(&record);
    let checked = if ours {
        record.clone()
    } else {
        with_ours(&record)
    };
    let missing = std::sync::Mutex::new(Vec::new());
    let lookups = match spf_lookups(dns, checked.clone(), SPF_LOOKUP_LIMIT, &missing).await {
        Ok(lookups) => lookups,
        // Without ours it is wrong whatever the includes need.
        Err(_) if !ours => {
            return Finding::wrong(vec![record], format!("It doesn't include {SPF_INCLUDE}, so mail we send for you would fail SPF. Change it to the record below, which adds include:{SPF_INCLUDE} to yours.")).suggesting(checked);
        }
        Err(_) => {
            let mut finding = Finding::unknown();
            finding.found = vec![record];
            finding.problem =
                Some("We couldn't look up the domains it includes. We'll try again.".into());
            return finding;
        }
    };
    let mut problems = Vec::new();
    if !ours {
        problems.push(format!("It doesn't include {SPF_INCLUDE}, so mail we send for you would fail SPF. Change it to the record below, which adds include:{SPF_INCLUDE} to yours."));
    }
    if lookups > SPF_LOOKUP_LIMIT {
        let with = if ours {
            "It needs"
        } else {
            "With ours added, it would need"
        };
        problems.push(format!(
            "{with} more than {SPF_LOOKUP_LIMIT} DNS lookups, SPF's limit, so receivers treat it as broken. Remove includes you no longer send through."
        ));
    }
    let missing = missing.into_inner().expect("not poisoned");
    if !missing.is_empty() {
        problems.push(format!(
            "It includes {}, which has no SPF record.",
            missing.join(", ")
        ));
    }
    if problems.is_empty() {
        return Finding::right();
    }
    let finding = Finding::wrong(vec![record], problems.join(" "));
    if ours {
        finding
    } else {
        finding.suggesting(checked)
    }
}

/// A DKIM CNAME, from the records at `<selector>._domainkey.<domain>`:
/// right when it points at `target`, where its key is published.
pub fn dkim(answer: &Answer<Record>, target: &str) -> Finding {
    let found: Vec<String> = answer
        .records()
        .iter()
        .filter_map(|record| match record {
            Record::Cname(host) => Some(host.clone()),
            Record::Txt(_) | Record::Mx { .. } => None,
        })
        .collect();
    if found.is_empty() {
        return Finding::missing();
    }
    if found
        .iter()
        .any(|host| host.trim_end_matches('.').eq_ignore_ascii_case(target))
    {
        return Finding::right();
    }
    Finding::wrong(
        found,
        "It points somewhere else. Change it to point at the value below, where we publish this domain's key.",
    )
}

/// Whether a DMARC record is valid: `v=DMARC1` first, and a policy.
fn valid_dmarc(record: &str) -> bool {
    let mut tags = record.split(';').map(|tag| {
        let (name, value) = tag.split_once('=').unwrap_or((tag, ""));
        (
            name.trim().to_ascii_lowercase(),
            value.trim().to_ascii_lowercase(),
        )
    });
    let first = tags.next();
    first.is_some_and(|(name, value)| name == "v" && value == "dmarc1")
        && tags.any(|(name, value)| {
            name == "p" && matches!(value.as_str(), "none" | "quarantine" | "reject")
        })
}

fn dmarc_records(answer: &Answer<Record>) -> Vec<String> {
    txt_values(answer)
        .into_iter()
        .map(|value| value.trim().to_owned())
        .filter(|value| {
            value
                .to_ascii_lowercase()
                .replace(' ', "")
                .starts_with("v=dmarc1")
        })
        .collect()
}

/// The DMARC record at `_dmarc.<domain>`. On a subdomain, `parent` is the
/// answer at `_dmarc.<registered domain>`, whose record counts when the
/// subdomain has none of its own.
pub fn dmarc(
    own: &Answer<Record>,
    parent: Option<(&str, &Result<Answer<Record>, DnsFailed>)>,
) -> Finding {
    let records = dmarc_records(own);
    match records.as_slice() {
        [record] if valid_dmarc(record) => return Finding::right(),
        [_] => {
            return Finding::wrong(
                records,
                "It isn't a valid DMARC record: it needs to start with v=DMARC1, and to have a policy, such as p=none.",
            )
            .suggesting(DMARC_RECORD);
        }
        [] => {}
        _ => {
            let count = records.len();
            return Finding::wrong(
                records,
                format!(
                    "There are {count} DMARC records, and receivers ignore them all. Keep only one."
                ),
            );
        }
    }
    let Some((parent_name, parent)) = parent else {
        return Finding::missing().suggesting(DMARC_RECORD);
    };
    let Ok(parent) = parent else {
        return Finding::unknown();
    };
    match dmarc_records(parent).as_slice() {
        [record] if valid_dmarc(record) => Finding {
            inherited_from: Some(parent_name.to_owned()),
            found: vec![record.clone()],
            ..Finding::right()
        },
        _ => Finding::missing().suggesting(DMARC_RECORD),
    }
}

/// The MX records: right only when they are exactly ours, `mx1` first.
pub fn mx(answer: &Answer<Record>) -> Finding {
    let mut found: Vec<(u16, String)> = answer
        .records()
        .iter()
        .filter_map(|record| match record {
            Record::Mx { preference, host } => Some((*preference, host.clone())),
            Record::Txt(_) | Record::Cname(_) => None,
        })
        .collect();
    if found.is_empty() {
        return Finding::missing();
    }
    found.sort();
    let hosts: Vec<&str> = found.iter().map(|(_, host)| host.as_str()).collect();
    let ours: Vec<&str> = MX_HOSTS.iter().map(|(_, host)| *host).collect();
    let exactly = found
        .iter()
        .map(|(preference, host)| (*preference, host.as_str()))
        .eq(MX_HOSTS.iter().copied());
    if exactly {
        return Finding::right();
    }
    // A null MX record, `0 .`, says the domain takes no mail.
    let shown = found
        .iter()
        .map(|(preference, host)| {
            format!("{preference} {}", if host.is_empty() { "." } else { host })
        })
        .collect();
    let others = hosts.iter().any(|host| !ours.contains(host));
    let problem = if hosts == [""] {
        "This says the domain accepts no mail. When you're ready for mail to arrive here, replace it with our two records."
    } else if others {
        "Mail for this domain still goes elsewhere. When you're ready to move, replace these with our two records."
    } else {
        "These need to be exactly our two records: 10 for mx1, and 20 for mx2."
    };
    Finding::wrong(shown, problem)
}
