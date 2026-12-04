//! DNS lookups, behind two seams: [`Dns`] for the blocklist, and
//! [`RecordDns`] for the Checks of a Domain's records. Tests answer for both
//! in memory, and the local stack's CoreDNS serves a fake blocklist and the
//! records of test domains.

use futures_util::future::BoxFuture;
use hickory_resolver::Resolver;
use hickory_resolver::config::{NameServerConfig, ResolveHosts, ResolverConfig, ResolverOpts};
use hickory_resolver::net::runtime::TokioRuntimeProvider;
use hickory_resolver::proto::op::ResponseCode;
use hickory_resolver::proto::rr::{self, RData, RecordType};
use std::fmt;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;

/// Why a lookup got no answer: our own words, never the resolver's, which
/// could carry the name looked up, and so the blocklist's key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DnsFailed(pub &'static str);

impl fmt::Display for DnsFailed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for DnsFailed {}

/// Looks names up in DNS.
pub trait Dns: Send + Sync {
    /// The name's A records: none when it doesn't exist or has none.
    fn a<'a>(&'a self, name: &'a str) -> BoxFuture<'a, Result<Vec<Ipv4Addr>, DnsFailed>>;
}

/// DNS through a real resolver.
pub struct Resolved(Resolver<TokioRuntimeProvider>);

/// How long one query may take. The sign-up holds the whole lookup to its
/// own limit too.
const QUERY_TIMEOUT: Duration = Duration::from_secs(2);

impl Resolved {
    /// Through the server's own resolver, from `/etc/resolv.conf`. Spamhaus
    /// refuses queries through public resolvers, so in production it is a
    /// resolver on the server itself.
    pub fn system() -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        let mut builder = Resolver::builder_tokio()?;
        tune(builder.options_mut());
        Ok(Self(builder.build()?))
    }

    /// Through the DNS server at `address`, such as the local stack's
    /// CoreDNS.
    pub fn at(address: SocketAddr) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        let mut server = NameServerConfig::udp_and_tcp(address.ip());
        for connection in &mut server.connections {
            connection.port = address.port();
        }
        let config = ResolverConfig::from_name_servers(vec![server]);
        let mut builder = Resolver::builder_with_config(config, TokioRuntimeProvider::default());
        tune(builder.options_mut());
        Ok(Self(builder.build()?))
    }
}

fn tune(options: &mut ResolverOpts) {
    options.timeout = QUERY_TIMEOUT;
    options.attempts = 1;
}

impl Dns for Resolved {
    fn a<'a>(&'a self, name: &'a str) -> BoxFuture<'a, Result<Vec<Ipv4Addr>, DnsFailed>> {
        Box::pin(async move {
            // A trailing dot, so no search domain is ever added.
            match self.0.ipv4_lookup(format!("{name}.")).await {
                Ok(lookup) => Ok(lookup
                    .answers()
                    .iter()
                    .filter_map(|record| match &record.data {
                        RData::A(a) => Some(a.0),
                        _ => None,
                    })
                    .collect()),
                Err(error) if absent(&error) => Ok(Vec::new()),
                Err(error) if error.is_no_records_found() => {
                    Err(DnsFailed("the DNS server couldn't answer"))
                }
                Err(_) => Err(DnsFailed("the DNS lookup failed")),
            }
        })
    }
}

/// A definitive answer about a name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Answer<T> {
    /// It has these records.
    Found(Vec<T>),
    /// It exists, but has no records of the kind asked for.
    Empty,
    /// It doesn't exist (NXDOMAIN).
    NoSuchName,
}

impl<T> Answer<T> {
    /// The records found, if any.
    pub fn records(&self) -> &[T] {
        match self {
            Self::Found(records) => records,
            Self::Empty | Self::NoSuchName => &[],
        }
    }
}

/// The kinds of record a Check asks a nameserver for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    Txt,
    Mx,
    Cname,
}

/// A record a nameserver gave.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Record {
    /// A TXT record's strings, joined.
    Txt(String),
    /// An MX record's preference and host, lowercased, without its final dot.
    Mx { preference: u16, host: String },
    /// A CNAME record's target, lowercased, without its final dot.
    Cname(String),
}

