# The domain checks at sign-up

Every sign-up's Domain is checked against Spamhaus's domain blocklist, and
the age of its registered domain is looked up (build plan, step 6). What
they find that a person should look at becomes a Review. Until M2's review
page arrives, Reviews are read with SQL on the server. The code is in
`crates/server/src/checks/`, and the table is made in
`migrations/0006_domain_reviews.sql`.

## How they work

**The registered domain** is the name under its public suffix, such as
`example.co.uk` for `mail.example.co.uk`. It comes from the public suffix
list built into the server by the `psl` crate, kept current by updating that
crate. A name that is itself a public suffix, such as `co.uk` or
`github.io`, is refused at sign-up.

**The blocklist.** Both the name entered and its registered domain are
looked up in Spamhaus's domain blocklist (DBL), through its Data Query
Service, as `<name>.<key>.dbl.dq.spamhaus.net`. The lookup runs during the
sign-up request, before its transaction, with a 2-second limit. A listing
that refuses the sign-up counts as soon as it arrives, even if the other
lookup never answers. A name too long to look up under the zone is left to
its registered domain, since a listed domain lists every name under it.

| What the lookup finds | What happens |
| --- | --- |
| Not listed | The sign-up goes ahead, and `dbl_clean_at` is set. |
| Listed as spam, phishing, malware or botnet (`127.0.1.2` to `.6`) | The sign-up is refused, with a link to Spamhaus's page for the name. |
| Listed as an abused legitimate domain (`127.0.1.102` to `.106`) | The sign-up goes ahead, `dbl_clean_at` is set, and a `dbl_abused` Review is raised. |
| No answer in time, a DNS failure, or any other answer, such as Spamhaus's `127.255.255.x` errors | The sign-up goes ahead, and a `dbl-lookup` job retries the lookup. |

Until `dbl_clean_at` is set, the Domain can't become Verified: a check on
`domains` refuses it. If the retry finds a spam, phishing, malware or botnet
listing, the Domain gets a `dbl_listed` Review and is never Verified, so the
14-day clean-up removes it. A retry that keeps failing dies after its 8
tries, about 2 hours, and raises a `dbl_unknown` Review: the Domain can't
become Verified until a person looks at it.

Spamhaus refuses queries that come through public resolvers, so in
production the server's resolver, from `/etc/resolv.conf`, must be one on
the server itself. The resolver's own logs are always off, whatever
`RUST_LOG` says: they name each query, and a query carries the key.

**The domain's age.** Sign-up queues an `rdap-age` job. It looks up the
domain a registry holds: the registered domain under the ICANN part of the
public suffix list, so `github.io` for `joel.github.io`. It finds the
registry's RDAP server in IANA's list (`https://data.iana.org/rdap/dns.json`,
kept in memory for 24 hours), and reads the registration date from the
domain's record.

| What the registry says | What happens |
| --- | --- |
| Registered 30 days ago or more | Nothing. |
| Registered less than 30 days ago | A `new_domain` Review. |
| No RDAP server for the domain, no record of it, or no registration date | An `age_unknown` Review, straight away. So does a Domain that is itself a public suffix, from before those were refused. |
| A timeout or a server error | The job is tried again, and raises `age_unknown` only once it is dead. |

A Domain with either of these Reviews can still become Verified. From M2,
they hold sending.

## Settings

| Variable | What |
| --- | --- |
| `POSTHOUSE_DQS_KEY` | Spamhaus's Data Query Service key, from Secret Manager. The server refuses to start without it or `POSTHOUSE_DBL_SERVER`, and with both. |
| `POSTHOUSE_DBL_SERVER` | In place of Spamhaus, a DNS server with a fake blocklist at `dbl.posthouse.test`, such as the local stack's `127.0.0.1:5354`. |
| `POSTHOUSE_RDAP` | `registries` (the default) or `stand-in`, the local stack's stand-in for the registries. |

`bin/dev serve` sets `POSTHOUSE_DBL_SERVER` and `POSTHOUSE_RDAP=stand-in`.

## Trying each check by hand

Start the stack with `bin/dev up` and the server with `bin/dev serve`, then
sign up at `https://posthouse.localhost/sign-up` with an address at one of
these names. Any other name is clean, and was registered long ago.

The blocklist is CoreDNS, serving `infra/local/coredns/dbl.zone`:

| Name | What happens |
| --- | --- |
| `dbl-spam.test`, `dbl-phish.test`, `dbl-malware.test`, `dbl-botnet.test` | Refused. So is a name under one, such as `mail.dbl-spam.test`, through its registered domain. |
| `dbl-abused.test` | Signs up, with a `dbl_abused` Review. |
| `dbl-fails.test` | The lookup fails: signs up, and `dbl-lookup` retries it every so often, raising `dbl_unknown` once it is dead. |
| `dbl-error.test` | Spamhaus's answer for an error: the same as a failed lookup. |

To see a retry find a listing, sign up at `dbl-error.test`, then change its
answer in `dbl.zone` to `127.0.1.2` and raise the serial on the SOA line.
CoreDNS picks the change up within 2 seconds, and the next retry raises a
`dbl_listed` Review. Put the file back afterwards.

The registries' stand-in answers for these:

| Name | What happens |
| --- | --- |
| `rdap-young.test` | Registered 3 days ago: a `new_domain` Review. |
| `rdap-no-date.test` | No registration date: an `age_unknown` Review. |
| `rdap-no-server.test` | No RDAP server: an `age_unknown` Review. |
| `rdap-fails.test` | The server always fails: the job is tried again, and raises `age_unknown` once it is dead. |

A failing job waits longer after each try, up to an hour, so to get to its
last try without waiting:

```sql
UPDATE jobs SET attempts = 7, run_at = now() WHERE kind IN ('dbl-lookup', 'rdap-age');
```

## Reading Reviews

`domain_reviews` has one row per Review, and is audited:

| Column | What |
| --- | --- |
| `domain_id`, `workspace_id` | The Domain, and the Workspace it belongs to. |
| `reason` | `dbl_abused`, `dbl_listed`, `dbl_unknown`, `new_domain` or `age_unknown`. |
| `details` | What the check found, such as the listing or the registration date. |
| `raised_at` | When. |

Each Review raised is also logged as a warning, "a domain needs a review".

### The latest Reviews

```sql
SELECT r.raised_at, d.name, d.stage, r.reason, r.details
FROM domain_reviews r
JOIN domains d ON d.id = r.domain_id
ORDER BY r.raised_at DESC
LIMIT 50;
```

### Domains waiting for a clean blocklist lookup

```sql
SELECT d.name, d.created_at, j.attempts, j.last_error, j.dead_at
FROM domains d
LEFT JOIN jobs j ON j.key = 'dbl-lookup:' || d.id
WHERE d.dbl_clean_at IS NULL
ORDER BY d.created_at;
```
