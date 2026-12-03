//! In-memory stand-ins for DNS and RDAP, so no test reaches the network.
//! Every name is clean on the blocklist, and registered long ago, until a
//! test says otherwise.

use futures_util::future::BoxFuture;
use posthouse_server::checks::Checks;
use posthouse_server::checks::dns::{Dns, DnsFailed};
use posthouse_server::checks::rdap::{Rdap, RdapFailed, Registration};
use std::collections::HashMap;
use std::net::Ipv4Addr;
use std::sync::{Arc, Mutex};

/// The blocklist's zone in tests.
pub const ZONE: &str = "dbl.test";

/// A DNS answer: the A records, a failure, or one that never comes.
#[derive(Clone)]
enum Answer {
    A(Vec<Ipv4Addr>),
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

/// The stand-ins, which a test changes while the app runs.
#[derive(Clone, Default)]
pub struct StandIns {
    pub dns: Arc<MemoryDns>,
    pub rdap: Arc<MemoryRdap>,
}

impl StandIns {
    pub fn checks(&self) -> Checks {
        Checks {
            dns: self.dns.clone(),
            dbl_zone: ZONE.into(),
            rdap: self.rdap.clone(),
        }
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
