//! What a Check makes of the records it finds (checks::records): the
//! Ownership record, SPF and its lookups, DMARC, MX, and the stage they
//! earn. The checker's own tests run these through its job.

use futures_util::future::BoxFuture;
use posthouse_server::checks::dns::{Answer, DnsFailed, Kind, Record, RecordDns};
use posthouse_server::checks::records::{
    self, DMARC_RECORD, Finding, Findings, SPF_RECORD, Stage, Status,
};
use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, SocketAddr};

const TOKEN: &str = "0123456789abcdef0123456789abcdef";
const OURS: &str = "include:_spf.posthousemail.net";

/// The TXT records SPF's includes find through the resolver.
#[derive(Default)]
struct Includes {
    spf: HashMap<String, String>,
    failing: HashSet<String>,
}

impl Includes {
    fn with(mut self, name: &str, record: &str) -> Self {
        self.spf.insert(name.to_owned(), record.to_owned());
        self
    }

    fn failing(mut self, name: &str) -> Self {
        self.failing.insert(name.to_owned());
        self
    }
}

impl RecordDns for Includes {
    fn nameservers<'a>(
        &'a self,
        _name: &'a str,
    ) -> BoxFuture<'a, Result<Answer<String>, DnsFailed>> {
        unreachable!("judging asks no nameservers")
    }

    fn addresses<'a>(&'a self, _host: &'a str) -> BoxFuture<'a, Result<Vec<IpAddr>, DnsFailed>> {
        unreachable!("judging looks up no addresses")
    }

    fn txt<'a>(&'a self, name: &'a str) -> BoxFuture<'a, Result<Answer<String>, DnsFailed>> {
        let answer = if self.failing.contains(name) {
            Err(DnsFailed("the stand-in fails for it"))
        } else {
            Ok(match self.spf.get(name) {
                Some(record) => Answer::Found(vec![record.clone()]),
                None => Answer::Empty,
            })
        };
        Box::pin(async move { answer })
    }

    fn ask<'a>(
        &'a self,
        _server: SocketAddr,
        _name: &'a str,
        _kind: Kind,
    ) -> BoxFuture<'a, Result<Answer<Record>, DnsFailed>> {
        unreachable!("judging asks no nameservers")
    }
}

fn txt(values: &[&str]) -> Answer<Record> {
    Answer::Found(
        values
            .iter()
            .map(|value| Record::Txt((*value).to_owned()))
            .collect(),
    )
}

fn mx(records: &[(u16, &str)]) -> Answer<Record> {
    Answer::Found(
        records
            .iter()
            .map(|(preference, host)| Record::Mx {
                preference: *preference,
                host: (*host).to_owned(),
            })
            .collect(),
    )
}

fn problem(finding: &Finding) -> &str {
    finding.problem.as_deref().unwrap_or_default()
}

async fn spf(includes: &Includes, values: &[&str]) -> Finding {
    records::spf(includes, &txt(values)).await
}

// The Ownership record.

#[test]
fn the_domains_own_code_is_right() {
    let found = txt(&[
        "something else",
        &format!(" posthouse-verification={TOKEN} "),
    ]);
    assert_eq!(records::ownership(&found, TOKEN).status, Status::Right);
}

#[test]
fn no_ownership_record_is_missing() {
    assert_eq!(
        records::ownership(&Answer::Empty, TOKEN).status,
        Status::Missing
    );
    let others = txt(&["google-site-verification=abc"]);
    assert_eq!(records::ownership(&others, TOKEN).status, Status::Missing);
}

#[test]
fn another_domains_code_is_wrong() {
    let other = "posthouse-verification=ffffffffffffffffffffffffffffffff";
    let finding = records::ownership(&txt(&[other]), TOKEN);
    assert_eq!(finding.status, Status::Wrong);
    assert_eq!(finding.found, [other]);
    assert!(problem(&finding).contains("each domain has its own"));
}

// SPF.

#[tokio::test]
async fn no_spf_record_is_missing_and_suggests_ours() {
    let finding = spf(&Includes::default(), &["something else"]).await;
    assert_eq!(finding.status, Status::Missing);
    assert_eq!(finding.suggested.as_deref(), Some(SPF_RECORD));
}

#[tokio::test]
async fn ours_within_the_lookup_limit_is_right() {
    let includes = Includes::default().with("_spf.other.example", "v=spf1 a mx ~all");
    let record = format!("v=spf1 {OURS} include:_spf.other.example ~all");
    assert_eq!(spf(&includes, &[&record]).await.status, Status::Right);
}

