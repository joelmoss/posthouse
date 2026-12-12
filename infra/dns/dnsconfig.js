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

D("posthouse.email", REG_NONE, DnsProvider(DSP_CLOUDFLARE),
  DefaultTTL(3600),
  // The website. No www yet: it would need Caddy's certificate and a
  // redirect too.
  serverAddresses("@"),
  LETS_ENCRYPT_ONLY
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
  // The zone sends no mail of its own.
  TXT("@", "v=spf1 -all"),
  TXT("_dmarc", "v=DMARC1; p=reject"),
  // The server's DKIM keys for customers: SELECTOR.DOMAIN-ID.dkim.
  IGNORE("**.dkim"),
  // Throwaway servers' names, such as t7.test, added by hand for a run and
  // removed after it (infra/ansible/README.md). Any left behind still show
  // in every preview, as records kept because of IGNORE.
  IGNORE("*.test")
);