/// The lookups a Check of a Domain's records makes.
pub trait RecordDns: Send + Sync {
    /// The hosts of a name's nameservers, through the resolver.
    fn nameservers<'a>(&'a self, name: &'a str)
    -> BoxFuture<'a, Result<Answer<String>, DnsFailed>>;

    /// A host's addresses, IPv4 and IPv6, through the resolver.
    fn addresses<'a>(&'a self, host: &'a str) -> BoxFuture<'a, Result<Vec<IpAddr>, DnsFailed>>;

    /// A name's TXT records, through the resolver: for the SPF records of
    /// other domains, which a domain's SPF record includes.
    fn txt<'a>(&'a self, name: &'a str) -> BoxFuture<'a, Result<Answer<String>, DnsFailed>>;

    /// Asks the nameserver at `server` directly, with no recursion and no
    /// cache, so a record added a minute ago is found.
    fn ask<'a>(
        &'a self,
        server: SocketAddr,
        name: &'a str,
        kind: Kind,
    ) -> BoxFuture<'a, Result<Answer<Record>, DnsFailed>>;
}

/// A lookup's records, or a definitive answer that there are none.
/// What a lookup found: `each` picks from every record of the answer, which
/// can hold a CNAME chain as well as the records asked for.
fn answer<T>(
    result: Result<hickory_resolver::lookup::Lookup, hickory_resolver::net::NetError>,
    each: impl Fn(&rr::Record) -> Option<T>,
) -> Result<Answer<T>, DnsFailed> {
    use hickory_resolver::net::{DnsError, NetError};
    match result {
        Ok(lookup) => {
            let found: Vec<T> = lookup.answers().iter().filter_map(each).collect();
            Ok(if found.is_empty() {
                Answer::Empty
            } else {
                Answer::Found(found)
            })
        }
        Err(NetError::Dns(DnsError::NoRecordsFound(no_records))) => {
            match no_records.response_code {
                ResponseCode::NXDomain => Ok(Answer::NoSuchName),
                ResponseCode::NoError => Ok(Answer::Empty),
                _ => Err(DnsFailed("the DNS server couldn't answer")),
            }
        }
        Err(_) => Err(DnsFailed("the DNS lookup failed")),
    }
}

fn txt_data(data: &RData) -> Option<String> {
    match data {
        RData::TXT(txt) => Some(
            txt.txt_data
                .iter()
                .map(|part| String::from_utf8_lossy(part))
                .collect(),
        ),
        _ => None,
    }
}

/// A name as DNS writes it, lowercased, without its final dot.
fn host(name: &hickory_resolver::proto::rr::Name) -> String {
    name.to_ascii().trim_end_matches('.').to_ascii_lowercase()
}