#[tokio::test]
async fn two_spf_records_are_wrong() {
    let finding = spf(&Includes::default(), &[SPF_RECORD, "v=spf1 mx -all"]).await;
    assert_eq!(finding.status, Status::Wrong);
    assert!(problem(&finding).contains("There are 2 SPF records"));
}

#[tokio::test]
async fn a_record_without_ours_is_wrong_and_suggests_it_added_before_all() {
    let finding = spf(&Includes::default(), &["v=spf1 mx -all"]).await;
    assert_eq!(finding.status, Status::Wrong);
    assert!(problem(&finding).contains("doesn't include _spf.posthousemail.net"));
    assert_eq!(
        finding.suggested.as_deref(),
        Some(&*format!("v=spf1 mx {OURS} -all"))
    );
}

#[tokio::test]
async fn ours_after_all_or_with_a_failing_qualifier_doesnt_count() {
    for record in [
        format!("v=spf1 ~all {OURS}"),
        format!("v=spf1 -{OURS} ~all"),
        format!("v=spf1 ~{OURS} ~all"),
    ] {
        let finding = spf(&Includes::default(), &[&record]).await;
        assert_eq!(finding.status, Status::Wrong, "{record}");
    }
}

#[tokio::test]
async fn ten_lookups_are_right_and_eleven_are_wrong() {
    // Ours and this include are 2; their 8 terms make 10.
    let eight =
        "v=spf1 a mx a:a.example a:b.example a:c.example a:d.example exists:e.example ptr ~all";
    let includes = Includes::default().with("big.example", eight);
    let record = format!("v=spf1 {OURS} include:big.example ~all");
    assert_eq!(spf(&includes, &[&record]).await.status, Status::Right);

    let record = format!("v=spf1 {OURS} include:big.example mx ~all");
    let finding = spf(&includes, &[&record]).await;
    assert_eq!(finding.status, Status::Wrong);
    assert!(problem(&finding).contains("more than 10 DNS lookups"));
}

#[tokio::test]
async fn lookups_count_ours_when_it_would_be_added() {
    let nine = "v=spf1 a mx a:a.example a:b.example a:c.example a:d.example a:e.example a:f.example a:g.example ~all";
    let includes = Includes::default().with("big.example", nine);
    let finding = spf(&includes, &["v=spf1 include:big.example ~all"]).await;
    assert_eq!(finding.status, Status::Wrong);
    assert!(problem(&finding).contains("With ours added, it would need more than 10"));
}

#[tokio::test]
async fn an_include_that_loops_ends_over_the_limit() {
    let includes = Includes::default().with("loop.example", "v=spf1 include:loop.example ~all");
    let record = format!("v=spf1 {OURS} include:loop.example ~all");
    let finding = spf(&includes, &[&record]).await;
    assert_eq!(finding.status, Status::Wrong);
    assert!(problem(&finding).contains("more than 10 DNS lookups"));
}

#[tokio::test]
async fn an_include_with_no_spf_record_is_wrong() {
    let record = format!("v=spf1 {OURS} include:gone.example ~all");
    let finding = spf(&Includes::default(), &[&record]).await;
    assert_eq!(finding.status, Status::Wrong);
    assert!(problem(&finding).contains("It includes gone.example, which has no SPF record."));
}

#[tokio::test]
async fn includes_that_cant_be_looked_up_leave_ours_unchecked() {
    let includes = Includes::default().failing("down.example");
    let record = format!("v=spf1 {OURS} include:down.example ~all");
    let finding = spf(&includes, &[&record]).await;
    assert_eq!(finding.status, Status::Unknown);
    assert_eq!(finding.found, [record]);
}

#[tokio::test]
async fn a_record_without_ours_is_wrong_even_when_its_includes_cant_be_looked_up() {
    let includes = Includes::default().failing("down.example");
    let finding = spf(&includes, &["v=spf1 include:down.example ~all"]).await;
    assert_eq!(finding.status, Status::Wrong);
    assert_eq!(
        finding.suggested.as_deref(),
        Some(&*format!("v=spf1 include:down.example {OURS} ~all"))
    );
}

// DMARC.

