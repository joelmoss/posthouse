# Build plan

Posthouse gets built in milestones that each end in something Joel uses: first
sign-up plus receiving and reading mail on the Mac (M1), then sending (M2),
then a private beta. The what and why of the system live in the
[architecture](architecture.md); this document is the order of work and what
"done" means.

**Working assumptions**

| Topic | Decision |
| --- | --- |
| Team and pace | Solo and part-time; Claude writes the code. No beta deadline: milestones are ordered, not dated. |
| Specs | The sync protocol is specced before any M1 code. Database designs take shape in code, each decision recorded as a short [ADR](adr/). |
| Servers | A new Hetzner Cloud server for M1, set up from scratch by Ansible. The mail edge stays on cloud servers for good; the backend may move to dedicated hardware later. |
| Storage | Postgres on our own server; messages and attachments in Hetzner Object Storage. |
| Durability | Until beta, at most a few minutes of mail may be lost. Before beta: a live standby database and every message written to two places. |
| Environments | Local (the whole stack on the Mac) and production. Staging is added before beta. |
| Alerts | Sentry (errors, uptime, scheduled check-ins) plus an outside port-25 check, alerting by email to a mailbox outside Posthouse, so alerts arrive when Posthouse is down. |
| Code | This public repository, checked by GitHub Actions ([ADR 0003](adr/0003-public-repository-and-licence.md)). |
| Sign-up | On posthouse.email only; the apps just sign in. Receive-only free trial; sending unlocks on payment. |
| Business | Pricing, terms, privacy and the company are planned separately. "Business ready" is a beta entry condition. |
| Model | Workspaces own Domains, Mailboxes and the bill; Users join Workspaces and are given access to Mailboxes. Defined in the [glossary](../GLOSSARY.md) and the [architecture](architecture.md#workspaces-mailboxes-and-addresses). |

## Milestone 1: sign up, receive and read on the Mac

M1 is done when Joel signs up on posthouse.email for a test subdomain of his
own domain, exactly as a customer would, and reads mail sent to it in the new
Mac app. It proves the whole receive, store, sync and read path, plus sign-up,
without touching his real mail.

**In scope:** sign-up without payment, one test domain, inbound mail, the sync
protocol, the Mac app reading mail. **Not in M1:** sending from the app,
payment, the iPhone app, search, import, actions such as archive and labels.

**Work, in order**

1. **Repo and local stack.** Set up the repository in the layout from the
   architecture. One command starts Postgres, Postfix, Rspamd and an S3
   stand-in on the Mac, so every later step is built and tested locally
   first. Checks run on every push.
2. **Sync protocol spec.** Written and agreed before any server or app code:
   [`docs/specs/sync-protocol.md`](specs/sync-protocol.md). It covers:
   - the API resources and how a client signs in, gets short-lived access
     tokens and refreshes them;
   - the change log: how every change gets a version, and how a client asks
     for "changes since version N";
   - paging, first sync of a large mailbox, and what happens when a client
     falls too far behind;
   - the WebSocket nudge that tells a client to sync now;
   - the rules for actions and conflicts, written now even though actions
     arrive in M2, so the protocol doesn't change shape later.
3. **Server foundations.** The first database tables (Workspaces, Users,
   Domains, Addresses, Mailboxes, messages, the per-Mailbox change log), built
   for many of each even though M1 allows one, the API service, and sign-in: passkeys, an Argon2id-hashed password fallback, access and refresh
   tokens.
4. **Sign-up on posthouse.email.** The person enters the Address they want
   and a password, and nothing else. In one go, that creates the User, with
   the Address as their sign-in address, their Workspace, the Domain
   (Unverified), the Mailbox and the Address as its primary Address. The next
   page offers to add a passkey. Sign-up sends no mail: the new Address
   can't receive any until MX moves, so ownership is proven in step 5 by the
   TXT record.
   - A sign-in address belongs to one User. A sign-up for an address already
     taken replaces the earlier User, and the Workspace their sign-up made,
     while that Domain is still Unverified; once it is Verified, the sign-up
     is refused. An Unverified Workspace holds no mail, so nothing is lost.
   - A Workspace whose Domain is still Unverified after 14 days is deleted.
   - The website is pages rendered by the server from askama templates in
     `web/`, with a small script for passkeys and no JavaScript build step.
     A Website session is a row in Postgres named by a random token in a
     Secure, HttpOnly, SameSite=Lax cookie, lasting 30 days from the last
     visit, and forms are protected against cross-site posts.
   - There is no recovery yet: a User who forgets their password and has no
     passkey is locked out. That's acceptable while Joel is the only User;
     recovery is a beta entry condition.
5. **Domain checks.** At sign-up: the spam blocklist (Spamhaus DBL), whether
   the domain is already on Posthouse, and newly registered domains flagged
   for review. Then the TXT record that proves ownership, a page listing the
   exact MX, SPF, DKIM and DMARC records, a checker that shows each one going
   green and moves the Domain through its stages (Verified, Sending-ready,
   Receiving), and a daily recheck.
6. **Receiving mail.** Postfix on the server accepts mail only for addresses
   that exist, asking the API. Rspamd scores spam and checks SPF, DKIM and
   DMARC. Postfix hands each message to the ingest worker, which parses it,
   removes duplicates, threads it, stores the raw message in object storage
   and its details in Postgres, bumps the version and nudges connected apps.
7. **The engine.** The Rust core gets its local SQLite store, the sync client
   from the spec, and keeps tokens in the Keychain.
8. **The Mac app.** A new app, with the spike as reference: sign in with the
   same passkey (it works across the website and app through the
   posthouse.email domain), the message list in an NSTableView, the message in
   a web view, and new mail appearing live.
9. **Production.** The new server set up by Ansible, the first deploy, database
   archiving and alerts in place (see
   [Servers and running it](#servers-and-running-it)). Postgres is created with
   its `builtin` locale (`C.UTF-8`), as locally, so operating system upgrades
   can't change how text sorts under the indexes.

**Done when**

- [ ] Joel signs up for a test subdomain on posthouse.email from scratch, with
  a passkey, and every DNS record shows green.
- [ ] Mail sent from Gmail, Outlook and a mailing list to the test addresses
  appears in the Mac app within seconds, and reads correctly.
- [ ] Mail to an address that doesn't exist is refused during SMTP, and a spam
  test message (GTUBE) is refused or lands in Junk.
- [ ] With the network off, the Mac app still shows the mail it has, and
  catches up when the network returns.
- [ ] The server is deleted and rebuilt from Ansible, the database restored
  from its archive, and nothing is lost beyond the last few minutes.

## Parallel track: sending setup and warm-up

Sending is set up alongside M1, not after it, because an IP's reputation takes
weeks to build. By the time M2 adds sending to the app, the IP should have
weeks of clean history.

1. **Confirm with the host.** Port 25 open, and hosting other people's
   mailboxes allowed, in writing.
2. **A fresh reserved IP.** Create the new server with a new reserved IPv4 (a
   Primary IP) and its IPv6 range. Check the IPv4 against the blocklists
   before using it; if it's listed, swap it for another.
3. **DNS.** Point `mx1.posthousemail.net` at the new IPs, and set reverse DNS
   on both to `mx1.posthousemail.net`.
4. **Sign and publish.** Rspamd signs mail from `posthouse.email` with a
   2048-bit DKIM key. Publish SPF (including `_spf.posthousemail.net`), DMARC
   at `p=none` with reports, and MTA-STS and TLS-RPT for both domains.
5. **Register with the mailbox providers.** Google Postmaster Tools, Microsoft
   SNDS and JMRP, and Yahoo's complaint feedback loop, so problems show up
   early.
6. **Warm up with real mail.** Only mail people expect: Joel's own mail from a
   `posthouse.email` address once M1 can receive replies. Keep volume low and steady, and raise it slowly over weeks. No
   bulk or test blasts.

**Done when**

- [ ] Messages to Gmail and Outlook arrive in the inbox, with SPF, DKIM and
  DMARC all passing.
- [ ] Reverse DNS and forward DNS match for the sending IPs.
- [ ] The IPs are on no major blocklist, and Postmaster Tools shows data with
  no complaints.

## Servers and running it

M1 runs on one new Hetzner Cloud server, about 4 vCPUs and 8 GB of RAM, built
from a blank Debian install by Ansible. Before beta it splits in two: the mail
edge stays on cloud servers for good, because their reserved IPs carry the
sending reputation and can't move to dedicated hardware; the backend can move
anywhere, because it has no public mail IPs.

| Role | M1 | Before beta |
| --- | --- | --- |
| Mail edge: Postfix, Rspamd, sending IPs | On the one cloud server | Its own cloud server, plus a second one at Vultr for a second MX and more sending IPs |
| Backend: API, website, workers, Postgres | On the same server | Its own server, cloud or dedicated depending on volume, linked to the edge over a private network |
| Messages and attachments | Hetzner Object Storage | The same, also written to a second location |

**How it's run**

- **Ansible, one role per job.** Edge, backend, database and monitoring are
  separate roles from day one, so splitting them later means pointing a role
  at a new server, not rewriting it. The Rust services are single binaries run
  by systemd.
- **Deploys.** A command builds the binaries, copies them over and restarts
  each service in turn. Database changes run as migrations before the new code
  starts.
- **Secrets and private config.** Neither is ever in this repository
  ([ADR 0005](adr/0005-secrets-and-private-config.md)). Secrets (keys,
  passwords, API tokens) live in Google Secret Manager; Ansible reads them on
  Joel's Mac at deploy time and installs them on the server as root-only
  files, so no cloud credential sits on a server. Private config (spam
  thresholds, Rspamd rules, abuse limits, the inventory) lives in a private
  `posthouse-ops` repository.
- **Backups.** Postgres streams its change log (WAL) to object storage in a
  second location continuously, plus a full backup every night, so a lost
  server costs at most a few minutes of changes. Messages are already in
  object storage.
- **Restore drills.** Once a month, rebuild a throwaway server from Ansible and
  restore the latest backup into it. A backup that has never been restored
  doesn't count.
- **Monitoring.** Sentry reports errors and crashes from the server and the
  Mac app, checks that the website and API are up from outside, and expects
  regular check-ins from a script on the server that watches the mail queue
  length, disk space and the age of the last backup; a missed check-in raises
  an alert. A separate outside check watches port 25, which Sentry can't.
  Error reports are scrubbed so they never contain message content.
- **Updates.** Security updates install automatically; anything bigger goes
  through Ansible and a deploy.

## Milestone 2: send from the Mac

M2 is done when Joel writes, replies to and sends mail from the Mac app,
organises it, and works offline, all on the test domain. It lands on IPs that
have been warming up since early M1. This section is an outline; it gets the
same detail as M1 when M1 is nearly done.

- **Compose and send.** Writing in an NSTextView, with the quoted original
  shown read-only in a web view underneath, as the spike recommended. Sending
  goes through the API to the delivery worker and out through Postfix, with
  retries that never send a message twice.
- **Drafts**, saved locally and synced.
- **Actions and the offline queue.** Archive, delete, mark read and labels,
  done on the device at once and synced later, using the conflict rules from
  the M1 spec.
- **Bounces and suppression.** Parse bounce notices, and stop sending to
  addresses that fail.
- **Payment.** Stripe checkout on posthouse.email, with sending unlocked on
  payment and sending limits for new Workspaces.

**Done when**

- [ ] Joel sends and replies from the Mac app; the mail reaches Gmail and
  Outlook inboxes with SPF, DKIM and DMARC passing.
- [ ] Actions taken offline apply correctly once the Mac reconnects, including
  a conflict with a change made elsewhere.
- [ ] A test Workspace can't send until it has paid.

## Later milestones and the beta

After M2, Joel's real domain moves over and Posthouse becomes his only mail;
the iPhone app and search follow, then the beta gate. Each milestone gets M1's
level of detail when the one before it is nearly done.

```mermaid
flowchart LR
  m1["M1<br/>Sign up, receive,<br/>read on Mac"] --> m2["M2<br/>Send from Mac,<br/>payment"]
  m2 --> m3["M3<br/>Real domain<br/>switch-over"]
  m3 --> m4["M4<br/>iPhone app"]
  m4 --> m5["M5<br/>Search, snooze,<br/>send-later"]
  m5 --> beta{{"Private beta<br/>entry conditions"}}
  warm["Sending setup and IP warm-up"] -.->|in parallel from M1| m2
```

- **M3: real domain switch-over.** The staged switch-over from the
  architecture for Joel's own domain: import old mail (IMAP with app
  passwords, or an mbox file), keep fetching new mail, then move MX last.
  Posthouse becomes his daily mail.
- **M4: iPhone app.** Built on the shared engine, with silent-push sync,
  background tasks and a storage budget.
- **M5: search and time features.** Search on the device and the server,
  snooze, send-later and reminders.

**Beta entry conditions**

- [ ] A live standby database, and every message written to two places.
- [ ] A staging environment, and the edge and backend on separate servers,
  with a second MX at Vultr.
- [ ] Abuse controls: sending limits, outbound spam scoring, automatic holds,
  and `abuse@` and `postmaster@` read by a person.
- [ ] Import and switch-over work for someone who isn't Joel.
- [ ] A way back in for a User who can't sign in: a recovery address, and
  perhaps a phone number or other ways.
- [ ] A restore drill passed within the last month.
- [ ] Business ready: prices, terms, privacy policy, data-processing agreement
  and the company.

## Decisions and open questions

Each item is listed under the first milestone that needs it.

**M1, decided**

| Question | Decision |
| --- | --- |
| Test domain | A subdomain of Joel's own domain, the one that moves over in M3 |
| DNS for posthouse.email and posthousemail.net | Cloudflare, records kept as code; mail records DNS-only |
| Monitoring | Sentry, plus an outside port-25 check |
| Where the code lives | This public GitHub repository, under [FSL-1.1-ALv2](../LICENSE.md), checked by GitHub Actions |
| Oldest macOS | macOS 26 |
| Secrets and private config | Google Secret Manager, read at deploy time; a private `posthouse-ops` repository for private config ([ADR 0005](adr/0005-secrets-and-private-config.md)) |
| The model | Workspaces, Users, Domains with stages, Mailboxes with a primary Address, Addresses; built in full, one of each in M1 ([ADR 0006](adr/0006-workspaces-own-mailboxes.md)) |
| Sync | One change log per Mailbox ([ADR 0007](adr/0007-a-change-log-per-mailbox.md)) |
| Sync protocol | [The spec](specs/sync-protocol.md); changes return each object's latest state ([ADR 0009](adr/0009-changes-return-latest-state.md)), and Devices replay the outbox over the server's state ([ADR 0010](adr/0010-outbox-replayed-over-server-state.md)) |
| Organising mail | Labels on Messages, no folders ([ADR 0008](adr/0008-labels-on-messages.md)); archiving decided with the Mac app's design |
| Unknown recipients | Refused during SMTP; catch-all later, as an opt-in Domain setting |
| Sign-up | The Address they want and a password; no recovery address and no mail sent. The Address is their sign-in address; a later sign-up replaces it while its Domain is Unverified |

**M2**

- [ ] Prices and plans; Stripe needs them.
- [ ] Trial length, and the sending limits for new Workspaces.

**Later milestones**

- [ ] How a User gets back in when they can't sign in: a recovery address, a
  phone number, or other ways. Needed before beta.

- [ ] Storage limits per plan (switch-over and import).
- [ ] Whether the iPhone list needs UICollectionView instead of SwiftUI at 100k
  messages.
- [ ] How much body and attachment storage each Device keeps by default, and
  how much metadata the iPhone keeps. The Mac keeps every Message's metadata.
- [ ] Mac distribution: the Mac App Store, or Developer ID outside it.
- [ ] Whether Apple accepts an iPhone app whose Workspaces can only be bought
  on the website.
- [ ] How archiving works, decided with the Mac app's design.
- [ ] How shared Mailboxes behave once a Workspace has several Users.

**Parked:** pricing, trial length, storage limits, Mac distribution and
in-app purchase go to the business plan; connected accounts (Google's
assessment, the push relay, a unified inbox) wait until after launch.