impl RecordDns for Resolved {
    fn nameservers<'a>(
        &'a self,
        name: &'a str,
    ) -> BoxFuture<'a, Result<Answer<String>, DnsFailed>> {
        Box::pin(async move {
            // Only the name's own NS records. A name that is a CNAME has
            // none: the resolver would follow it and give the target's,
            // whose operator could then answer for the name's records, so
            // it has no nameservers of its own.
            let name = name.to_ascii_lowercase();
            answer(
                self.0.lookup(format!("{name}."), RecordType::NS).await,
                |record| match &record.data {
                    RData::NS(ns) if host(&record.name) == name => Some(host(&ns.0)),
                    _ => None,
                },
            )
        })
    }

    fn addresses<'a>(&'a self, host: &'a str) -> BoxFuture<'a, Result<Vec<IpAddr>, DnsFailed>> {
        Box::pin(async move {
            match self.0.lookup_ip(format!("{host}.")).await {
                Ok(lookup) => Ok(lookup.iter().collect()),
                Err(error) if absent(&error) => Ok(Vec::new()),
                Err(_) => Err(DnsFailed("the DNS lookup failed")),
            }
        })
    }

    fn txt<'a>(&'a self, name: &'a str) -> BoxFuture<'a, Result<Answer<String>, DnsFailed>> {
        Box::pin(async move {
            answer(
                self.0.lookup(format!("{name}."), RecordType::TXT).await,
                |record| txt_data(&record.data),
            )
        })
    }

    fn ask<'a>(
        &'a self,
        server: SocketAddr,
        name: &'a str,
        kind: Kind,
    ) -> BoxFuture<'a, Result<Answer<Record>, DnsFailed>> {
        Box::pin(async move {
            let direct = direct(server).map_err(|_| DnsFailed("couldn't ask the nameserver"))?;
            let record_type = match kind {
                Kind::Txt => RecordType::TXT,
                Kind::Mx => RecordType::MX,
                Kind::Cname => RecordType::CNAME,
            };
            let lookup = direct.lookup(format!("{name}."), record_type).await;
            // A DMARC record kept elsewhere behind a CNAME, as hosted DMARC
            // services do. With no recursion, the TXT question fails or
            // comes back empty, so the CNAME is asked for itself. Its target
            // is another domain's, so it is looked up through the resolver,
            // as an SPF record's includes are. Only DMARC: every other
            // record, the Ownership record above all, must be the name's
            // own, answered by its own nameservers.
            let dmarc = name.to_ascii_lowercase().starts_with("_dmarc.");
            let has_txt = matches!(&lookup, Ok(found)
                if found.answers().iter().any(|r| matches!(r.data, RData::TXT(_))));
            if dmarc && !has_txt {
                let cname = direct.lookup(format!("{name}."), RecordType::CNAME).await;
                let target = cname.ok().and_then(|found| {
                    found.answers().iter().find_map(|r| match &r.data {
                        RData::CNAME(cname) if host(&r.name) == host_of(name) => {
                            Some(host(&cname.0))
                        }
                        _ => None,
                    })
                });
                if let Some(target) = target {
                    let followed = self.0.lookup(format!("{target}."), RecordType::TXT).await;
                    return answer(followed, |record| txt_data(&record.data).map(Record::Txt));
                }
            }
            let own = host_of(name);
            answer(lookup, |record| {
                // A CNAME chain the server followed within its own zones
                // counts for DMARC alone.
                if !dmarc && host(&record.name) != own {
                    return None;
                }
                match &record.data {
                    RData::MX(mx) => Some(Record::Mx {
                        preference: mx.preference,
                        host: host(&mx.exchange),
                    }),
                    RData::CNAME(cname) => Some(Record::Cname(host(&cname.0))),
                    data => txt_data(data).map(Record::Txt),
                }
            })
        })
    }
}

/// A name as `host` gives one: lower case, with no trailing dot.
fn host_of(name: &str) -> String {
    name.trim_end_matches('.').to_ascii_lowercase()
}

/// A resolver of its own for one nameserver: no recursion, no cache and no
/// hosts file, over UDP, and TCP for answers too long for UDP.
fn direct(
    server: SocketAddr,
) -> Result<Resolver<TokioRuntimeProvider>, hickory_resolver::net::NetError> {
    let mut config = NameServerConfig::udp_and_tcp(server.ip());
    for connection in &mut config.connections {
        connection.port = server.port();
    }
    let config = ResolverConfig::from_name_servers(vec![config]);
    let mut builder = Resolver::builder_with_config(config, TokioRuntimeProvider::default());
    let options = builder.options_mut();
    tune(options);
    options.recursion_desired = false;
    options.cache_size = 0;
    options.use_hosts_file = ResolveHosts::Never;
    builder.build()
}

/// Whether the name doesn't exist, or exists without A records: an answer,
/// unlike a server failure, which also comes back with no records.
fn absent(error: &hickory_resolver::net::NetError) -> bool {
    use hickory_resolver::net::{DnsError, NetError};
    match error {
        NetError::Dns(DnsError::NoRecordsFound(no_records)) => matches!(
            no_records.response_code,
            ResponseCode::NXDomain | ResponseCode::NoError
        ),
        _ => false,
    }
}