#[test]
fn a_valid_dmarc_record_is_right() {
    let found = txt(&["v=DMARC1; p=reject; rua=mailto:d@example.com"]);
    assert_eq!(records::dmarc(&found, None).status, Status::Right);
}

#[test]
fn a_dmarc_record_without_a_policy_is_wrong_and_suggests_ours() {
    let finding = records::dmarc(&txt(&["v=DMARC1; rua=mailto:d@example.com"]), None);
    assert_eq!(finding.status, Status::Wrong);
    assert_eq!(finding.suggested.as_deref(), Some(DMARC_RECORD));
}

#[test]
fn two_dmarc_records_are_wrong() {
    let finding = records::dmarc(&txt(&["v=DMARC1; p=none", "v=DMARC1; p=reject"]), None);
    assert_eq!(finding.status, Status::Wrong);
    assert!(problem(&finding).contains("There are 2 DMARC records"));
}

#[test]
fn no_dmarc_record_is_missing_and_suggests_ours() {
    let finding = records::dmarc(&Answer::NoSuchName, None);
    assert_eq!(finding.status, Status::Missing);
    assert_eq!(finding.suggested.as_deref(), Some(DMARC_RECORD));
}

#[test]
fn a_subdomain_without_its_own_dmarc_record_has_its_parents() {
    let parent = Ok(txt(&["v=DMARC1; p=quarantine"]));
    let finding = records::dmarc(&Answer::Empty, Some(("example.com", &parent)));
    assert_eq!(finding.status, Status::Right);
    assert_eq!(finding.inherited_from.as_deref(), Some("example.com"));
    assert_eq!(finding.found, ["v=DMARC1; p=quarantine"]);
}

#[test]
fn a_subdomains_own_dmarc_record_comes_first() {
    let parent = Ok(txt(&["v=DMARC1; p=quarantine"]));
    let finding = records::dmarc(&txt(&["v=DMARC1"]), Some(("example.com", &parent)));
    assert_eq!(finding.status, Status::Wrong);
}

#[test]
fn a_parent_that_cant_be_looked_up_leaves_dmarc_unchecked() {
    let parent = Err(DnsFailed("the stand-in fails for it"));
    let finding = records::dmarc(&Answer::Empty, Some(("example.com", &parent)));
    assert_eq!(finding.status, Status::Unknown);
}

#[test]
fn a_parent_without_a_valid_dmarc_record_leaves_it_missing() {
    let parent = Ok(txt(&["v=DMARC1"]));
    let finding = records::dmarc(&Answer::Empty, Some(("example.com", &parent)));
    assert_eq!(finding.status, Status::Missing);
    assert_eq!(finding.inherited_from, None);
}

// MX.

#[test]
fn exactly_our_mx_records_are_right_in_any_order() {
    let found = mx(&[(20, "mx2.posthousemail.net"), (10, "mx1.posthousemail.net")]);
    assert_eq!(records::mx(&found).status, Status::Right);
}

#[test]
fn no_mx_records_are_missing() {
    assert_eq!(records::mx(&Answer::Empty).status, Status::Missing);
}

#[test]
fn other_mx_records_are_wrong() {
    let found = mx(&[
        (10, "mx1.posthousemail.net"),
        (20, "mx2.posthousemail.net"),
        (30, "mail.example.com"),
    ]);
    let finding = records::mx(&found);
    assert_eq!(finding.status, Status::Wrong);
    assert!(problem(&finding).contains("still goes elsewhere"));
    assert_eq!(
        finding.found,
        [
            "10 mx1.posthousemail.net",
            "20 mx2.posthousemail.net",
            "30 mail.example.com"
        ]
    );
}

#[test]
fn ours_at_other_preferences_are_wrong() {
    let found = mx(&[(5, "mx1.posthousemail.net"), (20, "mx2.posthousemail.net")]);
    let finding = records::mx(&found);
    assert_eq!(finding.status, Status::Wrong);
    assert!(problem(&finding).contains("exactly our two records"));
}

#[test]
fn a_null_mx_record_is_wrong() {
    let finding = records::mx(&mx(&[(0, "")]));
    assert_eq!(finding.status, Status::Wrong);
    assert_eq!(finding.found, ["0 ."]);
    assert!(problem(&finding).contains("accepts no mail"));
}

// The stage they earn.

fn findings(ownership: Finding, spf: Finding, dmarc: Finding, mx: Finding) -> Findings {
    Findings {
        unreachable: None,
        gone: false,
        ownership,
        spf,
        dkim: [Finding::right(), Finding::right()],
        dkim_checked: true,
        dmarc,
        mx,
        dkim_new: false,
    }
}

