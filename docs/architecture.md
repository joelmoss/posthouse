# Architecture

Posthouse is an email service we run end to end. Our servers receive, store
and send the mail; native Mac and iPhone apps read and write it. Both apps sit
on one shared Rust engine.

The order of work is in the [build plan](build-plan.md). Decisions are in the
[decision records](adr/), and the words used for things are defined in the
[glossary](../GLOSSARY.md).

## Overview

| Area | Decision | Why |
| --- | --- | --- |
| Product | Our own mail service for people with their own domain, used only through our apps. No IMAP. Every Workspace brings its own domains; there are no addresses at our domain and no free tier. | Full control of sync, features and speed |
| Engine | One Rust core in every app, also shared with the server, connected through UniFFI | Sync, offline and search written and tested once |
| Apps now | Mac (AppKit) and iPhone | Focus; both proven in spikes |
| Reading | System web view (WKWebView), scripts off, remote content blocked by default | Pixel-faithful email; screen readers work |
| Writing | System text view (NSTextView, UITextView); the quoted original is shown read-only underneath | Spellcheck, other-language input and accessibility come free; importing HTML into the editor mangles it |
| Sending | Our own outbound mail servers, no relay | Full control |
| Deferred | Windows, Linux, Android, web mail app | Mac and iPhone first; the Rust core keeps them possible |
| Rejected | GPUI; SwiftUI `List` for the Mac mail list | GPUI lacked a web view outside macOS, a text editor and accessibility; SwiftUI `List` missed most refreshes at 100k rows |

```mermaid
flowchart LR
  world(["Other mail servers"]) <-->|SMTP| edge["Mail edge<br/>Postfix + Rspamd"]
  edge <-->|LMTP in, SMTP out| server["Posthouse server<br/>API, website, workers"]
  server --- pg[("Postgres")]
  server --- blobs[("Object storage")]
  apps["Mac and iPhone apps<br/>on the Rust engine"] <-->|HTTPS API + WebSocket| server
  server -.->|silent push via APNs| apps
  browser["Web browser"] -->|HTTPS| server
```

Mail from the outside world enters through the edge and is stored by the
server. Devices sync it through one API, nudged by push. Sending runs the same
path in reverse.

## Repo layout

One repository holds the Rust workspace, the Apple apps, the website and the
mail edge, so a single change can update the sync protocol, the engine, the
server and both apps together ([ADR 0001](adr/0001-one-repository.md)).

```text
posthouse/
  Cargo.toml           Rust workspace
  crates/
    protocol/          sync and API types shared by engine and server, versioned
    mime/              parse and build email, threading keys (no I/O)
    engine/            on-device core: store, search, sync client, outbox, HTML sanitising
    bridge/            the UniFFI exports that hand the engine to Swift
    server/            API, website, and the ingest, delivery and scheduler workers
  migrations/          Postgres migrations, owned by the server
  web/                 the website's templates and assets
  apple/
    project.yml        xcodegen project definition
    Shared/            Swift package used by both apps, with TestSupport/'s fakes for tests
    Mac/               AppKit app
    MacTests/          the Mac app's view tests, with their snapshots
    iOS/               iPhone app
  edge/                Postfix and Rspamd config, DNS records as code
  infra/               deployment, monitoring, alerting; local/ is the local stack
  docs/                this document, the build plan, decision records and specs
```

- `protocol` and `mime` are plain libraries with no I/O. That lets the engine
  and the server share them, and tests run fast.
- `bin/build-bridge` compiles `bridge`, and the engine with it, for macOS. It
  packs it into one XCFramework, with the generated Swift bindings, inside
  `apple/Shared`. iOS and the iOS simulator join in M4.
- The server starts as one binary with modules for the API, the website,
  ingest, delivery and scheduling. Those split into separate processes only
  when load says so.

## Rust engine

The engine owns everything that isn't UI: the device's copy of the mailbox,
search, sync and the outbox. The apps call a small UniFFI API and draw what it
returns. In the spike, a row fetched from Rust cost about 1 µs, on both the Mac
and the iPhone simulator.

| Module | Does | Notes |
| --- | --- | --- |
| store | SQLite database: messages, threads, labels, bodies, attachment metadata, sync state, outbox | WAL mode; one writer thread and a pool of readers, so UI reads never wait on sync |
| search | Full-text search over subject, people and body text | SQLite FTS5 gives instant local results; the server covers mail not on the device |
| mime | Reads incoming email, builds outgoing email, works out threads (see "Threads and labels") | Shared with the server |
| sanitise | Turns email HTML into safe HTML for the web view | Forces an HTML parse, strips scripts, forms and event handlers, puts a CSP in `<head>`, and blocks remote URLs until allowed |
| sync | Change-log client: pulls changes since a version, applies them | See "Sync and offline queue" |
| outbox | Queue of actions taken offline, replayed in order | See "Sync and offline queue" |
| files | Attachment cache under a size budget, oldest evicted first | Large downloads are handed to the OS on iOS |

**The API is coarse and asynchronous.** Calls are `rows(view, range)`,
`message(id)`, `search(query)`, `apply(action)` and `sync_now()`. UniFFI maps
the async functions to Swift `async`.

**Change notices.** An observer callback tells the app which views changed, so
it reloads only the affected rows. The list asks for rows in visible-window
batches, not one call per row.

**What stays out of the engine:**

- the Keychain (the app passes tokens in);
- notifications and background scheduling;
- web views and text editing;
- anything the OS must own on iOS.

## Sync and offline queue

The server is the source of truth. Every change to a Mailbox bumps its
version number, and devices ask "what changed since version N?". Actions taken
offline apply on the device at once and replay to the server later, safely.
The wire-level detail is in the
[sync protocol spec](specs/sync-protocol.md).

**Pulling changes**

1. Each Mailbox has one counter that only goes up. Every Message and Label in
   it records the version at which it last changed
   ([ADR 0007](adr/0007-a-change-log-per-mailbox.md)). An app syncs every
   Mailbox its User can open, each on its own. Settings, Workspaces, Domains
   and Addresses are not synced this way: the app fetches them with ordinary
   API calls (`GET /v1/me`).
2. `GET /v1/mailboxes/{id}/changes?since=N` returns, in pages, the latest
   state of every Message and Label changed since N, plus deletion markers;
   the last page gives the new version
   ([ADR 0009](adr/0009-changes-return-latest-state.md)). Threads aren't sent:
   each Message carries its thread ID, and the device works out the rest.
3. A device keeps whichever copy of an object has the higher version, so
   seeing something twice is harmless.
4. Deletion markers are kept for 30 days. A device further behind than that
   does a Resync: it refetches the Mailbox's metadata in full, keeping the
   bodies it already has.
5. Nudges carry only the new version number. They come over a WebSocket while
   the app is open, and as a silent push through APNs otherwise. The device
   then calls sync itself.

**What lives on the device**

- **Metadata:** every Message in each Mailbox, on the Mac. How much the
  iPhone keeps is decided in M4.
- **Bodies:** recent messages and everything opened, fetched as raw messages
  by content hash and parsed on the device. They never change, so they are
  cached for good.
- **Attachments:** downloaded on demand, one part at a time, within the
  storage budget.
- **First sync:** the device notes the Mailbox's version, downloads its
  Labels, then Message metadata newest first, a page at a time, so the inbox
  is usable after the first page. It then pulls changes since the version it
  noted. Bodies follow in the background.

**Offline queue**

1. An action (archive, label, mark read, delete, send) joins the outbox with a
   device-generated ID, which doubles as its idempotency key.
2. The device keeps its copy of the server's state apart from the outbox, and
   shows the server state with the outbox's actions applied on top, so the UI
   changes instantly ([ADR 0010](adr/0010-outbox-replayed-over-server-state.md)).
   New changes from the server update that copy, and the outbox replays over
   it.
