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
| Durability | Until beta, at most a few minutes of mail may be lost. Before beta: a live standby database, every message written to two places, and [off-site backups](#off-site-backups) of all data. |
| Resilience | Every part must survive failures, or be recoverable from them, without losing mail in silence or sending it twice. Each step says what happens when its part crashes, loses its network, or is restored from a backup, and tests it. A loss we accept for now is written down, with the milestone that ends it. |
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
4. **Sign-up on posthouse.email.** The person enters their name, the Address
   they want and a password, and nothing else. In one go, that creates the
   User, with the Address as their sign-in address, their Workspace, the
   Domain (Unverified), the Mailbox, with
   [that name](sending-mail.md#the-name-in-from), and the Address as its
   primary Address. The next
   page offers to add a passkey. Sign-up sends no mail: the new Address
   can't receive any until MX moves, so ownership is proven in step 6 by the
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
5. **Audit trail.** Every create, update and delete of a Workspace's people
   and setup is recorded, with who did it, for security and support. Built
   before the domain checks, so every table they add is audited from the
   start.
   - **What is audited.** Workspaces, members, Users, passkeys, Devices,
     Domains (stage changes included), Addresses, Mailboxes and Mailbox
     access. Mail is not: Messages, Threads, Labels and Flags already have
     the change log, Trash and deletion markers. Nor are short-lived rows:
     sign-in challenges, tokens, Website sessions and jobs. Instead the code
     records the events that matter: sign-in, sign-out, a Device added or
     revoked, a Website session started or ended. A failed sign-in is
     recorded only against a real User's sign-in address, so addresses
     strangers type are never kept.
   - **How.** A Postgres trigger on each audited table writes the entry, so
     migrations and manual fixes are caught too
     ([ADR 0015](adr/0015-audit-by-trigger.md)). Every transaction names who
     is acting with `SET LOCAL posthouse.actor`, and the trigger refuses a
     write that doesn't: a User with the Device or Website session the
     request came through, `sign-up` with its IP, `job` with the job's kind
     and ID, `clean-up`, `migration`, or `operator` with a reason.
   - **Each entry** holds when, who, the Workspace, the table and row, the
     action, and the changed fields before and after, plus the IP and user
     agent when a request made it. Secret columns (password and token
     hashes, DKIM private keys) are only ever marked "changed". Each table
     lists its bookkeeping columns, such as a Domain's last check time, and
     an update that changes only those writes no entry.
   - **New tables.** A test fails for any table that has no audit trigger
     and isn't on the list of exempt tables, each with its reason.
   - **Kept 12 months,** past the deletion of the User or Workspace it is
     about ([ADR 0016](adr/0016-audit-entries-kept-12-months.md)). The server's
     role can only add and read entries. Entries are kept in month partitions,
     which the hourly clean-up drops once they are 12 months old, through a
     separate `posthouse_audit_prune` role. That role owns the audit table
     and is used for nothing else. Like every database role, it signs in by
     peer authentication, with no password.
   - **Reading it** in M1 is by SQL on the server, with the usual queries in
     [`docs/audit-trail.md`](audit-trail.md). An admin page comes with M2's
     review page.
6. **Domain checks.** At sign-up: the spam blocklist, whether the domain is
   already on Posthouse, and newly registered domains flagged for review.
   Then the Ownership record, a page listing the exact records to add, a
   checker that shows each one going green and moves the Domain through its
   stages, and a daily recheck. These checks also bring the server its job
   queue. Step 6 is built in four pull requests, in order: the job queue,
   the checks at sign-up, the records page and its checker, and DKIM keys.
   Problems are logged through `tracing`, and #14 sends the warnings and
   errors logged here to Sentry (see "Monitoring"), and records the
   heartbeats that let the watch script catch a stalled queue.
   - **The blocklist.** Spamhaus's domain blocklist (DBL), through its Data
     Query Service with a free account's key, kept in Secret Manager. Both
     the name entered and its registered domain are looked up, so
     `test.example.com` and `example.com`. A listing as spam, phishing,
     malware or botnet refuses the sign-up, saying "We can't accept
     example.com because it's on Spamhaus's domain blocklist", with a link to
     Spamhaus's lookup page. A listing as an abused legitimate domain is let
     through and flagged for review. If the lookup fails, the sign-up goes
     ahead, a job retries the lookup, and the Domain can't become Verified
     until a lookup comes back clean.
   - **Newly registered domains.** The registered domain's age comes from its
     registry's RDAP record, found through the public suffix list, looked up
     by a job queued at sign-up, so a slow registry never holds up the
     sign-up. A domain
     younger than 30 days, or whose age the registry won't say, is flagged
     for review. It can still sign up and become Verified; the flag holds
     sending, from M2.
   - **Reviews in M1.** There is no admin page yet. Each flag is a Domain
     review, kept in a table of its own, audited, and logged as a warning.
   - **One name in several Workspaces.** Each Unverified Domain has its own
     Ownership record, and the first Workspace to prove ownership wins. The
     others' records pages then say "This domain has been verified by another
     Workspace", and the 14-day clean-up removes them. A domain and its
     subdomain are separate Domains, which different Workspaces can prove.
   - **The Ownership record.** A TXT record at `_posthouse.<domain>` with the
     value `posthouse-verification=<token>`, the token random (128 bits) and
     the Domain's own. It is needed once: Verified is the lowest stage a
     proven Domain can drop back to ([ADR 0014](adr/0014-verified-is-the-floor.md)).
   - **MX.** `10 mx1.posthousemail.net` and `20 mx2.posthousemail.net`,
     asked for now so customers never have to add `mx2` later. Until a
     second MX host exists, `mx2` points at the same server. The Domain is
     Receiving only when its MX records are exactly ours.
   - **DKIM.** Each Domain gets two 2048-bit RSA keys when it becomes
     Verified, not before. The customer adds CNAMEs from
     `ph1._domainkey.<domain>` and `ph2._domainkey.<domain>` to
     `ph1.<domain id>.dkim.posthousemail.net` and `ph2.<…>`. The server
     publishes the keys there through the Cloudflare API, with a token that
     can only edit DNS in that zone, kept in Secret Manager, and removes them
     when the Domain is deleted. `ph1` signs, and `ph2` is the next key,
     already published for the first rotation. The private keys are kept in
     Postgres, encrypted with a master key from Secret Manager; how Rspamd
     reads them is decided in M2.
   - **Sending-ready** needs SPF that includes `_spf.posthousemail.net`, both
     DKIM CNAMEs, and any valid DMARC record. On a subdomain, the parent's
     DMARC record counts, shown as "inherited from example.com". Where there
     is none, the page suggests `v=DMARC1; p=none`, with no report addresses
     yet. MTA-STS and TLS-RPT wait until after M1.
   - **The records page.** You land on it after sign-up and the passkey page,
     and the home page links each Domain to it. All records show at once:
     the Ownership record, marked "add this first"; then SPF, DKIM and DMARC;
     then MX, in a section of its own, "When you're ready for mail to arrive
     here". Each has a copy button and shows green (found and right), red
     (missing) or amber (found but wrong, with what we found and what is
     wrong, including SPF over its 10-lookup limit). The DKIM records read
     "available once the domain is verified" until the keys exist. There are
     no steps for particular DNS providers and no Domain Connect yet, and no
     page to add or remove a Domain: in M1, sign-up makes the only one.
   - **The checker.** It asks the domain's own authoritative nameservers,
     with no cache, so a record added a minute ago is found. Nameservers at
     loopback, private, link-local or other non-public addresses are never
     asked; a domain with only those gets "couldn't check". A check moves the
     Domain to the highest stage whose records, and every earlier stage's,
     are right, which can be several stages at once. Stages stay in order: a
     Verified Domain whose MX already points at us shows MX green but stays
     Verified.
   - **When checks run.** On loading the records page, reusing a result less
     than a minute old, and on "Check now", at most once every 10 seconds per
     Domain. In the background, a Domain is checked hourly for 7 days after it
     was added or last changed stage, then daily. When a Domain's DKIM keys
     are published, it is checked straight away.
   - **The daily recheck** also looks the domain up in the DBL again. A
     listing found then is only logged as a warning in M1; from M2 it holds
     the Domain's sending. A Domain drops back a stage after 3 checks in a row
     with a clear failure: a record missing or wrong, or the domain gone.
     "Couldn't check" doesn't count, except that 7 days of it in a row also
     drops the Domain back, since an expired domain often looks like that. In
     M1 the Workspace is told on the home page and the records page, and
     the drop is logged as a warning; email notices come once system mail
     exists.
   - **The job queue.** The Scheduler from the architecture, built first,
     in its own pull request
     ([ADR 0017](adr/0017-a-job-runs-inside-the-transaction-that-claims-it.md)):
     - a `jobs` table in Postgres: the kind, a JSON payload, a key, when it
       runs, its attempts and the last error. A key is unique among pending
       jobs, so queueing a job whose key is already pending does nothing,
       such as one `domain-check:<id>` per Domain;
     - 4 workers, tokio tasks in the server binary, look for due jobs every
       second. A worker takes a job with `FOR UPDATE SKIP LOCKED` and runs
       it inside that same transaction, so a crash releases the job to run
       again, and a failed job's writes roll back;
     - a finished job deletes its own row, before any follow-up it queues,
       in the same transaction;
     - a failed job records its attempt and error in a separate transaction
       and retries after 1 minute, the wait doubling up to 1 hour. After 8
       attempts it is dead and logged as an error, and the hourly clean-up
       deletes it 30 days later. The clean-up itself stays as it is;
     - on shutdown, workers finish their current job and stop;
     - tests run due jobs by calling a function, not through the workers.

     Checking a Domain is a job that queues its own next run, and publishing
     DKIM keys is a job, so a slow Cloudflare never holds up a request. Until
     the admin pages arrive in M2, the queue is read with SQL on the server,
     with the usual queries in [`docs/job-queue.md`](job-queue.md).
   - **Locally and in tests.** DNS lookups and key publishing each sit behind
     their own seam, with in-memory stand-ins in tests. The local stack adds
     CoreDNS with an editable zone file, and a setting sends every checker
     query to it; publishing keys locally only logs them.
   - **The audit trail** (step 5) covers each new table from the start:
     - each job acts as `job: <kind> <id>`, through a new `Actor::Job`; the
       database already accepts that form;
     - a table that holds DKIM private keys lists those columns as secret in
       its audit trigger;
     - a test fails if any column on a list of known secret columns is
       copied into an entry as anything but `"[secret]"`.
7. **Receiving mail.** Postfix on the server accepts mail only for addresses
   that exist, asking the server. Rspamd scores spam and checks SPF, DKIM and
   DMARC. Postfix hands each message to the ingest worker, which parses it,
   removes duplicates, threads it, stores the raw message in object storage
   and its details in Postgres, bumps the version and nudges connected apps.
   Each pull request adds its part of `docs/receiving-mail.md`, which says
   how it works. Step 7 is built in five pull requests, in order:
   - **`mime`.** Parsing, subject and threading keys, the snippet and the
     attachment list, as pure code with no I/O, built on the `mail-parser`
     crate. A message that won't parse is still stored, with whatever
     fields could be read.
   - **Storage.** Each Workspace gets its own key, wrapped by the master key
     and made when it first receives mail. Raw messages are encrypted in
     chunks under hidden names ([ADR 0018](adr/0018-stored-mail-encrypted-per-workspace.md)),
     and Devices download them with `GET /raw/{hash}` and
     `/raw/{hash}/parts/{part}`, both with Range requests.
   - **Address lookup.** Postfix asks the server, through a socketmap,
     whether each recipient exists. Mail is taken for Addresses at Domains
     that are Verified or later; an unknown Address at one of them gets
     `550 5.1.1`, and any other domain is refused as relaying. Addresses
     can't contain a `+`, and `joel+anything@` goes to `joel@`
     ([ADR 0019](adr/0019-no-plus-in-addresses.md)). Locally, Postfix stops
     taking every address at `posthouse.test`, but still delivers into its
     Maildir until ingest replaces it.
   - **Ingest.** An LMTP listener in the server answers 250 for a recipient
     only once its message is in object storage and committed in Postgres,
     and 451 on any failure, so Postfix retries. Copies merge per Mailbox,
     each Workspace gets its own copy, and the Addresses a message was
     delivered to are recorded on it. Threads follow `References` and
     `In-Reply-To`, split on a new subject, and merge when a parent
     arrives late. Mail Rspamd marks as spam, or that fails DMARC under
     `p=quarantine`, gets Junk instead of Inbox; mail failing under
     `p=reject` is refused. Rspamd removes incoming copies of its own
     headers. Its writes are made as a new `ingest` actor.
   - **Live.** The `/v1/live` WebSocket, fed by Postgres `NOTIFY` on commit.
     Silent pushes wait for the iPhone app.
8. **The engine.** The Rust core gets its local SQLite store, the sync client
   from the spec, the live connection, bodies and the sanitiser, and the
   bridge to Swift. Outbox, search, attachment downloads and the storage
   budget wait for later milestones. Each pull request adds its part of
   `docs/engine.md`, which says how it works and how an app drives it. Step 8
   is built in six pull requests; the store and the sanitiser can start at
   once:
   - **The store.** SQLite through `rusqlite` with its bundled SQLite, in
     plain SQL, with an ADR for why the engine differs from the server's
     sqlx. One writer thread and a pool of readers, so the app's reads never
     wait on sync. Messages and Labels are kept by the higher-version rule,
     and deletion markers remove them. A threads table is updated as each
     Message is applied. The list shows Threads: a View is one Label of one
     Mailbox, holding every Thread in which any Message carries that Label,
     sorted by the newest `received_at` among those Messages, and each row
     describes the whole Thread. Migrations are numbered and tracked by
     `PRAGMA user_version`; until M2, a store at a version the engine doesn't
     know is wiped and synced again, since it holds nothing the server
     lacks. The store isn't encrypted: it lives in the app's sandbox
     container, under FileVault.
   - **The sync client.** HTTP through `reqwest` and rustls, on the engine's
     own tokio runtime. Sign-in is an `Auth` object with no store: it asks
     for the passkey options, which Swift shows in the system sheet, and
     finishes passkey or password sign-in with a token pair. The app keeps
     the tokens in the Keychain and passes them in; the engine hands every
     new pair to a `TokenStore` callback before it uses it. Then `/v1/me`,
     first sync, changes, Resync and backoff, as the spec says. The engine
     drives sync itself: `start()`, `stop()`, `sync_now()` and
     `network_changed()`, which resets the wait. An observer hears which
     Views changed, the sync status, and sign-out. Errors come to Swift as
     one `EngineError` enum; problems in the background show only in the
     status. On `device-revoked` the engine deletes its own data and tells
     the app, which deletes the tokens. Warnings and errors go to a logger
     callback for Sentry, and never carry mail content, addresses, subjects
     or tokens.
   - **Live.** The `/v1/live` WebSocket through `tokio-tungstenite`: nudges,
     its close codes, reconnecting after 75 seconds of silence, and fetching
     `/v1/me` on every connect. This pull request also adds `crates/e2e`,
     which runs the engine against the real server and sees a message sent
     with `bin/send-mail` arrive by a Nudge.
   - **The sanitiser.** `ammonia`, with an allow-list, and a CSP the engine
     writes into `<head>`. Remote content is blocked unless that open allows
     it, and the body says whether it had any. `cid:` images become
     `posthouse-part://<message>/<part>`, which the app's web view serves
     through the engine. Plain-text mail becomes escaped HTML with its links
     made clickable. Allowing a sender's images for good waits for settings.
   - **Bodies.** Raw messages are files named by content hash, in the data
     directory the app passes in, parsed with `mime`. A body is fetched when
     its Message is opened, and in the background for Messages received in
     the last 30 days: two at a time, newest first, after first sync, paused
     while the engine backs off, and an opened Message jumps the queue.
   - **The Swift bridge.** UniFFI exports, a build script that makes the
     XCFramework for macOS on Apple silicon (iOS joins in M4), a thin wrapper
     in `apple/Shared`, one Swift test, and CI on a macOS runner.
9. **The Mac app.** A new app, with the spike as reference, signed with
   Posthouse's Apple Developer team. It signs in with the same passkey (it
   works across the website and app through the posthouse.email domain), or
   with a password. A sidebar lists each Mailbox with its Labels, the Thread
   list is an NSTableView, the reader shows a Thread's Messages in a web view,
   and new mail appears live. Opening a Message doesn't mark it Read: that is
   an Action, which waits for M2. Step 9 is done when all this works against
   the local stack, including mail sent with `bin/send-mail` arriving live
   and the network going off and back; the milestone's checks below need
   step 10. Its pull requests, in order:
   - **Signing and passkeys.** The app is signed with the team, and proves
     that a passkey for `posthouse.localhost` works from the app, through
     `webcredentials:posthouse.localhost?mode=developer` and Caddy's local
     certificate. If it can't, local work signs in with a password.
   - **Sign-in and the engine.** The sign-in screens, opening and starting
     the engine, and signing out.
   - **The sidebar and the Thread list.**
   - **The reader.** The web view and its `posthouse-part:` scheme.
   - **Sentry.** Its reports carry crashes and handled errors only, redacted
     as the server's are: no screenshots, no view hierarchy, no breadcrumbs
     with text from the screen or URLs with query strings, and no user
     context beyond the User ID. The SDK sends several of these by default,
     so each is turned off.

   **Done** on 2026-12-06, when the end-to-end check passed against the local
   stack. Mail sent with `bin/send-mail` appeared in the Inbox about a second
   later. Turning Wi-Fi off doesn't cut the app off, since it reaches
   `posthouse.localhost` over loopback, so the network was taken away by
   blocking loopback port 443 for two minutes. The app showed it was offline,
   and mail sent during the block arrived about 20 seconds after it ended,
   at the next retry.
10. **Production.** The new server set up by Ansible, the first deploy, database
    archiving and alerts in place (see
    [Servers and running it](#servers-and-running-it), which has the details
    decided on 2026-12-06). Postgres is created with its `builtin` locale
    (`C.UTF-8`), as locally, so operating system upgrades can't change how
    text sorts under the indexes. The database roles follow
    step 5: the deploy migrates as an admin role, since the audit migration
    creates roles and hands the audit table to `posthouse_audit_prune`; the
    server signs in as a member of `posthouse_server`, with the rights it
    needs on every other table; and `posthouse_audit_prune` gets a login,
    whose address the server reads from `POSTHOUSE_AUDIT_DATABASE_URL`. Every
    role signs in over Postgres's local socket by peer authentication, so
    there are no database passwords, and Postgres doesn't listen on the
    network. The server opens both its connections from one process, so
    they come from the same Linux user: a `pg_ident.conf` map, used by the
    `pg_hba.conf` rule for the socket, lets that user sign in as both its
    `posthouse_server` member and `posthouse_audit_prune`, and nothing else.

    The server is built once, on its permanent IPs, so step 10 starts with
    the first three steps of the
    [sending track](#parallel-track-sending-setup): reserve the
    IPs, check the IPv4 against the blocklists, and set DNS and reverse DNS
    for `mx1.posthousemail.net`. Port 25 is taken as open, and an outbound
    test confirms it once the server is up.

    The work, one issue and PR each, in order. The first six are built and
    tried on a throwaway server; their issues are public and never carry
    real addresses, bucket names or secrets.

    1. **Ansible base:** the admin user, SSH over Tailscale, the firewall,
       swap, log limits and automatic security updates; Secret Manager's
       audit logs turned on.
    2. **Database:** Postgres 18, peer authentication, the three roles, and
       pgBackRest's backups.
    3. **Backend and `bin/deploy`:** the systemd service, Caddy, and
       rollback.
    4. **Mail edge:** Postfix and Rspamd on top of `edge/`, with Caddy's
       certificate for `mx1.posthousemail.net`.
    5. **Monitoring:** the watch script and its check-ins, Sentry's monitors,
       and the port 25 check.
    6. **DNS as code:** DNSControl in `infra/dns/`.
    7. **The first deploy and M1's checks:** build the server, sign up the
       test domain, the mail and network checks below, and last, with real
       mail on the server, the rebuild from Ansible and a restore. Its issue
       lives in the private `posthouse-ops` repository, since it works
       through real servers and credentials.

    **Done** on 2026-12-22, when the checks below passed on the production
    server. For the rebuild, incoming mail and the backend were stopped and
    the change log archived before the server was deleted, so nothing was
    lost, and the loss from an unexpected failure wasn't tested.

**Done when**

- [x] Joel signs up for a test subdomain on posthouse.email from scratch, with
  a passkey, and every DNS record shows green.
- [x] Mail sent from Gmail, Outlook and a mailing list to the test addresses
  appears in the Mac app within seconds, and reads correctly.
- [x] Mail to an address that doesn't exist is refused during SMTP, and a spam
  test message (GTUBE) is refused or lands in Junk.
- [x] With the network off, the Mac app still shows the mail it has, and
  catches up when the network returns.
- [x] The server is deleted and rebuilt from Ansible, the database restored
  from its archive, and nothing is lost beyond the last few minutes.

## Parallel track: sending setup

The IP and its DNS were set up alongside M1. The rest is tested in M2 and
finished before the beta.

There is no warm-up before the beta. An IP gains a reputation from a steady
volume of wanted mail, and Joel sends too little to build one. So some mail may
land in Junk at first. We test for that instead, and volume grows during the
beta as customers are let in gradually, under the sending limits.

1. **Confirm with the host.** Port 25 open, and hosting other people's
   mailboxes allowed, in writing.
2. **A fresh reserved IP.** Create the new server with a new reserved IPv4 (a
   Primary IP) and its IPv6 range. Check the IPv4 against the blocklists
   before using it; if it's listed, swap it for another.
3. **DNS.** Point `mx1.posthousemail.net` at the new IPs, and set reverse DNS
   on both to `mx1.posthousemail.net`.
4. **Test placement.** Send a few messages from the test domain to Gmail and
   Outlook when M2's delivery step is built, again before M2 is done, and
   again before Joel's real domain moves in M3. If they land in Junk or are
   refused, ask the provider's sender support, then try a new IP. M3 doesn't
   move the real domain until they reach the inbox. If neither works, Joel
   decides what to do; we send with no relay.
5. **Set up `posthouse.email`'s own mail, before the beta.** An operator
   command, `add-own-domain`, makes its Workspace for Joel's User, since
   sign-up refuses our own domains. It is needed for system mail, `abuse@` and
   `postmaster@`. Its MX, DKIM, SPF (including `_spf.posthousemail.net`) and
   DMARC at `p=none` with reports are in `infra/dns/dnsconfig.js`.
   [The steps](../infra/dns/README.md#posthouseemails-own-mail) are for Joel to
   run. No account that Posthouse runs on may depend on an address there.
   MTA-STS and TLS-RPT for both domains are still to build.
6. **Register with the mailbox providers, before the beta.** Google Postmaster
   Tools, Microsoft SNDS and JMRP, and Yahoo's complaint feedback loop. Their
   dashboards may show nothing at low volume, so having data isn't a
   condition for the beta.

**Done when**

- [ ] Messages to Gmail and Outlook arrive in the inbox, with SPF, DKIM and
  DMARC all passing.
- [ ] Reverse DNS and forward DNS match for the sending IPs.
- [ ] The IPs are on no major blocklist.

## Servers and running it

M1 runs on one Hetzner Cloud server: x86, at least 2 vCPUs and 4 GB of RAM,
in a different location from the backups, built from a blank Debian 13
install by Ansible. M1's load fits that size; it is resized up, CPU and RAM
only, when the watch script or Sentry shows pressure. Its IPv4 and IPv6
are Primary IPs, kept when the server is deleted, so a rebuild or a move
keeps the sending reputation. Before beta it splits in two: the mail
edge stays on cloud servers for good, because their reserved IPs carry the
sending reputation and can't move to dedicated hardware; the backend can move
anywhere, because it has no public mail IPs.

| Role | M1 | Before beta |
| --- | --- | --- |
| Mail edge: Postfix, Rspamd, sending IPs | On the one cloud server | Its own cloud server, plus a second one at Vultr for a second MX and more sending IPs |
| Backend: API, website, workers, Postgres | On the same server | Its own server, cloud or dedicated depending on volume, linked to the edge over a private network |
| Messages and attachments | Hetzner Object Storage | The same, also written to a second place, and backed up [off-site](#off-site-backups) |

**How it's run**

- **Ansible, one role per job.** Edge, backend, database and monitoring are
  separate roles from day one, so splitting them later means pointing a role
  at a new server, not rewriting it. The Rust services are single binaries run
  by systemd. The roles live in `infra/ansible/` in this repository, beside
  the code they run; the inventory and the private variables live in
  `posthouse-ops`.
- **The server's base.** SSH by key only, with no root login, through one
  admin user, and only over Tailscale: Hetzner's firewall lets in 25, 80 and
  443 from anywhere, and keeps SSH shut to the internet. Joel's address
  changes as he moves between networks, so an allowlist alone would keep
  shutting him out. Port 22 opens to the admin allowlist only for a run that
  needs it: a new server's first, before it has joined the tailnet, or the
  way back in if Tailscale fails. That run shuts it again once it has signed
  in over the tailnet. A 2 GB swap file absorbs memory spikes, and the system
  log is capped at 1 GB.
- **Deploys.** `bin/deploy` builds `posthouse-server` for Linux on Joel's Mac
  with `cargo zigbuild`, copies it beside the running binary, runs
  `posthouse-server migrate` as the admin role, then restarts the service and
  checks `/health`. The previous binary stays, so `bin/deploy --rollback`
  switches back. Migrations only go forward, so a migration must never break
  the binary before it. Ansible sets up the server; `bin/deploy` ships code.
- **HTTPS and DNS.** Caddy gets and renews Let's Encrypt certificates for
  `posthouse.email` and `mx1.posthousemail.net`, and Postfix reloads when
  `mx1`'s is renewed. Cloudflare is the registrar of both domains and
  serves their DNS, unproxied, with DNSSEC on (turned on by hand, once).
  - **DNS as code.** DNSControl keeps every record for `posthouse.email`
    and `posthousemail.net` in `infra/dns/dnsconfig.js`, and owns both
    zones: an apply removes any record that isn't in the file, except under
    `*.dkim.posthousemail.net`, where the server publishes customers' DKIM
    keys, and throwaway servers' names, `*.test.posthousemail.net`, added
    by hand for a run. Any other record added by hand shows up in the preview.
  - **What's in it for M1.** `posthouse.email`'s A and AAAA, for the
    website; `mx1` and `mx2` (the same server, until a second MX host)
    and `_spf.posthousemail.net`, which customers' SPF includes; CAA on
    both zones allowing only Let's Encrypt (Cloudflare's Universal SSL,
    on for `posthouse.email` so its website could be proxied later, adds
    Cloudflare's own authorities to that zone's answer; it's off for
    `posthousemail.net`); and, since `posthousemail.net`
    sends no mail of its own, SPF `-all` and DMARC `p=reject` at its apex.
    Addresses live for 5 minutes, so a move to a new server is quick, and
    the rest for an hour. No `www` yet. `posthouse.email`'s own mail
    records, MTA-STS and TLS-RPT come with the sending track. The M1 test
    subdomain is on a domain of Joel's own, since sign-up refuses
    Posthouse's domains, so its records go in that domain's DNS, as a
    customer's do.
  - **The addresses aren't in this repository.** The file reads the
    server's IPv4 and IPv6 from `dns/addresses.json` in `posthouse-ops`.
    Until the real server is built it holds documentation addresses
    (192.0.2.1, 2001:db8::1), which nothing answers on, so no name points at
    an address Hetzner may hand to someone else.
  - **Running it.** `bin/dns` previews, and `bin/dns --apply` previews,
    asks, then applies, from Joel's Mac with Homebrew's DNSControl (at
    least the version the repository names). It reads its own token,
    `cloudflare-dns-token`, from Secret Manager: DNS for both zones. The
    server's `cloudflare-token` can edit only `posthousemail.net`'s DNS.
    CI runs `dnscontrol check`, at the pinned version, with test addresses
    on pushes to `main` that touch `infra/dns/`; it can't see the live zones,
    so drift shows in Joel's preview.
- **Rspamd** runs without Redis in M1, as it does locally: its rules,
  blocklists and DMARC checks work without it. M2 doesn't need it either: the
  server counts sending limits in Postgres.
- **Secrets and private config.** Neither is ever in this repository
  ([ADR 0005](adr/0005-secrets-and-private-config.md)). Secrets (keys,
  passwords, API tokens) live in Google Secret Manager, in a project of
  their own with its data access audit logs on, so every read is logged;
  Ansible reads them on Joel's Mac at deploy time and installs them on the
  server as root-only files, so no cloud credential sits on a server. Private config (spam
  thresholds, Rspamd rules, abuse limits, the inventory) lives in a private
  `posthouse-ops` repository.
- **Backups.** pgBackRest streams Postgres's change log (WAL) to object
  storage continuously, plus an encrypted full backup every
  night, keeping 14 days, so a lost server costs at most a few minutes of
  changes. The backup bucket is in a separate Hetzner project, with its own
  key and a 14-day object lock, so a break-in on the server can't delete the
  backups. Messages are already in object storage. Each bucket's location
  is a setting in `posthouse-ops`. WAL-G is the fallback if
  pgBackRest stalls again: it was archived in April 2026 and revived in May
  with several sponsors. The master key and pgBackRest's passphrase are also
  kept outside Google: without the first, stored mail can't be read, and
  without the second, the backups can't.
- **Restore drills.** Once a month, rebuild a throwaway server from Ansible and
  restore the latest backup into it. A backup that has never been restored
  doesn't count. Before the beta, drills also restore from the
  [off-site backups](#off-site-backups) alone.
- **Monitoring.** Sentry reports errors and crashes from the server and the
  Mac app, checks that the website and API are up from outside, and expects
  regular check-ins from a script on the server that watches the mail queue
  length, disk space and the age of the last backup; a missed check-in raises
  an alert. A separate outside check, UptimeRobot's free port check, watches
  port 25, which Sentry can't.
  - **Plan.** Sentry's free Developer plan, in the existing organization (US
    region), until beta: one user, 5,000 errors a month, 30 days of history,
    one uptime monitor and one cron monitor, and nothing is ever billed. Only
    errors, crashes and check-ins are sent: no performance tracing, logs or
    session replay.
  - **Uptime.** One check of `GET /health` every minute. The website and API
    run in one server process, so it covers both.
  - **Check-ins.** The watch script, a shell script the monitoring role
    installs, so it keeps working when a deploy breaks the server's build,
    runs every 5 minutes and checks in to Sentry's cron monitor. Each
    check-in carries the monitor's settings (every 5 minutes, a 1-minute
    margin, an alert after one missed check-in), so they live in the role,
    and the server's name as its environment, so a throwaway's check-ins are
    tracked apart from the real server's. The script skips its check-in when
    one of its limits is broken, each a variable in the role:
    - the inbound Postfix's queue holds more than 50 messages, or the outbound
      one's does, each a limit of its own;
    - the disk is more than 80% full;
    - the last full backup is more than 26 hours old, or the change log's
      copy is more than 15 minutes behind (only where backups are on).
      The backups' storage gets 15 seconds to answer. If it doesn't, the script goes by its last
      answer, so slow storage never delays the check-in;
    - the server's heartbeats are stale: each job worker records one every
      minute, and the hourly clean-up one each run, in a `heartbeats` table.
      The job queue's must be under 7 minutes old, the clean-up's under 2
      hours. A worker beats only between jobs, and a job may run for 5
      minutes, so 7 minutes allows for that job, the minute between beats,
      and a margin;
    - a systemd unit has failed, or one that must run isn't running:
      each Postfix, Rspamd, Unbound, Caddy, the server, Postgres, the certificate
      copy and, where backups are on, the backup timer. A stopped Rspamd or Unbound makes Postfix
      turn mail away with a temporary error, which neither the queue nor
      the port 25 check would notice. A deploy that lands on a run skips
      one check-in, which is rare enough to accept.

    A limit it can't read counts as broken; an unreadable Postgres is a limit
    of its own. The change log's copy is as far behind as its oldest segment
    still waiting. The script reads the `heartbeats` table and Postgres's own
    views directly, and writes nothing: ADR 0002 allows that one exception.
    Before the server's first deploy it does nothing. A throwaway server
    turns check-ins off (`monitoring_check_ins`) and sends only events, so a
    deleted one leaves the monitor nothing to miss.

    It then also sends Sentry an error naming the limit, its value and its
    threshold, such as "disk 86% full (limit 80%)", with one fingerprint per
    limit, so each limit is one issue: when it starts failing, then once a
    day while it still does. Each unit is a limit of its own, so a second
    unit stopping while the first's issue is still open is a new issue, and
    a new email. It sends nothing when a limit clears; Joel
    resolves the issue. The monitoring role refuses to run without Sentry's
    DSN, so no server runs unwatched.
  - **Alerts.** Email, to a personal mailbox outside Posthouse, for a new
    issue, an issue that comes back after being resolved, and a failed
    monitor, at level error and above. Not for every event, and not for
    warnings. The uptime monitor, the alert rules and UptimeRobot's check are
    set up by hand, as posthouse-ops' runbook records.
  - **What reaches Sentry.** IDs (Workspace, User, Mailbox, Device and job
    UUIDs, Postfix queue IDs), job kinds, attempt counts, outcome codes,
    Domain names and the text of errors. Never anything from a message
    (subject, body, snippet, headers, attachment names), an Address or
    sign-in address, a token, password or key, an IP address, or a
    request's body, headers or query string. The server sends only
    allow-listed `tracing` fields, with no request data and
    `send_default_pii` off. Each error's text is redacted before it is sent:
    Postgres's `DETAIL` is removed, and anything shaped like an email address
    or one of our tokens is replaced. Sentry's own data scrubbing, with IP
    addresses not stored, is a second layer.
  - **Wired up on the server.** `crates/server/src/report.rs` sends
    `tracing`'s warnings and errors, and panics, to the `posthouse-server`
    project when `SENTRY_DSN` is set, and nothing without it. Its `FIELDS`
    is the allow-list, and every event passes through its `scrub`. The job
    workers and the clean-up record their heartbeats. The DSN joins the
    production secrets, and the project's settings and monitors are set up
    by hand, at step 10.
- **Updates.** Security updates install automatically; anything bigger goes
  through Ansible and a deploy. The server never reboots on its own: when an
  update needs one, the watch script tells Sentry, as a warning rather than an
  alert, when it first sees it and then once a day, and Joel reboots at a
  quiet moment.

### Off-site backups

Until the beta, the servers, the messages and the database backups are all with
Hetzner, so losing that account would lose all of them. Before the beta, all
data also has a copy with another provider:

- **What is copied:** raw messages, the database's backups and change log, and
  what a rebuild needs that isn't in this repository: `posthouse-ops` and the
  secrets.
- **Kept apart:** the copy has its own account and its own credentials. Nothing
  on our servers can erase it, so a break-in there can't reach both.
- **Encrypted before it leaves,** as messages and database backups already are.
  The keys are kept somewhere other than with the copy.
- **Deleted mail goes from it too,** after a fixed time counted from the
  deletion. The privacy policy says how long, with the times in
  [deleted mail](deleted-mail.md).
- **Watched and tested:** the watch script raises an alert when the copy falls
  behind. A drill rebuilds the service from it, using nothing at Hetzner, and
  checks that every Message it brings back has its raw message and its
  Workspace's key.

A backup runs behind, so it doesn't replace writing every message to two
places. That happens before the sender is told we have the message, so losing
one place loses no raw message. The second place can be with the off-site
provider, but a deletion must not reach the backup at once.

## Milestone 2: send from the Mac

M2 is done when Joel writes, replies to and sends mail from the Mac app,
organises it, and works offline, all on the test domain.

**In scope:** delivery to the outside world, Actions and the outbox, drafts,
the composer, bounces, Reviews and sending limits. **Not in M2:** payment, the
free trial, several Users in a Workspace, import, search, snooze, send-later,
undo send, signatures, emptying Trash on its own, and handling complaint
reports automatically.

**Sending is off by default.** Anyone can sign up on posthouse.email, so a
Workspace can send only once Joel has allowed it with an operator command,
which takes a reason. Paying does the same from the beta on. Another command
pauses a Workspace's sending: new sends are refused, and Deliveries still
waiting are held until he allows it again.

**Work, in order**

The steps say what each part must do. The work itself is split into tickets,
one branch each, that each deliver something that can be tried. Codaset
holds what blocks what, so tickets from different steps can be under way at
once.

| Step | Tickets |
| --- | --- |
| 1. Delivery | #124 to #130 |
| 2. Actions and the outbox | #131 to #139, #155 and #157 |
| 3. Uploads and drafts | #140 to #142 |
| 4. Compose and send | #143 to #147 |
| 5. Bounces and suppression | #148 and #149 |
| 6. Reviews and admin pages | #150 to #152 |
| 7. Sending limits | #153 |
| 8. On production | #154 |

Delivery comes first because it depends on other providers: if Gmail or
Outlook blocks us, we want to know early.

1. **Delivery.** A message in object storage goes out to the world.
   - **Which History a version belongs to.** Done in #123. A restore from a
     backup begins a new History, which the server finds out by itself
     ([ADR 0026](adr/0026-a-restore-begins-a-new-history.md)). A Device in
     another History does a Resync, however far the versions have moved on.
   - **The outbound Postfix.** An instance of its own, reached only from the
     server. It must not reuse the inbound recipient rules: those take mail
     for every Verified Domain, but a Domain that isn't Receiving yet still
     gets its mail at its old provider. So mail to a Receiving Domain comes
     back in through our own port 25, and all other mail follows the
     recipient's MX. It sends from the IPv4 address only for now, so
     reputation builds in one place, and uses TLS whenever it is offered.
     Its `myhostname` differs from the inbound one's, and `smtp_helo_name`
     gives the name in reverse DNS. Postfix refuses a server on port 25 that
     greets with its own `myhostname`, as mail looping back, so with one name
     mail to our own Receiving Domains would fail. The local stack sets both
     instances' names in the same way as production, so its tests catch this.
   - **Signing.** The server signs each message with the Domain's `ph1` key
     before handing it over, with a DKIM crate such as `mail-auth`. The keys
     are already encrypted in Postgres, so no copy of them goes to Rspamd.
     Rspamd scans outgoing mail but only logs the score in M2.
   - **The delivery worker.** A `deliver` job per Delivery, with an operator
     command that sends a message file as an Address, for the placement tests
     until the composer exists.
     - The sender on the envelope is the From Address, so SPF passes for the
       customer's own Domain. The envelope recipients come from To, Cc and
       Bcc, and the `Bcc` header is removed from what is sent.
     - **All the recipients or none.** The message is handed over only if
       Postfix accepts every recipient. If it refuses any, the job gives it no
       message, so trying again can't send anyone a second copy.
     - **Never twice.** A job's writes roll back when it crashes, and the job
       runs again ([ADR 0017](adr/0017-a-job-runs-inside-the-transaction-that-claims-it.md)),
       so its own transaction can't record that a handover began. The
       delivery's state is kept in a row of its own instead:
       - Before it gives Postfix the message, the job marks the delivery
         "handing over" in a separate transaction, on a second connection, and
         goes on only once that has committed. The mark is set only if the
         delivery is still waiting, so two runs can't both set it. The job's
         own transaction never locks that row, or the two would block each
         other.
       - When Postfix answers, the result is committed in the same separate
         way: "handed over", or back to waiting after a clear refusal or a
         connection that failed before the whole message was given. Only a
         delivery that is waiting is tried again.
       - A temporary refusal, or a connection that failed before the whole
         message was given, doesn't count as a failed try, since 8 of those
         last only about 2 hours. The job queues its own next run instead, for
         up to 5 days, as long as Postfix keeps mail by default. Joel gets an
         alert after the first hour. After 5 days the delivery fails, and the
         sender gets the report. A permanent refusal does count as a failed
         try.
       - A run that finds "handing over" already set never sends. Postfix may
         or may not have the message, so the run marks the delivery uncertain,
         raises an alert and finishes. A lost answer is treated the same way.
         A crash just before the message was given ends up here too, which is
         safe.
       - Joel checks Postfix's log for the delivery ID, then resends it or
         closes it. Only that puts an uncertain delivery back to waiting.
       - Tests stop the job at each point: before the mark, after it, after
         Postfix's answer, and before the job's own commit. None may hand the
         message over twice.
     - **When the job dies,** what happens depends on the delivery's state,
       since a job can die because its own last commit failed, after Postfix
       took the message. Waiting becomes failed, and handing over becomes
       uncertain, each with an alert. Handed over and uncertain stay as they
       are. Tests fail the last attempt in each state, the last commit
       included.
     - **Held Deliveries** stay waiting, and holding one uses up no tries. Mail
       is held while sending is off, while its Workspace is paused and while
       its Domain has an open Review, and that time doesn't count towards the 5
       days. It is also held when its Domain drops below Sending-ready, but
       then the 5 days do count, so old mail doesn't go out weeks later.
     - Once Postfix has it, Postfix retries for as long as its queue allows.
       That queue isn't backed up, so a lost server loses the mail still in
       it. We accept that until M3, which can't start before it is fixed.
     - **After a restore, sending is off.** A backup can list as waiting a
       Delivery that had already gone. So the server sends only in the history
       Joel last turned sending on for, and a restore starts a new one.
       Deliveries that were waiting in the backup become uncertain. Joel
       settles them, then turns sending on with an operator command. New
       Deliveries wait until then, and receiving carries on. A restore drill's
       server is never turned on, so it can't send real mail.
2. **Actions and the outbox.** Archive, delete, mark Read, star, Junk and
   Labels, done on the Device at once and sent later, by the rules in
   [section 9 of the spec](specs/sync-protocol.md#9-actions).
   - **First, three repairs.** The engine deletes a store whose version it
     doesn't know, which is safe only while the store holds nothing the server
     lacks. From here it refuses to open one instead, and says to update the
     app. The engine also deletes its store when the server doesn't know its
     refresh token, which is what happens if the token was issued after the
     backup a restore used. From here a Device in another History is asked to
     sign in again and keeps its store
     ([section 2 of the spec](specs/sync-protocol.md#after-a-restore)). And
     the spec says its JSON examples are tested in `crates/protocol`, but no
     such test exists, so it is written before the Action types are.
   - **The server.** The endpoint, each Action in its own transaction, and
     results remembered for 90 days, rejections included.
   - **Archive.** A sixth System label. Archiving a Thread takes Inbox off the
     Messages that carry it and adds Archive
     ([ADR 0025](adr/0025-archive-is-a-system-label.md)). A migration adds the
     Label to every Mailbox, or makes a person's own Label called Archive into
     it. The app that knows it is installed before the
     server is deployed, since an older engine can't read the new role. Nor can
     the server's build before it, so that build can't be put back once the
     migration has run: the fix for a bad deploy is a newer build. That is
     fine while nobody uses production.
   - **Junk.** Marking a Message as Junk moves it alone into a Thread of its
     own, as if it had arrived as Junk. Taking it out of Junk threads it as if
     it had just arrived, by ingest's rules. Both happen on the server, so the
     Device shows the new Thread once the change has synced. It keeps no other
     Label but Sent ([ADR 0036](adr/0036-junk-keeps-no-other-label-but-sent.md)).
     The server is deployed before the app that offers it, since the build before
     changes only the Labels.
   - **Labels.** Making, renaming and deleting one are Actions, so they work offline
     and in order. A name taken by another Device meanwhile is refused, and that
     Device's Label is used in its place
     ([the spec](specs/sync-protocol.md#labels-made-on-two-devices)). A Message left
     with no Label goes to the Inbox
     ([ADR 0037](adr/0037-a-message-with-no-label-goes-to-the-inbox.md)). The server is
     deployed before the app that offers them: the build before refuses any batch with
     such an Action in it, so nothing after it would be sent either.
   - **Deleting.** Deleting a Thread moves every Message in it to Trash, sent
     ones included. Deleting one Message is a separate command in the reader.
     Deleting adds Trash and leaves the Message's other Labels, so taking it
     out of Trash puts it back where it was. A Message in Trash puts its Thread
     in no View but Trash, or a deleted Thread would stay in its Labels' Views.
     When a reply arrives in a Thread whose other Messages are in Trash, the
     Thread shows the reply and one line, such as "3 messages in Trash", which
     opens them. They stay in Trash. Deleting for good is only offered in
     Trash and asks first. It leaves a deletion marker, and a clean-up job
     removes raw messages that nothing in the Workspace needs. One is needed
     while a Message names it, while a Delivery that is waiting, handing over
     or uncertain names it, and for 24 hours after a Device uploaded it or
     asked whether it was there. The server is deployed before the app that offers it: the build
     before refuses a whole batch with a `delete_forever` in it, so nothing after that would be sent
     either.
   - **Versioning on the mail bucket,** before that clean-up job is deployed.
     A deleted object is then hidden, and removed for good 15 days after its
     deletion. It undoes a deletion made by a bug or by mistake, and lets a
     database restored to an earlier point find the messages it names. It doesn't
     guard against a stolen key, which could erase the hidden versions too. A
     test deletes an object and brings it back. [Deleted mail](deleted-mail.md)
     says how long it lasts, backups included, and how it comes back.
   - **The engine.** The outbox is kept in the store, and every read shows the
     server's state with the outbox on top. The Thread list must stay as fast
     as now at 100,000 Messages. Signing out with Actions still waiting warns
     first, since they would be lost.
   - **The Mac app.** The keys from the architecture (`e`, `#`), menus and
     toolbar items, and a way to make, rename, delete and apply Labels. A
     Message becomes Read once its body has been on screen for one second, so
     moving through the list with `j` and `k` doesn't mark everything passed,
     and collapsed Messages stay unread. Undo queues the opposite Action,
     except for deleting for good. A rejected Action is explained in the
     window, never dropped in silence.
3. **Uploads and drafts.**
   - The upload endpoints from the spec, with resuming, and a limit of 25 MB
     for a whole message, since many providers refuse more.
   - `mime` builds messages: plain text with HTML, attachments and inline
     images, encoded so that no mail server on the way has to change them,
     which would break the DKIM signature.
   - A draft is saved on the Mac as it is typed, and sent to the server after a
     pause and when its window closes. A save that hasn't been sent is replaced
     by the next one, so the outbox holds one per draft. A reply's draft shows
     in the Thread it replies to.
     This takes the server first and the app second: the build before refuses a whole batch with a
     `save_draft` in it, so nothing after that would be sent either.
   - `mime` also reads `Bcc`, so a draft opened on another Mac keeps those
     recipients.
   - Two Devices editing one draft keep both copies, as the spec says. A save
     names the raw draft it started from, not the Message's version, which also
     moves when a Flag, a Label or the Thread changes.
4. **Compose and send.**
   - Drafts open in their own window. Writing is in an NSTextView, with the
     quoted original in a read-only web view underneath. New message, reply,
     reply all and forward, with attachments, and names suggested from the
     people in the store. `mailto:` links open a new message.
   - Formatting is bold, italic, links and lists. A reply keeps the pictures in
     the quoted original. A pasted picture is sent as an attachment. Fonts,
     colours, tables and signatures wait.
   - A send always follows a saved draft, so a send that is refused leaves the
     draft where it was. The app shows "Waiting to send" until the server
     accepts it.
   - The engine posts a send only once it has the result of the draft's last
     save, and the server sends a draft only if it is still the one the send
     names. Otherwise, after a conflict, the send could use up the other
     Device's draft and lose its text.
   - If another Device has already sent the draft, the second send stops, its
     text is kept as a draft, and the app says so. That holds even if the sent
     message has been deleted for good: the Delivery keeps the draft's ID for 90
     days, as long as an outbox can wait.
   - The server refuses a send unless the From Address delivers into that
     Mailbox, its Domain is Sending-ready or later with no open Review, and
     the Workspace may send. The spec gains a problem type for each refusal
     the person can act on.
   - A Device says which history a send was first tried in. If a restore came
     after that, the server may have lost the record of accepting it, so the
     Delivery is made uncertain instead of going out.
   - Sending a reply also sets Answered on the Message it replies to, which the
     `send` Action names.
5. **Bounces and suppression.**
   - A failed Delivery puts a report in the sender's Mailbox, as a bounce does.
     An uncertain one tells only Joel at first. If he closes it as not sent,
     the sender gets the same report.
   - When Postfix gives up, its report always reaches the sending Mailbox,
     even if the Domain isn't Receiving. It reaches the server by a path of
     its own, which no mail from outside can take. A report sent later by
     another server follows the Domain's MX, so before the switch-over it goes
     to the old provider and we don't see it.
   - Our own reports go in the Thread of the message they are about, found by
     the Delivery's ID. Ingest's rules would start a new Thread, since the
     subject differs. If that message has been deleted, the report starts one.
   - Only a report from our own outbound Postfix can suppress an address. One
     sent later by another server arrives as ordinary mail and suppresses
     nothing: every recipient sees the Delivery's ID, so any of them could
     forge a bounce for another. The cost is that an address whose server
     accepts the mail and bounces it later isn't suppressed.
   - An address is suppressed only when the report says it doesn't exist, not
     for a full mailbox or a message refused as spam. The list is per
     Workspace, so one customer's mistake never blocks another's mail. A send
     to a suppressed address is refused, naming it. Only Joel can clear one in
     M2.
6. **Reviews and admin pages.**
   - Reviews are resolved here, with a reason. An open one refuses new sends
     from its Domain and holds Deliveries still waiting. If the Review is
     cleared, they go out. If it goes against the Domain, they fail, and the
     sender gets the report. Mail Postfix already has can't be recalled.
   - The pages also show the audit trail, the job queue with its dead jobs,
     uncertain Deliveries and Suppressed addresses, which can be cleared.
   - They are served on a listener of their own, reached only over Tailscale,
     which also says who is asking. Changes are made as the `operator` actor.
     They never show mail.
7. **Sending limits.** A Workspace gets a daily limit, counted in recipients: a
   lower one for 14 days from when it was first allowed to send, then the
   normal one, with no approval needed. Pausing its sending doesn't restart
   the 14 days. The numbers are in `posthouse-ops`, and Joel can set one
   Workspace's by hand. A send over the limit is refused, the draft stays, and
   the app says when it can be sent.
8. **On production.** Deploy, then the checks below, on the test domain.

Each step adds its part of the docs, as in M1: `docs/sending-mail.md` is new,
and `docs/engine.md` and the sync spec grow.

**Done when**

- [ ] Joel sends and replies from the Mac app; the mail reaches Gmail and
  Outlook inboxes with SPF, DKIM and DMARC passing.
- [ ] A message with attachments and a quoted original reads correctly in
  Gmail, Outlook and Apple Mail.
- [ ] Actions taken offline apply correctly once the Mac reconnects, including
  a conflict with a change made elsewhere.
- [ ] A message sent while offline goes out once, and only once, when the Mac
  reconnects, including when the connection drops during the send.
- [ ] A draft edited on two Macs keeps both copies.
- [ ] Mail to an address that doesn't exist comes back as a bounce, and a
  second send to it is refused.
- [ ] After a restore that loses changes, a Mac that had synced them does a
  Resync, and nothing is sent until sending is turned on again. A Mac whose
  tokens were lost too signs in again and keeps its unsent Actions and drafts.
- [ ] A Workspace can't send until it has been allowed to, and can't send past
  its daily limit.
- [ ] A Domain with an open Review can't send until the Review is resolved.

## Later milestones and the beta

After M2, Joel's real domain moves over and Posthouse becomes his only mail;
the iPhone app and search follow, then the beta gate. Each milestone gets M1's
level of detail when the one before it is nearly done.

```mermaid
flowchart LR
  m1["M1<br/>Sign up, receive,<br/>read on Mac"] --> m2["M2<br/>Send from Mac"]
  m2 --> m3["M3<br/>Real domain<br/>switch-over"]
  m3 --> m4["M4<br/>iPhone app"]
  m4 --> m5["M5<br/>Search, snooze,<br/>send-later"]
  m5 --> beta{{"Private beta<br/>entry conditions"}}
  sending["Sending setup"] -.->|in parallel from M1| m2
```

- **M3: real domain switch-over.** The staged switch-over from the
  architecture for Joel's own domain: import old mail (IMAP with app
  passwords, or an mbox file), keep fetching new mail, then move MX last.
  Posthouse becomes his daily mail. Before it starts, mail waiting in
  Postfix's queue must survive losing the server, or its sender be told.
- **M4: iPhone app.** Built on the shared engine, with silent-push sync,
  background tasks and a storage budget.
- **M5: search and time features.** Search on the device and the server,
  snooze, send-later and reminders.

**Beta entry conditions**

- [ ] A live standby database, and every message written to two places before
  the sender is told we have it.
- [ ] [Off-site backups](#off-site-backups) of all data, with a provider other
  than Hetzner, and a drill that rebuilt the service from them alone.
- [ ] What promoting the standby does to sending, decided and built. It begins
  a new History, which as M2 builds it stops all sending until Joel turns it
  on.
- [ ] A staging environment, and the edge and backend on separate servers,
  with a second MX at Vultr.
- [ ] Abuse controls: sending limits, outbound spam scoring, automatic holds,
  and `abuse@` and `postmaster@` read by a person.
- [ ] Import and switch-over work for someone who isn't Joel.
- [ ] Payment: Stripe checkout on posthouse.email, charged per User, with
  sending allowed on payment. A failed payment doesn't stop sending while
  Stripe is still retrying the card. When the subscription ends, sending
  stops and mail still arrives.
- [ ] The free trial's length, and what happens to a Workspace and its
  incoming mail when the trial ends, decided and built.
- [ ] `posthouse.email`'s own mail and the provider registrations, from the
  [sending track](#parallel-track-sending-setup).
- [ ] The sender can clear a Suppressed address for their Workspace, with
  "Send anyway".
- [ ] A way back in for a User who can't sign in: a recovery address, and
  perhaps a phone number or other ways.
- [ ] A restore drill passed within the last month.
- [ ] Business ready: prices, terms, privacy policy, data-processing agreement
  and the company.
- [ ] Spamhaus's paid Data Query Service in place of the free account, which
  is for non-commercial use only. Get a quote from its customer portal; if
  it's too dear at our size, choose another domain blocklist, such as SURBL.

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
| Receiving mail | At Domains Verified or later; `+anything` goes to the base Address ([ADR 0019](adr/0019-no-plus-in-addresses.md)); raw messages encrypted per Workspace, in chunks, under hidden names ([ADR 0018](adr/0018-stored-mail-encrypted-per-workspace.md)) (step 7) |
| Sign-up | Their name, which is the Mailbox's, the Address they want and a password; no recovery address and no mail sent. The Address is their sign-in address; a later sign-up replaces it while its Domain is Unverified |
| Domain checks | Spamhaus DBL and RDAP at sign-up, a TXT Ownership record needed only once ([ADR 0014](adr/0014-verified-is-the-floor.md)), DKIM keys we host behind CNAMEs, published through Cloudflare, and a Postgres job queue whose jobs run inside the transaction that claims them ([ADR 0017](adr/0017-a-job-runs-inside-the-transaction-that-claims-it.md)) (step 6) |
| Engine | SQLite through `rusqlite`, HTTP and the live connection in Rust, Threads as the list's rows, bodies cached by content hash with 30 days prefetched, the app owning the Keychain, macOS on Apple silicon only until M4 (step 8) |
| Audit trail | Every change to people and setup, never mail, written by triggers with an actor on every write ([ADR 0015](adr/0015-audit-by-trigger.md)), kept 12 months ([ADR 0016](adr/0016-audit-entries-kept-12-months.md)) (step 5) |

**M2, decided**

| Question | Decision |
| --- | --- |
| Our own mail at `posthouse.email` | On Posthouse, made by an operator command, before the beta |
| Reputation | No relay and no warm-up; test placement at Gmail and Outlook, and M3 waits until it is good |
| Payment | Moved to the beta conditions; charged per User. Until then an operator command allows sending |
| After a restore | Sending is off until Joel turns it on, and Deliveries that were waiting become uncertain. A Device whose tokens were lost signs in again and keeps its store |
| When our outbound Postfix can't take mail | Tried for 5 days, with an alert after the first hour |
| Suppressing addresses | Only on a report from our own outbound Postfix |
| Draft conflicts | Found by the hash of the raw draft a save started from, not by version |
| Archiving | A sixth System label, Archive, which replaces Inbox ([ADR 0025](adr/0025-archive-is-a-system-label.md)) |
| Mail taken out of Junk | Threaded as if it had just arrived |
| Free trial | How long it lasts and how it ends are beta entry conditions |
| Sending limits | Recipients a day, lower for 14 days from when sending is first allowed, then raised automatically; the numbers are in `posthouse-ops` |
| Undo send | In M5, with send-later |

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
- [ ] How shared Mailboxes behave once a Workspace has several Users.

**Parked:** pricing, trial length, storage limits, Mac distribution and
in-app purchase go to the business plan; connected accounts (Google's
assessment, the push relay, a unified inbox) wait until after launch.
