// Every DNS record for posthouse.email and posthousemail.net, applied to
// Cloudflare with DNSControl by bin/dns (infra/dns/README.md).
//
// The file owns both zones: an apply removes any record that isn't here,
// except under *.dkim.posthousemail.net, where the server publishes
// customers' DKIM keys, and *.test.posthousemail.net, throwaway servers'
// names, which are added by hand. Every record is unproxied: Cloudflare serves it as
// it is, not through its proxy, which is its default.
//
// The server's addresses aren't in this repository. bin/dns passes the path
// of a JSON file holding them, as the variable `addresses`:
// dns/addresses.json in posthouse-ops, or test-addresses.json here for CI.
// The file may also hold what posthouse.email's own mail needs (ownMail).

var server = require(addresses);
if (!server.ipv4 || !server.ipv6) {
  throw "The addresses file must give the server's ipv4 and ipv6.";
}

var REG_NONE = NewRegistrar("none");
var DSP_CLOUDFLARE = NewDnsProvider("cloudflare");

// Addresses live for 5 minutes, so a move to a new server is quick.
var ADDRESS_TTL = TTL(300);

function serverAddresses(name) {
  return [
    A(name, server.ipv4, ADDRESS_TTL),
    AAAA(name, server.ipv6, ADDRESS_TTL),
  ];
}

// Only Let's Encrypt, which Caddy uses, may issue certificates.
var LETS_ENCRYPT_ONLY = CAA("@", "issue", "letsencrypt.org");

// The records Posthouse asks of any Domain, for our own mail at posthouse.email
// (README.md). `domain` is the entry `posthouse-server add-own-domain` prints:
// the Domain's ID, which its DKIM keys are published under, and its ownership
// token. Without that entry there are none of these records. All of them can be
// published at once: until the Domain is Verified its mail is refused, but so it
// is with no MX, since senders then try the website's address, the same server.
function ownMail(domain) {
  if (!domain) {
    return [];
  }
  // A slip in copying them would publish records that never work.
  if (!/^[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}$/.test(domain.domain_id)) {
    throw "posthouse.email's domain_id in the addresses file isn't a Domain's ID.";
  }
  if (!/^[0-9a-f]{32}$/.test(domain.ownership_token)) {
    throw "posthouse.email's ownership_token in the addresses file isn't an ownership token.";
  }
  var keys = "." + domain.domain_id + ".dkim.posthousemail.net.";
  return [
    TXT("_posthouse", "posthouse-verification=" + domain.ownership_token),
    // -all, where the records page suggests ~all. A customer may have forgotten
    // something else that sends as their domain, and ~all is kinder to that. We
    // know nothing else sends as this one, and it is a name worth forging, so
    // receivers are told to refuse the rest. The cost is that a strict one may
    // refuse our mail when somebody else's server forwards it.
    TXT("@", "v=spf1 include:_spf.posthousemail.net -all"),
    CNAME("ph1._domainkey", "ph1" + keys),
    CNAME("ph2._domainkey", "ph2" + keys),
    // postmaster@ is one of the Domain's Required addresses, so it exists as
    // soon as the Domain is Verified.
    TXT("_dmarc", "v=DMARC1; p=none; rua=mailto:postmaster@posthouse.email"),
    MX("@", 10, "mx1.posthousemail.net."),
    MX("@", 20, "mx2.posthousemail.net."),
  ];
}

D("posthouse.email", REG_NONE, DnsProvider(DSP_CLOUDFLARE),
  DefaultTTL(3600),
  // The website. No www yet: it would need Caddy's certificate and a
  // redirect too.
  serverAddresses("@"),
  LETS_ENCRYPT_ONLY,
  ownMail(server["posthouse.email"])
);

D("posthousemail.net", REG_NONE, DnsProvider(DSP_CLOUDFLARE),
  DefaultTTL(3600),
  // Customers are asked for both MX records from the start; mx2 is the
  // same server until there is a second MX host.
  serverAddresses("mx1"),
  serverAddresses("mx2"),
  // Customers' SPF includes this.
  TXT("_spf", "v=spf1 ip4:" + server.ipv4 + " ip6:" + server.ipv6 + " -all"),
  LETS_ENCRYPT_ONLY,
  // Cloudflare's Email Routing forwards postmaster@ and abuse@ (README.md). It made its MX and DKIM
  // records and locks them, which hides them from DNSControl. If they are ever unlocked, they stay.
  IGNORE("@", "MX"),
  IGNORE("cf2024-1._domainkey", "TXT"),
  // The zone sends no mail of its own, but for what is forwarded.
  TXT("@", "v=spf1 include:_spf.mx.cloudflare.net ~all", TTL(1)),
  TXT("_dmarc", "v=DMARC1; p=reject"),
  // The server's DKIM keys for customers: SELECTOR.DOMAIN-ID.dkim.
  IGNORE("**.dkim"),
  // Throwaway servers' names, such as t7.test, added by hand for a run and
  // removed after it (infra/ansible/README.md). Any left behind still show
  // in every preview, as records kept because of IGNORE.
  IGNORE("*.test")
);