3. When online, the engine posts each Mailbox's outbox in order
   (`POST /v1/mailboxes/{id}/actions`), one batch at a time, and saves its
   drafts beside that, one at a time. The server applies
   each action once, even if it arrives twice, and returns a result per
   action with the new version. It remembers action IDs for 90 days.
4. A rejected action is dropped from the outbox, so its effect disappears at
   the next replay, and the app says why.

**Conflict rules**

- Flags and labels travel as add and remove operations, not whole lists, so
  changes from two devices merge.
- Other fields: the last change the server receives wins.
- Delete beats edit.
- A new message arrives with the Inbox label, so its thread shows in the
  inbox again, whatever happened to the earlier messages.
- Drafts: if two devices edit one draft, both copies are kept rather than one
  being lost.

**Sending, snooze and send-later are outbox actions too.**

- A send uploads the built message first, then names it by content hash. The
  action's ID stops a retry over a flaky connection from sending twice.
- The app shows "Waiting to send" until the server accepts the message.
- Snooze and send-later become scheduled jobs on the server, so they fire with
  every device off.

## Workspaces, Mailboxes and Addresses

A Workspace owns everything: its Domains, its Mailboxes and the bill. Users
exist outside Workspaces and join them, so one sign-in covers a family
Workspace and a work one ([ADR 0006](adr/0006-workspaces-own-mailboxes.md)).

```mermaid
flowchart LR
  user["User"] -->|member of| ws["Workspace"]
  ws -->|owns| domain["Domain"]
  ws -->|owns| mailbox["Mailbox"]
  domain -->|has| address["Address"]
  address -->|delivers into| mailbox
  user -->|has access to| mailbox
```

- **Workspace:** the unit that owns Domains and Mailboxes and is billed.
- **User:** a person, with their own passkeys, devices and sign-in address,
  the Address they signed up with. A User can belong to several Workspaces.
  A recovery address, added later and optional, must be at a domain outside
  all of them, so a locked-out User can still receive it.
- **Domain:** belongs to exactly one Workspace; a Workspace can have several.
- **Mailbox:** belongs to the Workspace. Users are given access to it: one for
  a personal Mailbox, several for a shared one. Each Mailbox has a primary
  Address, its default From address, and that Address's Domain is the
  Mailbox's home: the website lists it there. When a User leaves a Workspace,
  their Mailbox stays with the Workspace.
- **Address:** delivers into exactly one Mailbox in the same Workspace. Most
  deliver into a Mailbox at their own Domain; an Address at another of the
  Workspace's Domains can be pointed at it deliberately, such as
  `help@acme.co.uk` into the Support Mailbox at `acme.com`.

M1 builds this whole model into the database and the sync protocol, but its
website and Mac app allow one Workspace, one Domain and one Mailbox.

## Threads and labels

**Labels, not folders.** Mail is organised with labels only. Every Mailbox has
the system labels Inbox, Archive, Sent, Drafts, Junk and Trash, which nobody
can rename or delete; users add their own. Labels sit on individual Messages,
and a Thread shows the labels of all its Messages but those in Trash, so marking one
reply as Junk doesn't move the whole conversation
([ADR 0008](adr/0008-labels-on-messages.md)). Archiving a Thread replaces Inbox
with Archive on the Messages that carry it, except any in Trash
([ADR 0025](adr/0025-archive-is-a-system-label.md)). Deleting adds Trash and keeps the
other Labels, and a Message in Trash shows in no other View
([ADR 0035](adr/0035-deleting-adds-trash-and-keeps-the-other-labels.md)). Marking a
Message as Junk takes off every other Label but Sent
([ADR 0036](adr/0036-junk-keeps-no-other-label-but-sent.md)). A Message that would be left
with no Label goes to the Inbox
([ADR 0037](adr/0037-a-message-with-no-label-goes-to-the-inbox.md)).

**Threads.** Within one Mailbox, Messages are grouped by their `References`
and `In-Reply-To` headers. A reply whose subject, with "Re:" and "Fwd:"
stripped, differs from the thread's starts a new Thread, so replying to an old
message to raise something new doesn't bury it in an old conversation. The
cost is that a reply whose subject was edited on purpose splits off. A
message that arrives after its reply joins the reply's Thread, and when it
links two Threads they merge. A Message in Junk is alone in a Thread that nothing
joins, whether it arrived there or was marked. Taken out, it is threaded as if it had
just arrived. The server does the threading, so a Device offline shows the Message in
its old Thread until it reconnects.

## Server

One Rust binary sits in front of Postgres and object storage, with workers that
receive, send and schedule mail. Everything the apps need goes through one
HTTPS API, plus a WebSocket for live nudges. It is the only thing that reads or
writes Postgres ([ADR 0002](adr/0002-only-the-server-touches-postgres.md)).

| Part | Built with | Job |
| --- | --- | --- |
| API | Rust, axum | Sign-in, sync, actions, attachment upload and download, WebSocket nudges |
| Website | Rust, served by the same binary | posthouse.email: the marketing pages and the pages for managing a Workspace (sign-up, billing, custom domain setup with DNS records to copy, export) as one site |
| Database | Postgres | Workspaces, Users, Domains, Addresses, Mailboxes, message metadata, the change logs, outbox results, scheduled jobs |
| Blob storage | S3-compatible object storage | Raw messages and attachments, content-addressed, encrypted per Workspace in chunks under hidden names ([ADR 0018](adr/0018-stored-mail-encrypted-per-workspace.md)) |
| Ingest worker | Rust | Takes mail from the edge over LMTP; parses, dedupes, threads and stores it; bumps the version; nudges through Postgres `NOTIFY` |
| Delivery worker | Rust | Queues outbound mail to the edge; reads bounces; keeps the suppression list |
| Scheduler | Rust, Postgres job queue (`SKIP LOCKED`) | Snooze wake-ups, send-later, reminders, daily DNS checks |
| Search | Postgres full-text search for v1 | Mail not on the device; Tantivy if quality or speed need it |
| Push | APNs | Silent pushes for sync; visible alerts for new mail |

- **Sign-in:** passkeys, with a password fallback hashed with Argon2id. Each
  device gets short-lived access tokens and a revocable refresh token. The
  website and the apps share the posthouse.email domain, so one passkey works
  in both.
- **HTTPS:** Caddy, on the same server, gets and renews certificates and
  passes requests to the server on `127.0.0.1`. The server trusts
  `X-Forwarded-For` only from Caddy. Cloudflare serves DNS only: its proxy
  would see every request decrypted.