#[test]
fn every_record_right_climbs_to_receiving_with_a_clean_blocklist_lookup() {
    let all = findings(
        Finding::right(),
        Finding::right(),
        Finding::right(),
        Finding::right(),
    );
    assert_eq!(all.reached(Stage::Unverified, true), Stage::Receiving);
    assert_eq!(all.reached(Stage::Unverified, false), Stage::Unverified);
}

#[test]
fn a_stage_needs_every_record_of_the_stages_before_it() {
    let no_dmarc = findings(
        Finding::right(),
        Finding::right(),
        Finding::missing(),
        Finding::right(),
    );
    assert_eq!(no_dmarc.reached(Stage::Unverified, true), Stage::Verified);
    // A Verified Domain keeps it, without its Ownership record.
    let no_ownership = findings(
        Finding::missing(),
        Finding::right(),
        Finding::right(),
        Finding::missing(),
    );
    assert_eq!(
        no_ownership.reached(Stage::Verified, false),
        Stage::SendingReady
    );
}

// DKIM.

const TARGET: &str = "ph1.0190a4e2-7c1d-7000-8000-000000000001.dkim.posthousemail.net";

fn cname(targets: &[&str]) -> Answer<Record> {
    Answer::Found(
        targets
            .iter()
            .map(|target| Record::Cname((*target).to_owned()))
            .collect(),
    )
}

#[test]
fn a_dkim_cname_at_our_target_is_right_in_any_case() {
    assert_eq!(
        records::dkim(&cname(&[TARGET]), TARGET).status,
        Status::Right
    );
    let shouted = TARGET.to_ascii_uppercase();
    assert_eq!(
        records::dkim(&cname(&[&shouted]), TARGET).status,
        Status::Right
    );
}

#[test]
fn a_dkim_cname_elsewhere_is_wrong_and_none_is_missing() {
    let elsewhere = records::dkim(&cname(&["selector1.example.net"]), TARGET);
    assert_eq!(elsewhere.status, Status::Wrong);
    assert_eq!(elsewhere.found, ["selector1.example.net"]);
    assert!(problem(&elsewhere).contains("points somewhere else"));
    assert_eq!(
        records::dkim(&Answer::Empty, TARGET).status,
        Status::Missing
    );
    assert_eq!(
        records::dkim(&Answer::NoSuchName, TARGET).status,
        Status::Missing
    );
}

#[test]
fn sending_ready_needs_both_dkim_cnames() {
    let mut no_ph2 = findings(
        Finding::right(),
        Finding::right(),
        Finding::right(),
        Finding::right(),
    );
    no_ph2.dkim[1] = Finding::missing();
    assert_eq!(no_ph2.reached(Stage::Unverified, true), Stage::Verified);
    assert!(no_ph2.clearly_short(Stage::Verified, Stage::Receiving));
}

#[test]
fn new_dkim_cnames_missing_are_not_yet_a_clear_failure() {
    let mut new = findings(
        Finding::right(),
        Finding::right(),
        Finding::right(),
        Finding::right(),
    );
    new.dkim = [Finding::missing(), Finding::missing()];
    new.dkim_new = true;
    assert_eq!(new.reached(Stage::Receiving, true), Stage::Receiving);
    assert!(!new.clearly_short(Stage::Verified, Stage::Receiving));
    // Other records of the stage still count.
    new.spf = Finding::missing();
    assert!(new.clearly_short(Stage::Verified, Stage::Receiving));
}

#[test]
fn new_dkim_cnames_keep_a_domain_already_past_sending_ready_but_never_lift_one() {
    // Receiving from before DKIM, its CNAMEs not added yet, and MX gone.
    let mut legacy = findings(
        Finding::right(),
        Finding::right(),
        Finding::right(),
        Finding::missing(),
    );
    legacy.dkim = [Finding::missing(), Finding::missing()];
    legacy.dkim_new = true;
    assert_eq!(legacy.reached(Stage::Receiving, true), Stage::SendingReady);
    assert_eq!(
        legacy.reached(Stage::SendingReady, true),
        Stage::SendingReady
    );
    // A Domain not yet Sending-ready still needs them.
    assert_eq!(legacy.reached(Stage::Verified, true), Stage::Verified);
}
