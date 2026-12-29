//! In-memory stand-ins for DNS and RDAP, so no test reaches the network.
//! Every name is clean on the blocklist, and registered long ago, until a
//! test says otherwise. No domain has nameservers, until a test gives it
//! some with [`MemoryRecords::zone`]. DKIM keys are published to memory,
//! and stored mail is kept there.

use futures_util::future::BoxFuture;
use posthouse_server::checks::Checks;
use posthouse_server::checks::checker::Nameservers;
use posthouse_server::checks::dns::{Answer as Found, Dns, DnsFailed, Kind, Record, RecordDns};
use posthouse_server::checks::rdap::{Rdap, RdapFailed, Registration};
use posthouse_server::dkim::{self, MasterKey, PublishFailed, Publisher};
use posthouse_server::storage::Storage;
use posthouse_server::storage::blobs::Memory;
use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex};

/// The blocklist's zone in tests.
pub const ZONE: &str = "dbl.test";

/// A DNS answer: the A records, a failure, or one that never comes.
#[derive(Clone)]
enum Answer {
    A(Vec<Ipv4Addr>),
    /// The same, after those that answer at once.
    Late(Vec<Ipv4Addr>),
    Fails,
    Hangs,
}

#[derive(Default)]
pub struct MemoryDns(Mutex<HashMap<String, Answer>>);

impl Dns for MemoryDns {
    fn a<'a>(&'a self, name: &'a str) -> BoxFuture<'a, Result<Vec<Ipv4Addr>, DnsFailed>> {
        let answer = self.0.lock().unwrap().get(name).cloned();
        Box::pin(async move {
            match answer {
                None => Ok(Vec::new()),
                Some(Answer::A(addresses)) => Ok(addresses),
                Some(Answer::Late(addresses)) => {
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                    Ok(addresses)
                }
                Some(Answer::Fails) => Err(DnsFailed("the stand-in fails for it")),
                Some(Answer::Hangs) => std::future::pending().await,
            }
        })
    }
}

#[derive(Default)]
pub struct MemoryRdap(Mutex<HashMap<String, Result<Registration, RdapFailed>>>);

impl Rdap for MemoryRdap {
    fn registration<'a>(
        &'a self,
        domain: &'a str,
    ) -> BoxFuture<'a, Result<Registration, RdapFailed>> {
        let answer = self.0.lock().unwrap().get(domain).cloned();
        Box::pin(async move {
            answer.unwrap_or_else(|| Ok(Registration::On("2010-01-01T00:00:00Z".parse().unwrap())))
        })
    }
}

/// A public address for test nameservers.
pub const NAMESERVER: IpAddr = IpAddr::V4(Ipv4Addr::new(45, 90, 28, 10));

/// The DNS a Check sees: every name's nameservers and records in one
/// place, whichever nameserver is asked.
#[derive(Default)]
pub struct MemoryRecords {
    nameservers: Mutex<HashMap<String, Vec<String>>>,
    addresses: Mutex<HashMap<String, Vec<IpAddr>>>,
    records: Mutex<HashMap<(String, Kind), Vec<Record>>>,
    gone: Mutex<HashSet<String>>,
    /// Names whose lookups through the resolver fail.
    failing: Mutex<HashSet<String>>,
    /// Nameservers fail to answer.
    silent: Mutex<bool>,
    asked: Mutex<Vec<IpAddr>>,
}

impl MemoryRecords {
    /// Gives the domain a nameserver at a public address.
    pub fn zone(&self, domain: &str) {
        self.zone_at(domain, &[NAMESERVER]);
    }

    /// Gives the domain nameservers at these addresses.
    pub fn zone_at(&self, domain: &str, addresses: &[IpAddr]) {
        let host = format!("ns1.{domain}");
        self.nameservers
            .lock()
            .unwrap()
            .insert(domain.to_owned(), vec![host.clone()]);
        self.addresses
            .lock()
            .unwrap()
            .insert(host, addresses.to_vec());
    }

    /// Makes the domain not exist.
    pub fn gone(&self, domain: &str) {
        self.gone.lock().unwrap().insert(domain.to_owned());
    }

    /// Makes the name's lookups through the resolver fail, such as a domain
    /// an SPF record includes.
    pub fn fail_lookups(&self, name: &str) {
        self.failing.lock().unwrap().insert(name.to_owned());
    }

    /// Makes every nameserver fail to answer, or answer again.
    pub fn silence(&self, silent: bool) {
        *self.silent.lock().unwrap() = silent;
    }

    pub fn txt(&self, name: &str, value: &str) {
        self.add(name, Kind::Txt, Record::Txt(value.to_owned()));
    }

    pub fn cname(&self, name: &str, target: &str) {
        self.add(name, Kind::Cname, Record::Cname(target.to_owned()));
    }

