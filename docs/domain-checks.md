# The domain checks

Every sign-up's Domain is checked against Spamhaus's domain blocklist, and
the age of its registered domain is looked up (build plan, step 6). What
they find that a person should look at becomes a Review, which holds the
Domain's mail until [a person decides it](#reviews). Then the records
page lists the DNS records the Domain needs, and Checks of those records
move it through its stages ([below](#the-records-page-and-its-checks)), and
becoming Verified gives it DKIM keys ([below](#dkim-keys)). The code is in
`crates/server/src/checks/`, `crates/server/src/dkim/` and
`crates/server/src/web/domains.rs`, the page for Reviews in
`crates/server/src/admin/reviews.rs`, and the tables are made in
`migrations/0006_domain_reviews.sql`, `migrations/0007_domain_records.sql`
and `migrations/0008_dkim_keys.sql`.

## How they work

Our own `posthouse.email`, which an [operator command](sending-mail.md#operator-commands) adds, goes
through all of this as a sign-up does.

**The registered domain** is the name under its public suffix, such as
`example.co.uk` for `mail.example.co.uk`. It comes from the public suffix
list built into the server by the `psl` crate, kept current by updating that
crate. A name that is itself a public suffix, such as `co.uk` or
`github.io`, is refused at sign-up.

**The blocklist.** Both the name entered and its registered domain are
looked up in Spamhaus's domain blocklist (DBL), through its Data Query
Service, as `<name>.<key>.dbl.dq.spamhaus.net`. The lookup runs during the
sign-up request, before its transaction, with a 2-second limit. It waits
for both answers, so what it finds doesn't depend on which is first. A
listing that refuses the sign-up counts even if the other lookup fails, or
has no answer in time. A name too long to look up under the zone is left to
its registered domain, since a listed domain lists every name under it.

| What the lookup finds | What happens |
| --- | --- |
| Not listed | The sign-up goes ahead, and `dbl_clean_at` is set. |
| Listed as spam, phishing, malware or botnet (`127.0.1.2` to `.6`) | The sign-up is refused, with a link to Spamhaus's page for the name. |
| Listed as an abused legitimate domain (`127.0.1.102` to `.106`) | The sign-up goes ahead, `dbl_clean_at` is set, and a `dbl_abused` Review is raised. |
| No answer in time, a DNS failure, or any other answer, such as Spamhaus's `127.255.255.x` errors | The sign-up goes ahead, and a `dbl-lookup` job retries the lookup. |

Until `dbl_clean_at` is set, the Domain can't become Verified: a check on `domains` refuses it. If
the retry finds a spam, phishing, malware or botnet listing, the Domain gets a `dbl_listed` Review
and isn't Verified unless a person [clears it](#deciding-one), so the 14-day clean-up removes it. A
retry that keeps failing dies after its 8 tries, about 2 hours, and raises a `dbl_unknown` Review
for a person to look at. Each Check of the Domain's records looks the blocklist up again while it
has had no clean answer, so the Domain becomes Verified only once one comes, or a person clears the
Review.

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

A Domain with either of these Reviews can still become Verified, but can't
send until they are cleared.

## Settings

| Variable | What |
| --- | --- |
| `POSTHOUSE_DQS_KEY` | Spamhaus's Data Query Service key, from Secret Manager. The server refuses to start without it or `POSTHOUSE_DBL_SERVER`, and with both. |
| `POSTHOUSE_DBL_SERVER` | In place of Spamhaus, a DNS server with a fake blocklist at `dbl.posthouse.test`, such as the local stack's `127.0.0.1:5354`. |
| `POSTHOUSE_RDAP` | `registries` (the default) or `stand-in`, the local stack's stand-in for the registries. |
| `POSTHOUSE_CHECKER_DNS` | A DNS server, such as the local stack's `127.0.0.1:5354`, that every Check asks in place of each domain's own nameservers. Unset in production. |
| `POSTHOUSE_MASTER_KEY` | The master key DKIM private keys are encrypted with, from Secret Manager: `<version>:<base64 of 32 random bytes>`, such as `1:…`. The server refuses to start without it. |
| `POSTHOUSE_CLOUDFLARE_TOKEN`, `POSTHOUSE_CLOUDFLARE_ZONE_ID` | A Cloudflare API token that can only edit DNS in `posthousemail.net`, from Secret Manager, and that zone's ID. DKIM keys are published with them. The server refuses to start without both, unless `POSTHOUSE_DKIM_PUBLISH` is set. |
| `POSTHOUSE_DKIM_PUBLISH` | `log`: DKIM keys are only logged, never published. Refused alongside Cloudflare's settings. |

`bin/dev serve` sets `POSTHOUSE_DBL_SERVER`, `POSTHOUSE_RDAP=stand-in`,
`POSTHOUSE_CHECKER_DNS`, `POSTHOUSE_DKIM_PUBLISH=log`, and a fixed
`POSTHOUSE_MASTER_KEY` that is no secret, the one tests use too. (The server
isn't in the local stack's `compose.yml`, so that is where its settings
are.)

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

## The records page and its Checks

After sign-up and the passkey page, a person lands on their Domain's
records page, at `/domains/<id>`; the home page links each Domain to it.
Only the members of the Domain's Workspace can open it. It lists every
record at once, each with copy buttons, and shows each as found, not found,
needing a fix (with what was found and what is wrong), or couldn't check:

| Record | Where | What is right |
| --- | --- | --- |
| Ownership record | TXT at `_posthouse.<domain>` | `posthouse-verification=<token>`, the token the Domain's own: 128 random bits. Needed once ([ADR 0014](adr/0014-verified-is-the-floor.md)). |
| SPF | TXT at `<domain>` | One SPF record that includes `_spf.posthousemail.net` with no `-`, `~` or `?` in front, before any `all`, and needs at most 10 DNS lookups with everything it includes. If the domain has one, the page suggests it with ours added. |
| DKIM | CNAMEs at `ph1._domainkey.<domain>` and `ph2._domainkey.<domain>` | Each points at `ph1.<domain id>.dkim.posthousemail.net` or `ph2.…`, where [its key](#dkim-keys) is published. Each shows its own state. "Available once the domain is verified" until then, and "being prepared" until the keys are published; only then are they checked, showing "Checking" until the first Check that asks for them. |
| DMARC | TXT at `_dmarc.<domain>` | One valid record, with a policy. On a subdomain, the registered domain's record counts, shown as "inherited from example.com". |
| MX | MX at `<domain>` | Exactly `10 mx1.posthousemail.net` and `20 mx2.posthousemail.net`. |

**A Check** finds the domain's nameservers through the server's resolver:
those of the closest name above it, up to its registered domain, that has
its own, never through a CNAME. It asks up to 4 of their addresses directly,
with no recursion and no cache, and takes the first answer. A TXT record
kept at another domain behind a CNAME, as hosted DMARC services do, is
followed through the resolver. Addresses that aren't public
(loopback, private, shared, link-local, documentation and the like) are
never asked; a domain whose nameservers are only at those couldn't be
checked. Each query has 2 seconds, and the whole Check 8. The domains an
SPF record includes are looked up through the resolver, since they are
other domains.

**Stages.** A Check moves the Domain to the highest stage whose records,
and those of every stage before it, are right:

| Stage | Needs |
| --- | --- |
| Verified | The Ownership record, a clean blocklist lookup (`dbl_clean_at`), and no `dbl_listed` Review that isn't [cleared](#deciding-one), not even one this Check opens. |
| Sending-ready | SPF, both DKIM CNAMEs, and DMARC. So a Domain is never Sending-ready before its keys are published. |
| Receiving | MX. |

If another Workspace proves the name first, the unique index on proven
names decides, and the Domain's page says "This domain has been verified by
another Workspace". It is then never checked again. Nor is an Unverified Domain
with a `dbl_listed` Review, whose page says the blocklist lists it, unless a
person clears that. A Domain past Unverified goes on being checked, whatever
Reviews it has.

**Dropping back.** After 3 background Checks in a row with a clear
failure, a record a stage needs missing or wrong, or the domain gone, the
Domain drops to the
highest stage still right, never below Verified. A Check that couldn't
reach the nameservers doesn't count, but 7 days of only those drop it too.
Nor do the DKIM CNAMEs count as a clear failure until 14 days after the
keys were published: Domains already past Sending-ready when DKIM joined
it had none to add, and get that long to. Until then they keep such a
Domain at Sending-ready, though it can drop from Receiving to there; they
never lift a Domain to Sending-ready.
A lookup beyond the nameservers that fails, such as a domain an SPF record
includes, counts as neither.
A drop is logged as a warning, "a domain dropped back a stage", and shown
on the home page and the records page until the Domain climbs again.
Only the `domain-check` job's Checks can drop a Domain. The website's
Checks can move it up and show what they found, but leave the count of
failures and the 7 days alone: a page left open re-checks every 15
seconds, and would otherwise drop a Domain within a minute of a DNS change
in flight.

**When Checks run.**

- On loading the page, unless the latest result is less than a minute old.
- On "Check now", at most once every 10 seconds per Domain. Pressed
  sooner, it shows the latest result, saying that was too soon to check
  again. The page's script presses it every 15 seconds while any record
  isn't found, and swaps in the new records.
- In the background, by a `domain-check` job per Domain, which queues its
  own next run: hourly for 7 days after the Domain was added or last
  changed stage, then daily. A stage change from the website brings the
  next one within the hour.

The first Check each day also looks the domain up in the blocklist again.
A listing then opens a Review, `dbl_listed` or `dbl_abused`, which holds the
Domain's mail. [Not each day](#one-review-for-one-listing), though, while the
same listing lasts.

**What is kept.** On `domains`: the latest result as JSON (`last_check`),
`checked_at`, `failures_in_a_row`, `unreachable_since`, `dbl_checked_at`,
`dbl_unlisted_at`, `stage_changed_at`, `dropped_from` and `dropped_at`. All are bookkeeping, so
only stage changes reach the audit trail.

### Trying the records page by hand

`bin/dev serve` sends every Check to the local stack's CoreDNS, which
serves `infra/local/coredns/records.zone`. Any name not in it doesn't
exist, so its records all show as not found.

| Sign up at | What happens |
| --- | --- |
| `records-ready.test` | Every record but the Ownership record and the DKIM CNAMEs is right. Add the Ownership record, and one Check makes the Domain Verified; add the CNAMEs once its keys show, and one more takes it to Receiving. |
| `mail.records-ready.test` | A subdomain: DMARC is inherited from `records-ready.test`. |
| `records-wrong.test` | SPF lacks our include and needs too many lookups, MX is someone else's, and the Ownership record has the wrong code. |

The DKIM CNAMEs name the Domain's ID, so they can't be in the zone in
advance: once the domain is Verified and its keys show, copy them from the
page too. Without them, `records-ready.test` stops at Verified.

To add a Domain's Ownership record, copy its value from the records page
into `records.zone`, such as

```
_posthouse.records-ready.test. IN TXT "posthouse-verification=<the token>"
ph1._domainkey.records-ready.test. IN CNAME ph1.<the domain id>.dkim.posthousemail.net.
ph2._domainkey.records-ready.test. IN CNAME ph2.<the domain id>.dkim.posthousemail.net.
```

raise the serial on the SOA line, and press "Check now". CoreDNS picks the
change up within 2 seconds.

To see a Domain drop back, remove its records from the zone, then run its
background Check three times:

```sql
UPDATE jobs SET run_at = now() WHERE kind = 'domain-check';
```

### Domains and their latest Check

```sql
SELECT name, stage, checked_at, failures_in_a_row, unreachable_since,
       dropped_from, last_check
FROM domains
ORDER BY checked_at DESC NULLS LAST;
```

## DKIM keys

Each Domain gets two 2048-bit RSA keys when it becomes Verified: `ph1`
signs, and `ph2` is the next key, already published for the first rotation.
The server signs with it itself ([Signing](sending-mail.md#signing)), so no
private key is ever given to Rspamd, or written to a file or a log.

- **Made by a job.** The Check that makes a Domain Verified queues a
  `dkim-publish` job, so making keys never holds up a request. The job makes
  the keys if the Domain has none, publishes them, then stores them, and
  brings the Domain's `domain-check` forward to now, so it is checked
  straight away. If publishing fails, the job rolls back, and its next try
  makes new keys, which is harmless: publishing replaces whatever a name
  held. A Domain deleted before the keys are stored has both its records
  removed, since a try may have published one. Domains already past
  Unverified got the job from the migration, and the hourly clean-up queues
  it for any Domain past Unverified left without keys or a job.
- **Kept encrypted.** `dkim_keys` holds each public key, as its DKIM
  record's `p=`, and the private key as PKCS#8, encrypted with AES-256-GCM
  under the master key, with its nonce and the master key's version, so the
  master key can be rotated later. The Domain's ID and the selector are
  bound into the encryption, so a key moved to another row won't decrypt.
  The audit trail shows the private key only as `"[secret]"`.
- **Published** as a TXT record, `v=DKIM1; k=rsa; p=<key>`, at
  `<selector>.<domain id>.dkim.posthousemail.net`, through Cloudflare's API,
  sent as quoted strings of at most 255 bytes. Locally they are only
  logged, as "would publish a DKIM key".
- **Removed** when a key is deleted, with its Domain or on its own, even by
  hand in SQL: a trigger on `dkim_keys` queues a `dkim-unpublish` job for
  its record. One that dies is queued again a day later.
- Keys are made with the pure-Rust `rsa` crate. Its known timing weakness
  (RUSTSEC-2023-0071) is in decrypting and signing, which it isn't used for:
  the server signs with AWS-LC, through the `mail-auth` crate.

### A Domain's keys

```sql
SELECT d.name, k.selector, k.master_key_version, k.created_at,
       k.selector || '.' || d.id || '.dkim.posthousemail.net' AS published_at
FROM dkim_keys k
JOIN domains d ON d.id = k.domain_id
ORDER BY d.name, k.selector;
```

### Verified Domains still waiting for their keys

```sql
SELECT d.name, d.stage, j.attempts, j.last_error, j.run_at, j.dead_at
FROM domains d
LEFT JOIN jobs j ON j.key = 'dkim-publish:' || d.id
WHERE d.stage <> 'unverified'
  AND NOT EXISTS (SELECT 1 FROM dkim_keys k WHERE k.domain_id = d.id);
```

## Reviews

A Review is open until a person decides it, and stops its Domain sending until it is cleared:

| Its Domain has | The Domain is | New sends | Waiting Deliveries |
| --- | --- | --- | --- |
| An open Review, and none decided against | In review | Refused, as `domain-in-review` | [Held](sending-mail.md#how-long-it-is-tried-for) |
| Any decided against | Refused | Refused, as `domain-refused` | Fail, and [their senders are told](sending-mail.md#telling-the-sender) |
| Only cleared ones, or none | Neither | Go | Go |

Receiving mail and syncing carry on whatever Reviews there are, and so do the Checks, but for
[an Unverified Domain that is listed](#the-records-page-and-its-checks).

**The Domain's page on the website says so.** While it is in review, the page says that we are
looking at it, that its mail is held until that is done, and to write to postmaster@posthouse.email
if it takes long. Once it is refused, the page says that it can't send mail with Posthouse, and to
write there if that is wrong. Neither says what was found.

**Joel is emailed when a Review stops mail.** Each Review that opens is logged as "a domain needs a
review". On a Domain that is Sending-ready or later, that is an error, which Sentry emails him
about. On any other, which can't send yet, it is a warning, which it doesn't. If such a Domain
becomes Sending-ready with a Review still open, an error then says "a domain that is ready to send
is in review, so its mail is held". He is told once of each Review, which `alerted_at` records, and
each is [an issue of its own](../crates/server/src/report.rs) in Sentry. He is told of one that was
open before this was deployed at its Domain's next Check.

### Deciding one

Open `https://<the server's tailnet name>:8443/reviews` from a device signed in to Tailscale as
someone allowed in ([ADR 0029](adr/0029-admin-pages-behind-tailscale-serve.md)). With
`bin/dev serve` running, `bin/dev admin` serves the same page at http://localhost:8091/reviews. The
open Reviews come first, the oldest at the top, and then those decided, the latest at the top. Each
open one says what was found, and how many of the Domain's Deliveries wait. Nothing about a message
is shown.

Either decision needs a reason, which the [audit trail](audit-trail.md) keeps with who gave it:

- **Clearing it** lets the Domain send again, once no other Review holds it. Its waiting Deliveries
  go at once, unless [something else holds them](sending-mail.md#how-long-it-is-tried-for). It can't
  be opened again.
- **Deciding against the Domain** fails its waiting Deliveries for good. What Postfix has already,
  or may have, can't be called back. A person can be wrong, so the Review can still be cleared, and
  the Domain can send again. The Deliveries that failed don't come back.

**A decision is about what the page showed.** If the Review has been decided since the page was
opened, nothing is changed, and the page says what was done, by whom and why. So a page left open
can't undo what somebody else decided. Clearing one that was decided against takes a page that shows
that it was.

**Clearing a `dbl_listed` or `dbl_unknown` Review can let the Domain become Verified.** If no
blocklist lookup of the Domain has been clean yet, clearing it stands in for one, and sets
`dbl_clean_at`. Otherwise the Domain could never be Verified, or the Review would come back at the
next Check. The Domain's next Check is then due at once. If it has another `dbl_listed` Review that
isn't cleared, that one still stops it. The page says which before it is pressed.

### One Review for one listing

A listing often lasts for weeks, and the blocklist is looked up each day. So one that is found
again, for the same name and the same kind of listing (`Listings` in
`crates/server/src/checks/dbl.rs`), opens no second Review:

- while the first is open or decided against;
- once it has been cleared, as long as no lookup has been clean since it was raised. A lookup that
  fails isn't clean.

One that is found after a clean lookup, which `dbl_unlisted_at` records, opens another. So does one
for another name, or of another kind. A listing that goes away clears no Review: only a person does.

**What the blocklist lists stays the same however it answers.** A Review keeps every listing found
of the Domain's name and its registered domain, in one order. A listing of the registered domain
takes in the same kind of one of the name under it. If the other name's lookup failed that day,
`details` says so in `unanswered`. The same kind of listing found for that name later is then part
of the first, unless a lookup has been clean for it since.

**The other findings are raised once.** A Domain has one `dbl_unknown`, one `new_domain` and one
`age_unknown` Review at most, whatever became of it, though its job is run again. A different
finding still opens one.

### Opening one as mail is handed over

Opening a Review takes the Domain's row (`raise` in `crates/server/src/checks/reviews.rs`), and so
does [marking a Delivery](sending-mail.md#handing-it-to-postfix) as handing over, which looks for a
Review only once it has it. So one of the two always comes first, and once a Review is committed,
nothing more is handed over. The top of that file says in which order everything else is locked.

### What is kept

`domain_reviews` has one row per Review, and is audited:

| Column | What |
| --- | --- |
| `domain_id`, `workspace_id` | The Domain, and the Workspace it belongs to. |
| `reason` | `dbl_abused`, `dbl_listed`, `dbl_unknown`, `new_domain` or `age_unknown`. |
| `details` | What the check found, such as the listings or the registration date. |
| `raised_at` | When. |
| `state`, `decided_at` | `open`, `cleared` or `decided_against`, and when it was last decided. |
| `alerted_at` | When Joel was told that it holds mail. It is bookkeeping, so setting it isn't audited. |

Those from before Reviews could be decided are open.

### Domains waiting for a clean blocklist lookup

```sql
SELECT d.name, d.created_at, j.attempts, j.last_error, j.dead_at
FROM domains d
LEFT JOIN jobs j ON j.key = 'dbl-lookup:' || d.id
WHERE d.dbl_clean_at IS NULL
ORDER BY d.created_at;
```
