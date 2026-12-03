//! DNS lookups, behind a seam: tests answer for them in memory, and the
//! local stack's CoreDNS serves a fake blocklist.

use futures_util::future::BoxFuture;
use hickory_resolver::Resolver;
use hickory_resolver::config::{NameServerConfig, ResolverConfig, ResolverOpts};
use hickory_resolver::net::runtime::TokioRuntimeProvider;
use hickory_resolver::proto::op::ResponseCode;
use hickory_resolver::proto::rr::RData;
use std::fmt;
use std::net::{Ipv4Addr, SocketAddr};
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