    /// The Domain's two DKIM CNAMEs, pointing where its keys are published.
    pub fn dkim_cnames(&self, name: &str, domain_id: uuid::Uuid) {
        for selector in dkim::SELECTORS {
            self.cname(
                &dkim::cname(selector, name),
                &dkim::target(selector, domain_id),
            );
        }
    }

    pub fn mx(&self, name: &str, preference: u16, host: &str) {
        let host = host.to_owned();
        self.add(name, Kind::Mx, Record::Mx { preference, host });
    }

    fn add(&self, name: &str, kind: Kind, record: Record) {
        self.records
            .lock()
            .unwrap()
            .entry((name.to_owned(), kind))
            .or_default()
            .push(record);
    }

    /// Removes the name's records of this kind.
    pub fn remove(&self, name: &str, kind: Kind) {
        self.records
            .lock()
            .unwrap()
            .remove(&(name.to_owned(), kind));
    }

    /// The addresses of every nameserver asked so far.
    pub fn asked(&self) -> Vec<IpAddr> {
        self.asked.lock().unwrap().clone()
    }

    fn lookup(&self, name: &str, kind: Kind) -> Found<Record> {
        if self
            .gone
            .lock()
            .unwrap()
            .iter()
            .any(|gone| name == gone || name.ends_with(&format!(".{gone}")))
        {
            return Found::NoSuchName;
        }
        match self.records.lock().unwrap().get(&(name.to_owned(), kind)) {
            Some(records) if !records.is_empty() => Found::Found(records.clone()),
            _ => Found::Empty,
        }
    }
}

impl RecordDns for MemoryRecords {
    fn nameservers<'a>(&'a self, name: &'a str) -> BoxFuture<'a, Result<Found<String>, DnsFailed>> {
        let answer = if self.gone.lock().unwrap().contains(name) {
            Found::NoSuchName
        } else {
            match self.nameservers.lock().unwrap().get(name) {
                Some(hosts) => Found::Found(hosts.clone()),
                None => Found::Empty,
            }
        };
        Box::pin(async move { Ok(answer) })
    }

    fn addresses<'a>(&'a self, host: &'a str) -> BoxFuture<'a, Result<Vec<IpAddr>, DnsFailed>> {
        let found = self.addresses.lock().unwrap().get(host).cloned();
        Box::pin(async move { Ok(found.unwrap_or_default()) })
    }

    fn txt<'a>(&'a self, name: &'a str) -> BoxFuture<'a, Result<Found<String>, DnsFailed>> {
        if self.failing.lock().unwrap().contains(name) {
            return Box::pin(async { Err(DnsFailed("the stand-in fails for it")) });
        }
        let answer = match self.lookup(name, Kind::Txt) {
            Found::Found(records) => Found::Found(
                records
                    .into_iter()
                    .filter_map(|record| match record {
                        Record::Txt(value) => Some(value),
                        Record::Mx { .. } | Record::Cname(_) => None,
                    })
                    .collect(),
            ),
            Found::Empty => Found::Empty,
            Found::NoSuchName => Found::NoSuchName,
        };
        Box::pin(async move { Ok(answer) })
    }

    fn ask<'a>(
        &'a self,
        server: SocketAddr,
        name: &'a str,
        kind: Kind,
    ) -> BoxFuture<'a, Result<Found<Record>, DnsFailed>> {
        self.asked.lock().unwrap().push(server.ip());
        let answer = if *self.silent.lock().unwrap() {
            Err(DnsFailed("the stand-in's nameserver is silent"))
        } else {
            Ok(self.lookup(name, kind))
        };
        Box::pin(async move { answer })
    }
}

/// Where DKIM keys are published: each name's value, in memory.
#[derive(Default)]
pub struct MemoryPublisher {
    published: Mutex<HashMap<String, String>>,
    /// Names whose next publish fails.
    failing: Mutex<HashSet<String>>,
}

impl MemoryPublisher {
    /// The value published at the name.
    pub fn value(&self, name: &str) -> Option<String> {
        self.published.lock().unwrap().get(name).cloned()
    }

    /// Every name with a value published.
    pub fn names(&self) -> Vec<String> {
        let mut names: Vec<String> = self.published.lock().unwrap().keys().cloned().collect();
        names.sort();
        names
    }

    /// Makes the next publish or removal at `name` fail.
    pub fn fail_next(&self, name: &str) {
        self.failing.lock().unwrap().insert(name.to_owned());
    }
}