- **Custom domains:** the website lists the exact DNS records to add and checks
  them, moving the Domain through its stages (see [Custom domains](#custom-domains)).

## Mail server and deliverability

Mail enters and leaves through an edge we run on proven open-source software:
Postfix for SMTP, Rspamd for spam filtering. Everything behind it, signing
included, is ours.

Inbox placement is the hardest ongoing job, so outbound sending goes live
months before launch.

**Inbound**

1. Our MX hosts run Postfix: TLS, size limits, and a recipient check against
   the server, through a socketmap. Mail is taken for Addresses at Domains
   that are Verified or later, and `joel+anything@` goes to `joel@`
   ([ADR 0019](adr/0019-no-plus-in-addresses.md)).
2. Rspamd scores spam and checks SPF, DKIM, DMARC and ARC. Very high scores,
   and DMARC failures under `p=reject`, are refused during SMTP; the rest are
   tagged. Rspamd removes any copies of its own headers that a sender added.
3. Postfix hands the message to the ingest worker over LMTP. The worker
   answers only once the message is stored and committed, so a failure
   leaves it with Postfix to retry. Spam, and DMARC failures under
   `p=quarantine`, land under the Junk label instead of Inbox.

**Outbound**

1. The delivery worker DKIM-signs each message and hands it to an internal
   Postfix.
2. Rspamd scores it for spam.
3. It leaves from an IP pool chosen by the Workspace's standing.
4. Our outbound Postfix's own reports are parsed. An address that another server
   refused by name, since it doesn't exist, goes on its Workspace's list of
   [Suppressed addresses](sending-mail.md#suppressed-addresses). No other
   failure puts one there, and nor does a complaint.

**Hosting**

- **Hosts:** Hetzner for the first mail-edge servers and Vultr as the second
  provider.
  - Both open port 25 on request. Vultr also supports bringing our own IP
    range from a /24.
  - Ruled out:
    - DigitalOcean: port 25 never opens;
    - Google Cloud: blocked by default, with no request route;
    - Azure: enterprise contracts only;
    - Fly.io and Railway: no proper port 25 or reverse-DNS control.

**Dedicated IPs and resilience**

Our sending reputation lives on our IPs, so outbound mail uses dedicated IPs
that only we use and that outlive any one server. Inbound needs no reputation;
it relies on several MX hosts and on senders retrying.

| Concern | Plan |
| --- | --- |
| Sending IPs | Reserved IPs that attach to a server and survive its loss: Hetzner Primary or Floating IPs, Vultr Reserved IPs. Each is checked against blocklists before first use. |
| Losing a server | Move its reserved IP to a replacement; warm-up and reputation carry over |
| An IP gets blocklisted | Queued mail goes out through another already-warmed IP in the same pool while we delist |
| A provider outage | Sending IPs on both Hetzner and Vultr; the delivery worker routes to whichever is healthy |
| How many IPs | 2–3 per pool to start; more only as volume grows. Too many IPs at low volume never build reputation and look like filter evasion. |
| Pools | System mail, established domains, new domains, each on its own IPs, so one bad sign-up can't hurt everyone |
| Inbound | Two or more MX hosts on different providers. Senders retry for days, so a short outage loses no mail. Ordinary server IPs with stable reverse DNS. |
| Domain reputation | DKIM-signed per domain; Gmail judges the domain as well as the IP, so changing IPs never wipes the slate |
| Later: our own IP range | Register a /24 (256 addresses) with RIPE or ARIN and have Vultr or OVH announce it. The reputation then belongs to us and moves between providers. Worth it once volume is real. |

**Starting setup:**

- two reserved sending IPs on Hetzner and one or two on Vultr, for system mail
  and our own Workspaces during warm-up;
- MX hosts on both providers;
- the new-domain pool and our own IP range added later.

**DNS and authentication, from day one**

- **SPF and DKIM:** 2048-bit keys, rotated.
- **DMARC:** starts at `p=none` with aggregate reports, then moves to
  quarantine and reject.
- **Transport and identity:** MTA-STS and TLS-RPT, reverse DNS on every
  sending IP, BIMI later.
- **Custom domains:** the same records, checked by the website.

**Warm-up and monitoring**

- **Warm-up:** let customers in gradually, so volume per IP rises slowly over
  weeks.
- **Watch:**
  - Google Postmaster Tools;
  - Microsoft SNDS and JMRP;
  - Yahoo's complaint feedback loop;
  - blocklists such as Spamhaus;
  - DMARC reports.
- **Target:** complaint rate under 0.1%. Gmail and Yahoo's hard limit is 0.3%.

**Abuse controls**

- **Sending limits per Workspace** and per Domain, lower for new ones.
- **Outbound spam scoring.**
- **Automatic holds on anomalies:** sudden volume, many new recipients,
  sign-ins from new places.
- **Human attention:** `abuse@` and `postmaster@` mailboxes that a person
  reads.

The thresholds behind these controls are kept out of this public repository
([ADR 0003](adr/0003-public-repository-and-licence.md)).

## Domains

The service is called **Posthouse**. It uses two domains, each with one job:

| Domain | Job |
| --- | --- |
| `posthouse.email` | The brand, the website and our system mail (receipts, password resets). System mail goes out from posthouse.email itself; no subdomain. |
| `posthousemail.net` | Infrastructure only: the MX hosts (`mx1`, `mx2`), the SPF include (`_spf.posthousemail.net`), DKIM CNAME targets, MTA-STS, and reverse DNS for every sending IP. Only `postmaster@` and `abuse@` get mail there, [forwarded by Cloudflare](../infra/dns/README.md). |

The infrastructure domain is kept apart from the brand for three reasons.
Customers' DNS records point at it forever, so a rebrand or a website move
never asks them to change anything. If a compromised customer sends spam, the
reputation damage lands on the infrastructure domain, not the brand. And the
mail servers' DNS, certificates and access stay separate from the website's.

## Custom domains

Every Workspace is built on its own domains (`you@example.com`). There are no
addresses for customers at our domain, no usernames to claim and no free tier. Our own
domains carry only the brand, the website, our mail servers, our own mail and our system
mail (see [Domains](#domains)). Custom domains are still our biggest abuse
risk, because every domain sends from our shared IPs, so the guards below apply
from day one.

**Setup, on the website**

1. The user adds their domain.
2. We show the DNS records to add, with steps for their DNS provider where we
   can detect it, and one-click setup through Domain Connect where the
   provider supports it:
   - a TXT record proving they own the domain;
   - MX pointing at our MX hosts;
   - SPF including ours (`include:_spf.posthousemail.net`);
   - DKIM as CNAMEs to keys we host, so we can rotate keys without asking the
     user;
   - DMARC, starting at `p=none` if they have none;
   - optionally MTA-STS and TLS-RPT, as CNAMEs to our policy host.
3. The server checks the records and moves the Domain through three stages,
   in order:
   1. **Verified:** the TXT record proves ownership. Addresses can be created
      and old mail imported.
   2. **Sending-ready:** SPF and DKIM pass. Sending is allowed once the
      Workspace has paid.
   3. **Receiving:** MX points at us, so mail arrives directly. This is the
      last step of the staged switch-over, never a condition for using
      Posthouse before it.

**How it fits the system**

- A Domain belongs to exactly one Workspace, and a Workspace can have several.
  Each Domain records its stage, DKIM selectors and the last DNS check.
- Postfix asks the server whether the Address exists, ignoring any `+` part,
  and refuses mail for unknown Addresses during the SMTP conversation. A
  Domain takes mail from Verified on, so mail is never refused in the gap
  between MX moving and the next Check.
- Outgoing mail from a custom domain is DKIM-signed with that domain, so it
  passes DMARC even when the domain is set to reject.
- New domains send through the new-domain IP pool until they build a clean
  record.

**Guards**

- No mail is accepted or sent for a domain until ownership is proven.
- When a domain is added, it is checked against Spamhaus's domain blocklist
  (DBL); listed domains are refused. Newly registered domains wait for a
  review before they can send.
- Every Workspace pays before any of its mail is sent. New domains get sending caps,
  raised as they build a clean record.
- A scheduler job checks every domain's DNS daily. If the records stop
  pointing at us or the domain expires, the Domain drops back a stage, sending
  stops for it and the Workspace is told. It never drops below Verified: the
  Ownership record is needed only once ([ADR 0014](adr/0014-verified-is-the-floor.md)).
- When a Domain is removed, its Addresses are deleted and new mail for it is
  refused. Mailboxes and the mail in them stay; a Mailbox whose primary Address
  was on that Domain needs a new one, or becomes read-only.

**Later (v2): buy a domain during sign-up**

For people without a domain: "Don't have one? Pick one." We register it
through a registrar's reseller service and create every DNS record ourselves,
so there is nothing for the user to edit. It widens the market back out and is
the easiest setup of all.

**Open questions**

- [ ] Catch-all addresses, as an opt-in Domain setting? Cheap to build and
  popular.
- [ ] How shared Mailboxes behave once a Workspace has several Users: who sees
  whose read state, and roles.
- [ ] Bringing old mail: see [Import and migration](#import-and-migration).

## Import and migration

Nobody switches if their old mail stays behind, so moving in is part of v1.
This fits the "no IMAP" decision: that rule covers how our apps talk to our
server. During an import our server is the IMAP client, logging in to the
user's old provider, and nothing connects to us over IMAP.

A move has two parts: a staged switch-over, so the user can try us fully
before anything changes, and an import of their old mail.

**Staged switch-over**

Nothing changes for the user until the last step, so they can try us fully and
walk away at any point before it.

1. **Send from us.** They add the verification, SPF and DKIM records. During
   the switch, SPF lists both us and their old provider. Their mail still
   arrives at the old provider.
2. **Bring the mail in.** The import copies their old mail and keeps fetching
   new mail from the old provider, so the app shows everything.
3. **Use it for real,** for as long as they like.
4. **Point MX at us.** New mail now arrives directly. The import keeps fetching
   for a few more days, to catch mail still on its way to the old provider,
   then stops.

If they leave before step 4, their mail never stopped arriving where it always
did.

**Old mail**

| Method | Works for | Notes |
| --- | --- | --- |
| Server-side IMAP fetch | Nearly every provider | Best experience. Can keep fetching new mail until MX is switched, so nothing falls in the gap. |
| mbox upload | Google Takeout, Apple Mail and Thunderbird exports | No login, but slow for the user: Takeout can take hours or days to prepare. |
| Outlook .pst upload | Outlook desktop users | Needs a PST parser. Later. |

**Logging in to the old provider**

- **Gmail:**
  - Full sign-in through Google (OAuth) needs a "restricted" scope. Google
    then requires app verification plus a yearly independent security
    assessment (CASA).
  - App passwords avoid that, but the user has to create one.
- **Microsoft (Outlook.com, Microsoft 365):** password login is switched off,
  so it has to be OAuth. Microsoft's app verification is lighter than
  Google's.
- **iCloud, Yahoo, Fastmail:** app passwords.

**How it works on our side**

- **Import worker.** A server job that resumes where it stopped and stays under
  each provider's download limits; Gmail caps IMAP downloads per day.
- **No duplicates.** Messages are deduplicated by Message-ID plus a content
  hash, so re-running an import is safe.
- **Labels.** Gmail labels become our labels; IMAP gives them through
  Gmail's extension, and Takeout through the `X-Gmail-Labels` header. Other
  providers' folders become labels. Read and starred states carry over.
- **No alerts for imported mail.** It skips spam filtering, push notifications
  and the normal ingest path; it is stored in bulk and indexed for search.
- **Devices sync it gently.** Headers first, bodies fetched on open, so years
  of mail don't flood a phone. This ties into the device storage budget.
- **Storage.** A 15 GB Gmail account becomes 15 GB with us, so plan limits must
  account for imports.
- **No effect on deliverability.** Nothing is sent during an import.

**Plan**

- **v1:**
  - server-side IMAP import with app passwords (Gmail, iCloud, Yahoo,
    Fastmail);
  - mbox upload;
  - Microsoft OAuth;
  - the "keep fetching until you switch" mode.
- **Later:** full Gmail sign-in, once there are enough users to justify the
  yearly assessment.

**Open questions**

- [ ] Spike: can the Mac app import straight from Apple Mail's local store,
  with no provider login? macOS protects that folder, so it may need Full Disk
  Access.
- [ ] When to start Google's verification and the yearly CASA assessment for
  full Gmail sign-in.
- [ ] Storage limits per plan, including imported mail.

## Connected accounts (possible, post-launch)

Most people have a work account they can't move. Connected accounts let the
Mac and iPhone apps show a Gmail account next to the user's Posthouse Mailboxes,
and Microsoft 365 later, so nobody needs two mail apps. Not part of v1; a
candidate for the first release after launch.

**Design: in the apps, not on our server**

- The apps talk to Gmail directly through Google's Gmail API, with the user's
  own Google sign-in (OAuth). Work mail goes between Google and the device and
  never reaches our servers.
- It is the same model as Apple Mail, so company admins are more likely to
  allow it. Workspace admins can still block third-party apps.
- No server-side connection. That would put company mail on our servers and
  bring Google's yearly security assessment (CASA).

**In the engine**

- A Gmail connector in the Rust engine syncs into the same local SQLite store,
  search index and offline queue, so the UI treats both kinds of account the
  same. Written once for Mac and iPhone.
- Sync uses Gmail's history API ("changes since history ID N"), close to our
  own "changes since version N". When a history ID expires, the connector does
  a full resync.
- Gmail labels map one-to-one to ours. Actions (archive, read, label, delete)
  go through the offline queue and replay against the Gmail API.
- Sending goes through the Gmail API, so Google sends the mail as the user.
  Our IP pools and sending guards are not involved.
- Each account keeps its own labels; a unified inbox is optional.

**Notifications**

- Gmail announces changes through Google Cloud Pub/Sub, which needs a server
  endpoint. The device registers the watch with its own token; each ping
  carries only the email address and a history ID, never mail.
- Option A: a small push relay on our server turns each ping into a silent
  APNs push to that user's devices.
- Option B: no relay. The Mac checks while running, and the iPhone relies on
  background refresh, so alerts can be late.

**Google's rules**

- Reading Gmail is a "restricted" scope, so the app needs Google's
  verification.
- Google's policy may exempt apps that keep the data on the device from the
  yearly security assessment. To be confirmed before we commit.
- If a Workspace admin blocks the app, sign-in says so plainly instead of
  failing silently.

**Later: Microsoft 365 and Outlook.com**, through Microsoft Graph, with the
same pattern and Graph's change notifications for push.

**Open questions**

- [ ] Does Google's security assessment apply to an app that keeps Gmail data
  only on the device?
- [ ] Notifications: run the push relay (option A), or accept late alerts on
  iPhone (option B)?
- [ ] Unified inbox by default, or separate accounts?

## Mac app

AppKit drives the window, the list and the editor; SwiftUI handles settings
and smaller panels. Everything else comes from the engine. The native spike
matched GPUI's speed (0 missed refreshes over 600 key presses), and screen
readers saw the list, the email and the editor with no patches. The app
supports macOS 26 and later.

| Part | Built with | Notes |
| --- | --- | --- |
| Mail list | `NSTableView` | Fixed row height, reused cells, rows fetched in visible-window batches. SwiftUI `List` missed most refreshes at 100k rows. |
| Reader | `WKWebView` | Scripts off, CSP from the engine's sanitiser, remote images blocked until allowed per sender, links open in the browser |
| Composer | `NSTextView` | Rich text, spellcheck, grammar, the system's Japanese and other input methods, undo |
| Quoted original | Read-only `WKWebView` under the editor | Never imported into the editor: the spike showed import breaks layout and takes up to 270 ms |
| Sending | Engine | The editor exports HTML, the engine inlines its CSS, appends the quote and builds the message |
| Search | `NSSearchField` + engine | Local results as you type; server results fill in |

- **Keyboard first.**
  - `j`/`k` move, `e` archives, `#` deletes, `!` marks as Junk, `l` chooses a Label, `r`
    replies, `a` replies to everyone, `f` forwards, `/` searches, `⌘K` opens a command palette.
  - Keys travel the normal responder chain. Keys the email view doesn't use
    reach the list (shown in the spike).
- **Windows.** One main window; drafts open in their own window or tab.
- **Accessibility.** It comes from the native controls. A VoiceOver
  read-through by a person is still pending.

### Writing a message

- **A new message** opens in a window of its own: File > New Message (`⌘N`) or the toolbar. It is
  from the Mailbox on show, whose primary address is on a line of its own below the subject. It has
  To, Cc, Bcc, a subject, plain text and attachments.
- **It is kept** in the engine's store within a second of a change, and saved to the server four
  seconds after the last one, on `⌘S`, and when its window closes or the app quits ([ADR
  0038](adr/0038-a-draft-is-kept-where-it-is-written.md)). One with attachments waits a second more
  for each 250 KB, since every save uploads all of it. Quitting waits up to three seconds for
  the last saves to reach the server, if it can be reached. The rest go at the next launch. The line
  at the foot says how far the draft has got, and why it waits. VoiceOver hears that line only when
  there is something to do. Signing out waits the same three seconds, before it counts what would be
  lost.
- **One begun and then emptied** goes as its window closes, as if it had never been begun. If it had
  already been saved, it is deleted for good, and not moved to Trash. A save the server hasn't heard
  of is withdrawn.
  One opened from Drafts and emptied stays, and so does what another Device has made of it.
- **Nothing that syncs changes an open draft.** Its text is set once, as the window opens.
- **An input method's unfinished word** is left alone. It is kept on this Mac as it shows, within
  the same second as other typing. Nothing is saved to the server until it is done, and until then
  the line at the foot says "Edited". Closing the window takes it as it shows.
- **macOS writes nothing into a draft by itself.** Its grey guess at the next words, or at a sum, is
  off: it goes into the text as an unfinished word does, with no mark to tell it by, so it would be
  kept, and would hold up saving. Writing Tools show what they would write in a panel, and aren't
  offered in To, Cc and Bcc. Spelling, quotes and dashes are corrected as the person has set.
- **In To, Cc and Bcc** nothing is corrected or replaced as it is typed: a curly quote isn't one
  that a header reads. Each field undoes only its own typing.
- **The keyboard stays with the draft.** After a question on another window, such as whether to sign
  out, the window and the field that had the keyboard have it again. If the server ends the sign-in,
  the sign-in window comes up behind the draft.
- **Each line above the text** grows to three lines, then scrolls a whole line at a time. A line
  break pasted between people stays, at the end of a paste too, and parts them as a comma does. In
  the subject it becomes a space. Tab and Return go on to the next, and `⇧Tab` back.
- **The Drafts View:** a double-click, Return or File > Edit Draft (`⌘O`) opens the draft to be
  written, and a click or Space shows it in the reader, which has a button to edit it. Opening one
  that has a window brings that forward. One that is still downloading says so in a small window,
  and closing that gives up on it. One with formatting can't be edited yet, nor one that quotes a
  message in another app's way, and it says so.
- **Commands:** a draft can be starred, labelled, marked as read and deleted. It can't be archived
  or marked as Junk. Deleting one, from its window (`⌃⌘⌫`), the list or the reader, keeps what was
  typed, closes the window and puts the draft in Trash. If its latest text is too large to save, it
  asks first, since only what was saved before can go there. If the list shows what another Device
  made of the draft, only that is deleted, and the window stays.
- **In Trash** a draft can't be edited until it is moved out. Its window, if another Device put it
  there, shows the text to be read and copied, with all that was typed, and says why.
- **If the text can't be kept,** as when the disk is full, closing the window, quitting or signing
  out asks first. So does closing or quitting with a new draft that can't be saved, such as one over
  25 MB: it shows nowhere, so it can't be opened again. Nothing can be typed while a window closes.
  If the server ends the sign-in, the window stays, so that the text can be copied, and nothing in
  it goes to whoever signs in next. The person agrees for that one attempt: if they then cancel, or
  a quit is called off, the next asks again. A window has one question up at most.
- **A draft that shows nowhere,** as when the app was killed with one over 25 MB open, has its
  window opened again at launch.
- **Attaching.** File > Attach Files… (`⇧⌘A`) or the paperclip chooses files. They can also be
  dropped anywhere in the window, or pasted into any field. A pasted picture becomes a file, unless
  what was copied has words too, which are pasted as text. A file is copied into the engine's folder
  before it shows in the list, so the original can then be moved or deleted. A folder, an app or
  other package, and a file that iCloud hasn't downloaded are refused, and the line at the foot says
  why. So is the same file twice. An alias that is chosen attaches what it stands for. macOS often
  lets the app read only the alias if one is dropped, and then the line asks for the original. A
  file that another app has yet to write, such as a photo dragged from Photos, is waited for, for a
  minute at most. So is an attachment dragged from a message, for as long as it downloads. If a file can't be added as its window closes, or the app quits, the window stays
  to say so.
- **Too large.** A file is measured with the rest of the message, as it would be sent. If it doesn't
  fit in 25 MB, it isn't added, and the line at the foot names it and says how large a file still
  fits. Text typed later can still take the message over the limit, and Send then says so and puts
  the keyboard on the attachments.
- **The attachments** are a list below the text, with four lines at most before it scrolls. `⌃Tab`
  goes from the text to it, since Tab types a tab there. Return or a double-click opens one, Space
  shows it in Quick Look, and Delete takes it out. `⌘Z` in the text or the list undoes adding or taking out a file, in turn with the
  typing. What opens is a locked copy, so that nobody edits it and thinks that the draft has the
  change. The copies go at the next launch, and once signed out.
- **While a large draft uploads,** the line at the foot says how much of it the server holds, with a
  bar. Everything else goes on, and closing the window or quitting stops nothing: it goes on from
  there, at the next launch if need be ([engine.md](engine.md#uploading-a-large-draft)).
- **Not yet:** there is no word when another Device's version was kept as a second draft (POST-80).

### Replying

- **Reply** (`r`, `⌘R`) and **Reply All** (`a`, `⇧⌘R`) are keys in the Thread list and the reader,
  and are in the Message menu, the toolbar and the menu that a right-click on a Message's header
  shows, open or closed. Reply All is off when it would reach nobody that Reply doesn't. Holding a
  key down begins one reply.
- **Which Message:** in the reader, the one whose header or body has the keyboard, or else the newest
  that is open. From the list, the selected Thread's newest. Drafts, messages waiting to be sent and
  mail in Trash can't be replied to, and are passed over unless one of them has the keyboard, when
  the commands are off. Mail in Junk can be.
- **The window** is a draft's, with who it is to and its subject filled in, and the caret at the top
  of the empty text. Below the text are a line that says who wrote the original and when, and then
  the original as it looked.
- **One page** (`ComposerPage`) holds the text and the quote, and scrolls as one. The quote is a
  `MessageWebView`, as in the reader: as tall as what it holds, white in dark mode, and never in the
  editor. Its place moves as the text grows, and it isn't laid out again. A message that quotes
  nothing has only the text, as before.
- **The quote can be read and copied, not changed.** Its links do nothing, since a click there is as
  likely meant for the text. Remote images are hidden, with no way to load them, and a line says so.
  Those who get the reply can load them. If the original was empty, only the line that says who wrote
  it shows.
- **Keys.** `⌃Tab` goes from the text to the quote, and Tab from there to the attachments. In the
  quote Space, the arrows, Page Up and Down, Home and End scroll the page. From the text, Page Up and
  Down, Home and End do.
  `⌘Z` is for the text wherever the keyboard is, and so is Find, which doesn't look in the quote. A
  file dropped on the quote is attached.
- **While the original downloads,** the same small window as for a draft says so, and closing it gives
  up. If it can't be had, as when offline, that window says why, and goes once the reply is asked for
  again.
- **A reply that nobody touched** closes without a question and leaves nothing. Any change to it, its
  recipients alone too, is kept as for any draft, and one put back as it began goes as its window
  closes.
- **Too large.** The quote counts towards the 25 MB, and it can't be taken out. An original too large
  to send back is quoted in part, and a line above it says so. If the reply is still too large, the
  line at the foot says that the quote counts.

### Forwarding

- **Forward** (`f`, `⇧⌘F`) is wherever Reply is, and for the same Message. The window, the quote
  and its keys are a [reply's](#replying), and so is what happens to one that nobody touched.
  Recipients alone, or a file taken out, count as a change.
- **The window** opens with the caret in To, which is empty. The subject says `Fwd:`. Above the
  original are lines that say who sent it, when, its subject and to whom, and its attachments are
  the draft's, to be opened, taken out and put back as any.
- **It starts a conversation of its own.** The original's Thread stays as it was, and isn't marked
  as Answered.
- **While its attachments download,** the small window shows how much has come, with a bar, and
  says so if the connection was lost. Closing it gives up. What came is kept, so asking again goes
  on from there. No draft opens until all of them are here.
- **Too large.** The attachments that fit in 25 MB with the quote come along, in order. A line
  above the list names the others, with the size of each, and says why. No more than 300 come along,
  and it says that too. Of more than six it names five, and how many others there are. Its tooltip
  and VoiceOver name them all, up to 100. It is there whenever the draft is open on the Mac that
  began it. On another Mac that isn't known.

### The attachments of a message

- **In the Thread list** a paperclip marks a Thread with an attachment, and in the reader a closed
  Message that has any.
- **In the reader** they are above the body of an open Message, received, sent or a draft: how many
  and how large, then each with its icon, name and size. The first six show, with a button for the
  rest if there are more than seven. Pictures that the text shows aren't listed.
- **Nothing large downloads by itself.** A Message whose attachments hold up to 1 MiB together comes
  with them. Otherwise each has a button to download it, and opening, looking at, saving or dragging
  it does that first. Its line shows how much has come, with a button to stop that, and it goes on by
  itself after a lost connection ([engine.md](engine.md#attachments-of-a-message)). VoiceOver says
  when it is done.
- **What goes wrong** is said on a line below it, with Try Again, which does what was asked: opens it,
  or asks again where to save it. One of several goes to the folder they chose. Offline, one that is here opens, and the rest say that
  they aren't downloaded.
- **Keys.** Tab goes to the list. Return or a double-click opens what is selected, Space shows it in
  Quick Look, and Escape stops its download. Moving through the list with Quick Look open downloads
  nothing: one that isn't here shows only its name. The keys for mail, such as `e`, still work there. The
  File menu has Open Attachment, Quick Look Attachment (`⌘Y`), Save Attachment… and Save All
  Attachments…, and so has a right-click on one, and VoiceOver's actions for it.
- **Saving.** One is saved where the person says. Several go in a folder, one after another. Each can
  be dragged to Finder or into a draft, and is downloaded once it is dropped. Saving one replaces only
  the file that the panel asked about: if another has that name by the time it is written, nothing is
  replaced, and its line says so. Saving several never replaces a file: the new one gets a number. Nor
  does dragging. Finder picks a name that is free as it is dropped, and if another file has it before
  the download ends, its line says so, since the sandbox lets the app write under no other name there.
- **Closing and quitting** while one is on its way (`FilesUnderWay`). Closing the last window doesn't
  quit the app, and the main window comes back if one can't be saved. Quitting or signing out gives
  them three seconds, then asks whether to lose them. No wait is endless, since a download gives up
  when the server can't be reached.
- **Its name is the sender's to choose,** so `AttachmentName` takes out what can't be seen, what turns
  text round, what means something in a path, and dots at either end. A character that Unicode doesn't
  have becomes `_`, and a letter keeps ten marks at most, or the Mac's own disk would refuse the name.
  A run of spaces becomes one, and
  a long name loses its middle, so its ending always shows. The icon and the kind go by that ending,
  as macOS does, and not by the type the sender gave. One with no name is called by its type.
- **In quarantine.** Every file opened, looked at, saved or dragged out is marked as an email
  attachment (`com.apple.quarantine`), so macOS warns before it opens an app or a script. What opens
  is a locked copy, and what is saved is the person's to change. Neither is the engine's own file.
- **The sandbox** lets the app write only where the person chose
  (`com.apple.security.files.user-selected.read-write`).

### Deleting for good

- **Only in Trash.** `#` in the Trash View, or Message > Delete Forever…, is for the Thread's
  Messages in Trash, and leaves the rest of it. Delete Message Forever…, there and in the menu that
  a right-click on an open Message's header shows, is for the one. Neither has a key or a button:
  beside Move Out of Trash, one more bin would say too little of what can't be undone. There is no
  Empty Trash yet.
- **It asks first,** on the window, says how many go and that it can't be undone, and Return and
  Escape both cancel. Holding `#` down asks nothing.
- **What goes** is what the person was asked about. Mail that has left Trash meanwhile stays, and so
  does a draft that says something else by then. They are told, whether that is all of it or some.
  Mail that comes to Trash meanwhile stays too.
- **Offline** it goes from this Mac at once, and from the server and other Devices later. If another
  Device had taken it out of Trash first, it comes back.
- **The next Thread** is selected, and the reader and the keyboard follow, as for
  [deleting](#deleting). After the last, the list says "No Mail in Trash".
- **There is no undo.** What was done to the mail before leaves the Edit menu too, unless it was
  done to other mail as well. VoiceOver says "Deleted forever".
- **A draft open in a window** can be deleted so once it is in Trash. The window stays, with its
  text, and says that the draft was changed or deleted outside the window. Nothing keeps the text unless the
  person goes on writing, which makes a new draft.

### Archiving

- **Keys:** `e` archives, in the Thread list and the reader. The Message menu
  (`⌃⌘A`, as in Mail) and the toolbar do the same. Holding a key down archives one
  Thread, not the whole Inbox.
- **Which Thread:** the one that marking acts on, below. Only a Thread with a
  Message in Inbox can be archived. The commands are off for any other, and in a
  Mailbox whose server hasn't given it an Archive yet.
- **The next Thread** is selected as soon as one is archived from the Inbox on show:
  the one below it, or above it when there is none below. Threads still on their way
  out are passed over. After the only one, nothing is selected and the list says "No
  Mail in Inbox".
- **The reader** opens that next Thread too if it showed the one archived, whichever
  pane the key was pressed in, and it becomes Read by the usual rule. After the only
  one, the reader is empty. The keyboard stays in its pane, except that an empty
  reader gives it to the list. Archiving a Thread that the reader doesn't show opens
  nothing.
- **In another View** the Thread stays, and so do the selection and the reader.
- **Undo** puts back the Labels each Message had. The selection and the reader stay
  where they are.
- **A reply** arrives in Inbox, so its Thread shows in both Inbox and Archive.

### Deleting

- **A Thread:** `#` deletes it, in the Thread list and the reader. The Message menu
  (`⌃⌘⌫`) and the toolbar do the same. Every Message goes to Trash, sent ones included.
  The next Thread, held keys and undo work as for archiving, but in every View, since a
  deleted Thread leaves them all. It leaves the reader whatever View is on show. As with
  archiving, the Thread goes as it is when the change is made, a reply that has just come
  included, but for any of it in Junk ([below](#junk)).
- **One Message:** each open Message has a button for it, and the Message menu has
  Delete Message (`⌥⌃⌘⌫`), for the Message with the keyboard. While the keyboard is in the
  reader but in none of them, it is for the reader's only Message, if it has one. Only that
  Message goes, even if a reply has come that the reader has yet to show. When it was the
  last one left, the next Thread is selected as after deleting the Thread.
- **A Thread partly in Trash** shows the rest, and one line above them, such as "3
  messages in Trash". A click, Return or Space shows those among the rest, each with a
  mark, and hides them again. They stay in Trash. Commands on the Thread leave them
  alone.
- **In the Trash View** a Thread shows its Messages in Trash, and the line counts those
  that aren't. The menu's and toolbar's Delete become Move Out of Trash, and a Message's
  button too. That goes on to the next Thread as well. A Message with no Label but Trash
  comes out to the Inbox ([ADR 0037](adr/0037-a-message-with-no-label-goes-to-the-inbox.md)).
  Nothing there can be archived, and `#` [asks to delete for good](#deleting-for-good).
- **A Thread deleted elsewhere** stays in the reader, marked as in Trash, as one that
  leaves its View does. A reply to it then joins what is on screen.
- **Without a Trash** in the Mailbox, the commands are off.
- **Not `⌘⌫`,** Finder's key: a menu takes its keys before a text field does, even while
  the item is off, and there it deletes to the start of the line.

### Junk

- **One Message** is marked, never a whole Thread. In the reader it is the one that Delete
  Message is for, and each open Message has a button. In the list it is the selected
  Thread's only Message, or in the Junk View its only one in Junk, not counting any in
  Trash. For a Thread of several the commands are off there, since it doesn't say which is
  meant.
- **Keys:** `!` marks as Junk, in the Thread list and the reader. The Message menu (`⇧⌘J`,
  as Mail's Move to Junk) and the toolbar do the same. For a Message in Junk those two and
  its button become Mark as Not Junk, and `!` does nothing.
- **Marking as Junk** takes off every Label but Sent. When that leaves nothing more of the
  Thread to mark, the next Thread, the reader and held keys work as for archiving, in every
  View that the Message leaves. Otherwise the reader stays on the rest.
- **Marking as not Junk** puts the Message in the Inbox, and goes on to the next Thread in
  the Junk View.
- **Its Thread** changes once the server has heard. Until then the Message is among the rest
  of its old Thread, with a mark, and the Junk View lists that Thread. The selection then
  goes with the Message to its new Thread. So does the reader if it showed the same Thread,
  opened from the View on show, or a Thread with nothing left in it. The Message stays open,
  with its images, where it was on screen, and those it joins are closed. A reader opened
  from another View stays on the rest of the Thread.
- **Commands on such a Thread** (archiving, deleting, marking as read and starring) are for
  its Messages in Junk alone from the Junk View, or in a reader opened from there. From any
  other View they are for the rest alone. The list goes on to the next Thread only if this
  one leaves the View, so not while other mail keeps it there. A delete takes it out of the
  reader once nothing is left of what the reader has it for. A Thread whose mail is all in
  Junk is for all of it from any View. Mail in Trash is apart, as [above](#deleting).
- **Undo** puts back the Labels the Message had, and the server threads it again. An undo or
  a redo that puts it back in Junk also takes it out of Inbox and Archive, wherever another
  Device has moved it since.
- **In Trash** nothing is marked. A Message in Junk and Trash both shows in Trash, and goes
  back to Junk when it comes out.
- **Without a Junk** in the Mailbox, the commands are off.

### Labels

- **Making one:** the `+` at the foot of the sidebar, New Label in the Mailbox menu, or the menu
  on any row of the sidebar. The `+` is off while no change is taken. On the row of a Label a
  person made, or of a name that no Label has, New Label Under starts the name with that one. It
  isn't on System labels' rows. The place the Label goes to is expanded, so it shows.
- **Renaming and deleting:** the menu on the Label's row, or the Mailbox menu for the Label
  whose View is on show. System labels have neither.
- **A name** that won't do is refused as it is typed, with why, and the button is off until
  it will: one taken, in any case, or too long. One that ends in a `/` waits for the rest, and
  says nothing. The rule is
  [the spec's](specs/sync-protocol.md#6-messages-and-labels). One taken by another Device
  while this one was offline is explained below the Thread list, and its mail
  [gets the other's Label](specs/sync-protocol.md#labels-made-on-two-devices).
- **Nesting:** a `/` in a name nests a Label under another in the sidebar, at any depth. A name
  that others are nested under and no Label has is a grey row, which can't be picked.
  Each row can be collapsed, and stays so until the app quits, whether its Label is renamed or
  deleted, a grey one's name becomes a Label's, or what it is under is renamed. Renaming a Label
  moves along those that the sidebar shows nested under it, or none if one can't move. Deleting
  one leaves them.
- **Deleting asks first.** It says that the Label comes off every Message, that no mail is
  deleted, and that a Message with no other goes to the Inbox. Return and Escape both cancel. If
  its View is on show, the Inbox of the same Mailbox takes its place, and the reader keeps its
  Thread.
- **Putting one on a Thread:** `l`, in the Thread list and the reader, opens a list of the
  person's Labels. Typing narrows it to those whose names hold each word, the arrows move,
  Return puts the one highlighted on the Thread or takes it off, and Escape closes. A name
  that no Label has can be made there and put on. The keyboard stays in the field, so VoiceOver is
  told which is highlighted, and whether the Thread has it. The Message menu (`⌃⌘L`) and the
  toolbar open it too, and the menu's Labels lists them all.
- **Which Messages:** those that [the other commands](#junk) on the Thread are for. A Label
  that only some of them have shows a dash, and choosing it puts it on the rest. Mail in Trash
  or Junk takes none, so there the commands are off.
- **Taking one off** in that Label's own View goes on to the next Thread, as archiving does.
  A Message with no other goes to the Inbox.
- **Undo** takes a Label off the Messages it was put on, or puts it back. Making, renaming and
  deleting a Label aren't undone.

### Read and Starred

- **Read.** A Message becomes Read once its body has been on screen for one
  second: its web view shows, at least a line of it is in view, and the window can
  be seen. A closed Message has no body, so it stays unread, and `j` and `k` only
  move the selection. A Message marked as unread while it is open stays unread
  until it is opened again.
- **Keys:** `u` marks as read or unread and `s` stars, in the Thread list and the
  reader. The Message menu (`⇧⌘U` and `⇧⌘L`, as in Mail) and the toolbar do the same.
- **Which Thread:** the reader's while the keyboard is there, otherwise the one
  selected in the list.
- **Which Messages:** marking a Thread as read, or taking its star off, is for all
  of its Messages. Marking it as unread, or starring it, is for the newest. Those in
  Trash count only in the Trash View, and there they alone do. A Message in Junk that is
  still among others counts [as for the other commands](#junk).
- **Undo** makes the opposite change to the Messages that changed. A Message that
  became Read by itself has nothing to undo.
- **A change the outbox gave up** is explained below the Thread list until the
  person presses OK.
- **Signing out with changes waiting** says how many would be lost, or that some may
  be when the store can't say, and Return cancels. Once the person agrees, no more
  changes are taken unless the sign-out fails, and any taken since the question was
  put are asked about too.
- **A sign-in that ends with changes waiting,** because the Device was revoked or not
  used for 90 days, still deletes the store. The sign-in screen says how many
  changes may not have reached the server, or that some may not have, and that any
  that didn't are lost. It says so until the next sign-in, even if the app quits
  part-way through the delete. Only that number is kept. VoiceOver reads it as the screen
  opens.

### The Mac app in M1

M1's app reads mail and changes nothing on the server: Actions and composing
arrive in M2.

- **Sandboxed** from the start, with only the outgoing network allowed, so
  the store never has to move into a container later. The engine's data is
  in the container's `Application Support/Engine`.
- **One window, three panes** in an `NSSplitViewController`: a sidebar of
  each Mailbox with its Labels, the Thread list, and the reader. Pane sizes
  and the sidebar's collapsed state are remembered.
- **A Thread list row** shows its people without the Mailbox's primary
  address ("me" if no one else is left), a count when the Thread has more
  than one Message, the subject, the snippet in grey, and the date: the time
  today, otherwise the weekday or date. Unread rows are bold, with a blue
  dot.
- **The reader** gives each Message a native header and, once it is opened,
  its own `WKWebView`, since the sanitiser makes one page per body. The
  newest Message is open; earlier ones are one line each until clicked.
- **Remote images** stay hidden behind a bar whose "Load images" allows them
  for that open only: they stay while the Thread is shown, even if their
  Message is closed and opened again, and are hidden again once another
  Thread is opened. Every link goes to the default browser; the web view
  never navigates, and `mailto:` does nothing until M2.
- **Keys:** `j`/`k` and the arrows move, Return or Space opens, Tab moves
  between panes, `⇧⌘N` syncs now (as Mail's Get All New Mail), leaving `⌘R`
  for Reply.
- **Several Mailboxes**, in one Workspace or more, are listed in the order they were made. The app
  opens at the first one's Inbox. A new message is from the Mailbox on show, or the last on show if
  the main window is closed, and its From line says which. The reader empties as another Mailbox is
  picked. A notice of a change given up, and the question for a new Label's name, name the Mailbox
  when there is more than one.
- **The sidebar** heads each Mailbox with its primary address ("Mailbox"
  without one), on two lines where one is too narrow, then lists its System
  labels in a fixed order (Inbox, Archive, Sent, Drafts, Junk, Trash) and its
  Labels A–Z, [nested](#labels), with no counts.
- **Empty Views** say "Getting your mail…" until first sync is done, then
  "No Mail in Junk" and so on.
- **Live changes** keep the selection on the same Thread and hold the
  scroll position. A Thread that leaves the View stays in the reader until
  another is picked, or another Mailbox, unless it was [archived](#archiving), [marked as Junk or as
  not Junk](#junk), or [deleted or moved out of Trash](#deleting) here.
- **Dark mode** applies everywhere but mail bodies, which keep a white page.
- **Sync status** sits at the foot of the sidebar, never as an alert. A
  revoked Device returns to the sign-in screen with a line saying why.
- **Signing out** is in the Posthouse menu and asks first.
- **The Device** is named after the Mac's name, with platform `mac`.
- **Sentry:** the app has its own project, with the DSN in its Info.plist and
  releases named `mac@<version>+<build>`. Debug builds report as the
  `development` environment. Reports carry crashes and the errors the app and
  the engine report, with their warnings before them as breadcrumbs, and
  nothing else: no sessions, hangs, tracing, screenshots, the SDK's own
  breadcrumbs or user context. Every event is scrubbed as the server's are:
  addresses, URLs, our tokens, IP addresses and home folder names are
  replaced, and what a crash or exception said is removed. An uncaught
  exception, which AppKit would log and carry on past, quits the app and is
  reported.
- **Tests** cover the app's own logic (row formatting, sidebar order, keeping
  the selection) and one test per point where it uses the engine, and the
  views' wiring in a test bundle with no host app. Apple CI builds the app
  and runs them. VoiceOver and Japanese input are checked by hand.

## iOS app

The iPhone app has its own screens on the same shared Swift package and Rust
engine. Its extra work is living within iOS's background and storage limits.
In the simulator spike, the unchanged engine built 100,000 messages in 31 ms
and searched them in under 2 ms; the app binary was 180 KB.

**Shared with the Mac** (the `apple/Shared` package)

- the engine wrapper and models;
- the reader web-view setup and sanitising;
- composer logic: HTML export, CSS inlining, quoting;
- settings and sign-in screens.

**iPhone-specific**

- **Screens:** SwiftUI, with UIKit where it earns it. The list's speed at 100k
  rows on iOS still needs measuring; `UICollectionView` is the fallback.
- **Composer:** `UITextView` rich text, with the quoted original below in a
  read-only web view, as on the Mac.
- **Background sync:**
  - silent push (APNs) wakes the app for a short sync;
  - `BGAppRefreshTask` covers the gaps;
  - the engine must stop cleanly mid-sync and resume.
- **Large attachments:** a background `URLSession`, so downloads continue while
  the app is suspended.
- **Storage:** a budget setting, with old bodies and attachments evicted first.
  The database uses the "until first unlock" data protection class, so push
  sync works while the phone is locked. The tokens use the same class, on
  this Device only, and the data directory is kept out of backups
  ([ADR 0023](adr/0023-tokens-in-the-keychain-after-first-unlock.md)).
- **Notifications:** the server sends a new-mail alert. A notification service
  extension fetches the sender and subject, so the content isn't in the push
  payload.
- **Testing:** in the simulator, which can also send fake pushes
  (`simctl push`).

## Security and privacy

Two things are treated as hostile until proven otherwise: email content and
the network. The design keeps both away from users' data.

- **Email content:**
  - scripts never run;
  - the engine sanitises every body before display, under a CSP;
  - remote images and tracking pixels stay blocked until the user allows a
    sender;
  - a link shows its real address before it opens.
- **Credentials:**
  - tokens live in the Keychain on Apple devices;
  - the server stores Argon2id password hashes and passkeys;
  - every device's access can be revoked from the website.
- **Encryption:**
  - TLS on every connection, including server to server where the other side
    supports it (MTA-STS);
  - at rest, per-Workspace keys wrap the stored messages and attachments;
  - on devices, iOS data protection and FileVault cover the database.
- **Data handling:**
  - users can export a Mailbox as mbox, and delete their User or a Workspace;
  - deleted mail is hidden in object storage for 15 days before it goes, and
    what the database held about it stays in backups for up to about 32 days. A
    sent message's Delivery, with its recipients, stays as long as its Mailbox
    ([deleted mail](deleted-mail.md));
  - logs, metrics and error reports never contain message content;
  - an audit trail records every change to a Workspace's people and setup,
    and every sign-in, but never mail. It is kept 12 months, including
    after a User or Workspace is deleted
    ([ADR 0015](adr/0015-audit-by-trigger.md),
    [ADR 0016](adr/0016-audit-entries-kept-12-months.md)).
- **Later features that send content elsewhere** (for example AI triage) are
  opt-in, and say where the data goes.

## Build order and open questions

The order of work, milestone by milestone, is in the [build plan](build-plan.md).
Build the engine and the server's sync path first. Start outbound sending as
early as possible, because IP reputation takes weeks to build and can't be
rushed.

1. **Foundations.** Set up the repo, the `protocol` and `mime` crates, and the
   engine's SQLite store. Compile the engine into the shared Swift package; the
   Mac app shows local test data.
2. **Receive and sync.** Add Workspaces, Users and Domains (verification and
   daily DNS checks) and the API, Postgres and the change log, and
   Postfix-to-ingest. The engine's sync client means the Mac app reads real
   mail.
3. **Outbound edge, started early.** Set up hosts with port 25 open, DKIM and
   DNS, and IP pools. Warm up by sending our own mail.
4. **Offline queue and sending.** Add actions (archive, delete, labels, read),
   the composer with the quoted original, send with retry safety, and drafts.
5. **iPhone app.** Build it on the shared package, with silent-push sync,
   background tasks and the storage budget.
6. **Search and time features.** Add search (device plus server), snooze,
   send-later and reminders.
7. **Ready for others.** Add the staged switch-over and import, billing (every
   Workspace pays), abuse controls and monitoring; then a private beta. Domain
   sales during sign-up come in v2.
8. **Possible, post-launch.** Connected accounts: Gmail first, then Microsoft
   365. See [Connected accounts](#connected-accounts-possible-post-launch).

**Open questions**

- [ ] Written confirmation from each host that hosting other people's
  mailboxes is allowed.
- [ ] Mac distribution: Mac App Store, or Developer ID outside the store?
- [ ] Billing: on the web only, or also through Apple's in-app purchase? It
  decides how the iPhone app handles sign-up.
- [ ] How much body and attachment storage each device keeps by default, and
  how much metadata the iPhone keeps. The Mac keeps every Message's metadata
  (see [Sync and offline queue](#sync-and-offline-queue)).
- [ ] Is the iPhone list fast enough at 100k rows in SwiftUI, or does it need
  `UICollectionView`?
- [ ] Manual checks on the Mac: a VoiceOver read-through and Japanese input.
- [ ] Cloudflare's proxy in front of the website and API, once the backend's
  IP is no longer public (before beta): DDoS protection, against Cloudflare
  seeing passwords, tokens and mail decrypted.
- [ ] Custom domains: product decisions, listed in
  [Custom domains](#custom-domains).