impl Publisher for MemoryPublisher {
    fn publish<'a>(
        &'a self,
        name: &'a str,
        value: &'a str,
    ) -> BoxFuture<'a, Result<(), PublishFailed>> {
        let outcome = if self.failing.lock().unwrap().remove(name) {
            Err(PublishFailed("the stand-in fails to publish".into()))
        } else {
            self.published
                .lock()
                .unwrap()
                .insert(name.to_owned(), value.to_owned());
            Ok(())
        };
        Box::pin(async move { outcome })
    }

    fn remove<'a>(&'a self, name: &'a str) -> BoxFuture<'a, Result<(), PublishFailed>> {
        let outcome = if self.failing.lock().unwrap().remove(name) {
            Err(PublishFailed("the stand-in fails to remove".into()))
        } else {
            self.published.lock().unwrap().remove(name);
            Ok(())
        };
        Box::pin(async move { outcome })
    }
}

/// The stand-ins, which a test changes while the app runs.
#[derive(Clone, Default)]
pub struct StandIns {
    pub dns: Arc<MemoryDns>,
    pub rdap: Arc<MemoryRdap>,
    pub records: Arc<MemoryRecords>,
    pub publisher: Arc<MemoryPublisher>,
    pub blobs: Arc<Memory>,
}

impl StandIns {
    /// Stored mail, kept in [`StandIns::blobs`].
    pub fn storage(&self) -> Storage {
        Storage {
            blobs: self.blobs.clone(),
            master_key: self.master_key(),
        }
    }

    pub fn checks(&self) -> Checks {
        Checks {
            dns: self.dns.clone(),
            dbl_zone: ZONE.into(),
            rdap: self.rdap.clone(),
            records: self.records.clone(),
            nameservers: Nameservers::Own,
            dkim: dkim::Dkim {
                publisher: self.publisher.clone(),
                master_key: self.master_key(),
            },
        }
    }

    /// The master key the stand-ins' keys are encrypted with: the local
    /// stack's, version 1.
    pub fn master_key(&self) -> MasterKey {
        MasterKey::local()
    }

    fn answer(&self, name: &str, answer: Answer) {
        self.dns
            .0
            .lock()
            .unwrap()
            .insert(format!("{name}.{ZONE}"), answer);
    }

    /// Puts the name on the blocklist, answering with this address.
    pub fn list(&self, name: &str, answer: [u8; 4]) {
        self.answer(name, Answer::A(vec![answer.into()]));
    }

    /// Puts the name on the blocklist, answering with all of these, in this order.
    pub fn list_all(&self, name: &str, answers: &[[u8; 4]]) {
        let answers = answers.iter().map(|answer| (*answer).into()).collect();
        self.answer(name, Answer::A(answers));
    }

    /// Puts the name on the blocklist, answering after the other lookup has.
    pub fn list_late(&self, name: &str, answer: [u8; 4]) {
        self.answer(name, Answer::Late(vec![answer.into()]));
    }

    /// Makes the name's lookup fail.
    pub fn fail(&self, name: &str) {
        self.answer(name, Answer::Fails);
    }

    /// Makes the name's lookup never answer.
    pub fn hang(&self, name: &str) {
        self.answer(name, Answer::Hangs);
    }

    /// Takes the name off the blocklist.
    pub fn clear(&self, name: &str) {
        self.dns.0.lock().unwrap().remove(&format!("{name}.{ZONE}"));
    }

    /// What the registry says about the registered domain.
    pub fn registry(&self, domain: &str, answer: Result<Registration, RdapFailed>) {
        self.rdap
            .0
            .lock()
            .unwrap()
            .insert(domain.to_owned(), answer);
    }
}

/// Signs up `joel@<name>`, adds the Domain's Ownership record, and runs the
/// due jobs, so a real Check verifies it. Gives the Domain.
pub async fn verified_by_a_check(
    db: &sqlx::PgPool,
    stand_ins: &StandIns,
    name: &str,
) -> uuid::Uuid {
    stand_ins.records.zone(name);
    let app = super::app_checked(db.clone(), stand_ins);
    super::web::sign_up(&app, &format!("joel@{name}"), super::PASSWORD).await;
    let (id, token): (uuid::Uuid, String) =
        sqlx::query_as("SELECT id, ownership_token FROM domains WHERE name = $1")
            .bind(name)
            .fetch_one(db)
            .await
            .unwrap();
    stand_ins.records.txt(
        &format!("_posthouse.{name}"),
        &format!("posthouse-verification={token}"),
    );
    run_check(db, stand_ins, id).await;
    id
}

/// Brings the Domain's background Check forward to now, and runs every due
/// job, as the workers would.
pub async fn run_check(db: &sqlx::PgPool, stand_ins: &StandIns, id: uuid::Uuid) {
    sqlx::query("UPDATE jobs SET run_at = now() WHERE key = 'domain-check:' || $1")
        .bind(id)
        .execute(db)
        .await
        .unwrap();
    let kinds = posthouse_server::jobs::every_kind(&stand_ins.checks(), &stand_ins.storage());
    while posthouse_server::jobs::run_next(db, &kinds)
        .await
        .unwrap()
        .is_some()
    {}
}
