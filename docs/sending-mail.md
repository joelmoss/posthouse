# Sending mail

How a message leaves Posthouse (build plan, Milestone 2, step 1). This page
starts with who may send and the commands that decide it, then how a message
becomes a Delivery, how a job hands that to the outbound Postfix, and how
Postfix sends it on. Then comes how [the sender is told](#telling-the-sender)
when a Delivery fails. It ends with how to try it locally.

This is the first path through sending. A new server, production's included, has
all of it but sends nothing until an operator [turns sending on](#turning-sending-on).

## Who may send

The server sends nothing until [sending is turned on](#turning-sending-on). Nor
may every Workspace send. Anyone can sign up, so a Workspace can't send until Joel allows it. Two columns
of `workspaces` hold this:

- `sending_allowed` says whether it may send now. It starts false.
- `sending_paused_at` is when its current pause began, if it is paused.
- `sending_first_allowed_at` is when it was first allowed. Pausing keeps it, and
  so does allowing it again, since the [daily limit](#the-daily-limit) rises 14 days after it.

A message is sent only if:

- it has one From header, which names one person, at the Address it is sent from. A group is
  refused, and so are a second From header and anyone there without an address: `From: Boss,
  joel@example.org` would be signed with a name nobody checked;
- that Address delivers into the Mailbox it is sent from, at a Domain that is
  Sending-ready or Receiving;
- the Workspace is allowed to send;
- that Domain has no [Review](domain-checks.md#reviews) that is open, or was decided against;
- it names somebody in To, Cc or Bcc, and every address there can be put on an
  envelope. An address with a quoted local part, such as `"a b"@example.org`,
  is refused, and so is a domain with no dot;
- nobody in To, Cc or Bcc is without an address. `To: ann, bob@example.org` would
  go to Bob alone, so it is refused, and the error names the header. An empty
  group, such as `undisclosed-recipients:;`, names nobody, so it is allowed;
- every line before its text belongs to a header, with a name mail can hold. A
  mail server ends the headers at any other line, and in a file with no empty line
  after its headers it is the start of the text. So `Dear Bob: hi` and `X-Café: x`
  are refused there, and nothing is stored. The `From ` line that a mailbox file
  puts first is never text, so it is allowed, and isn't sent;
- nobody in To, Cc or Bcc is a [Suppressed address](#suppressed-addresses) of the Workspace. If
  anybody is, it goes to nobody;
- it has at most 1,000 recipients, each counted once. Postfix takes no more for
  one message (`smtpd_recipient_limit`), so more could never go;
- it doesn't take the Workspace past its [daily limit](#the-daily-limit);
- from a Device, it has no `Sender` header and none that begins with `Resent-`. Mail apps can show
  whoever they name, and our signature would vouch for it. No app of ours writes one. A file may
  have them, and is sent [without them](#handing-it-to-postfix).

An operator's `send-file` and a Device's `send` go by the same checks (`Envelope` and `may_send` in
`crates/server/src/deliver.rs`). What the Address, the Domain and the Workspace allow is asked with
the Mailbox held, in the transaction that makes the Delivery. So a pause or a Review that came first
refuses it, and one that comes later holds the Delivery. A Suppressed address is asked about there
too, but one that is suppressed later holds nothing.

### The name in From

People see the name of the Mailbox beside the address on its mail. It is `name` on `mailboxes`.

- **Every new Mailbox has one.** Sign-up asks for it, and so does `add-own-domain`. One from before
  names has none until somebody with access gives it one, and the website's home page asks for that.
  Until then its mail goes with the address alone.
- **It is changed on the website,** on the Mailbox's page, linked from the home page, by anyone with
  access to the Mailbox. It can't be emptied. Each change is in the [audit trail](audit-trail.md),
  and nudges every app that has the Mailbox.
- **What it can be** is decided in `crates/server/src/mailbox_name.rs`: at most 64 characters on one
  line, with no control characters, none that change the direction of text, and no `@` or the wide
  or small character that looks like one, since a name that looks like an address is what phishing
  has. Spaces around it go, and a run of them becomes one.
- **The app writes it.** The [engine](engine.md#drafts) puts it in what is written or sent from
  then on, a draft saved before the change too. The server doesn't check the name in a message it
  sends, so one that was waiting to be sent, or is from an older app, still goes.
  An operator's `send-file` goes with the `From` that the file has.

### The daily limit

Each Workspace can send to only so many recipients in a day. It limits the harm a spammer can do to
the IP address that everyone's mail goes from.

- **It counts recipients,** each address in To, Cc and Bcc once. One message to 20 people counts as
  20.
- **It is lower at first.** The lower limit holds for 14 days from `sending_first_allowed_at`, to the
  second, and then the normal one does, with nobody's approval. A pause doesn't start the 14 days
  again.
- **A day is one of UTC's,** and nothing left over is carried to the next.
- **A send over the limit is refused whole.** Nothing is counted, and the draft stays as it was.
- **What counts is a message being accepted,** when its Delivery is made. So one that waits counts
  towards the day it was accepted, not the day it goes, one that later fails isn't taken off, and
  neither a retry nor `resend-delivery` counts again.

**The app says when it can be sent,** from the problem's
[`retry_at`](specs/sync-protocol.md#10-errors-and-busy-servers). That is the next midnight in UTC or
the moment the limit rises, whichever is the first at which the message fits, if nothing else is
sent before it. A message to more people than any day's limit allows has no such moment, and needs
fewer recipients, so it is refused as `too-many-for-any-day`.

**Sends at the same moment take turns.** Whatever makes a Delivery holds the Workspace's row, from
before it asks how many have been sent to today until it commits its own count. So two Mailboxes
can't both use what is left.

**The numbers are settings,** `POSTHOUSE_INITIAL_DAILY_LIMIT` for the first 14 days and
`POSTHOUSE_DAILY_LIMIT` for after them. The server won't start without both, nor with the first more
than the second. The real ones are in `posthouse-ops`, and
[Ansible sets them](../infra/ansible/README.md). This repository has only the local stack's, in
`bin/dev`.

**An operator can set one Workspace's,** higher or lower than the server's. It holds from the next
send, in the first 14 days and after them, until it is set again. `normal` gives the Workspace the
server's own again:

```sh
bin/operator set-daily-limit example.com 2000 "runs a newsletter, and we have talked"
bin/operator set-daily-limit example.com normal "the newsletter has ended"
```

It is `daily_limit` on `workspaces`, which is empty for most. How many have been sent to today is in
`daily_recipients`, with one row for each Workspace. It isn't read from the Deliveries, since those
go with their Mailbox. A server that sent mail before it had this table began with what it had sent
that day, and Workspaces allowed before then have their 14 days from when they were. As it starts,
the server counts what a build from before the table has sent today, during a deploy or after a
rollback.

**After a restore,** what was sent since the backup isn't counted, and a limit set since is lost, so
set it again. A send first tried before a restore
[is never refused for the limit](#one-a-device-tried-before-a-restore), but it does count.

The code is in `crates/server/src/daily_limit.rs`.

### Operator commands

They are run with the server's own program and its settings:

| Command | What it does |
| --- | --- |
| `posthouse-server turn-sending-on <reason>` | [Turns sending on](#turning-sending-on), and brings every waiting Delivery forward to now. |
| `posthouse-server allow-sending <Workspace> <reason>` | Lets the Workspace send, and brings its waiting Deliveries forward to now. |
| `posthouse-server pause-sending <Workspace> <reason>` | Refuses its new sends, and holds its waiting Deliveries until it is allowed again. |
| `posthouse-server set-daily-limit <Workspace> <recipients>\|normal <reason>` | Sets the Workspace's own [daily limit](#the-daily-limit), or gives it the server's again. |
| `posthouse-server send-file <From Address> <file>` | Sends a message file. Lines that end in LF alone are given CRLF first. |
| `posthouse-server list-uncertain` | Lists the [uncertain Deliveries](#uncertain-deliveries), with no addresses. |
| `posthouse-server resend-delivery <Delivery>:<handover> <reason>` | Sends an uncertain one again. The reason can't hold an address. |
| `posthouse-server close-delivery <Delivery>:<handover> sent\|not-sent <reason>` | Closes an uncertain one, as handed over or as failed. If as failed, [its sender is told](#telling-the-sender). The reason can't hold an address. |
| `posthouse-server list-suppressed <Workspace>` | Lists the Workspace's [Suppressed addresses](#suppressed-addresses), the oldest first, with when each was suppressed. |
| `posthouse-server clear-suppressed <Workspace> <address> <reason>` | Lets the Workspace send to that address again. The reason can't hold an address. |
| `posthouse-server add-own-domain <Address> <Sign-in address> <name> <reason>` | Adds `posthouse.email` in a new Workspace for a User who is here already, with a Mailbox of [this name](#the-name-in-from), and prints what its DNS needs ([the steps](../infra/dns/README.md#posthouseemails-own-mail)). It is refused if the Domain is here already, or if the User has no Domain past Unverified, since anyone could have signed up with that address. |

A Workspace is named by its ID, or by one of its Domains that is past
Unverified. The reason is kept in the [audit trail](audit-trail.md), as the
actor `operator: <reason>`. A command that would change nothing says so, and
writes no entry.

The code is in `crates/server/src/operator.rs`,
`crates/server/src/sending.rs` and `crates/server/src/own_domain.rs`.

### The admin pages

[Uncertain Deliveries](#uncertain-deliveries) are settled, and
[Suppressed addresses](#suppressed-addresses) cleared, on the admin pages. The commands do the same,
by the same code, and are the other way when the pages can't be reached. Everything else is a
command only, turning sending on included.

Open `https://<the server's tailnet name>:8443/sending`, or `/suppressed`, from a device signed in
to Tailscale as someone allowed in ([ADR 0029](adr/0029-admin-pages-behind-tailscale-serve.md)).
With `bin/dev serve` running, `bin/dev admin` serves the same pages at
http://localhost:8091/sending.

**Sending** says whether sending is on, since when, and who turned it on and why. If it is off, it
says why, and what to do before it is turned on. The command it gives for that is `bin/dev operator`
on the local stack's page. On any other it is `bin/operator`, which always acts on production, and
the page says to run it only if the page is production's. Then come how many Deliveries are uncertain
and how many wait, and the uncertain ones.

The code is in `crates/server/src/admin/sending.rs` and `crates/server/src/admin/suppressed.rs`.

### Turning sending on

**Sending is off on a new server, and after every restore.** A backup can list as
waiting a Delivery that went after it was made, and sending that again would give
its recipients a second copy. So the server sends only in the
[History](../GLOSSARY.md#sync) an operator has turned sending on for. A restore
begins a new one, which the server finds out by itself
([ADR 0026](adr/0026-a-restore-begins-a-new-history.md)), so nobody has to
remember to turn sending off, and a restore drill's server never sends.

When a new History begins after a restore, in one transaction:

- each Delivery that was waiting or being handed over becomes
  [uncertain](#uncertain-deliveries). The handover in doubt is the one that would
  have come next, since that is how Postfix's log names it if it went;
- one alert tells Joel, with how many there are.

Until sending is turned on, a message is still accepted, and its Delivery waits.
Receiving mail and syncing carry on as normal. What marks a Delivery as handing
over checks that sending is on, in the same statement, so nothing read earlier can
be out of date.

`turn-sending-on` adds a row to `sending_histories` for the current History. There
is no command to turn it off again: `pause-sending` stops one Workspace.

Promoting a standby, or moving to a new cluster, begins a new History too, so
sending is off then as well.

#### After a restore

1. Bring the database back, and start the server. Mail arrives and Devices sync.
   Don't turn sending on yet.
2. Read the alert, "the database was restored". Its `uncertain` is how many
   Deliveries to settle.
3. Open [Sending](#the-admin-pages) on the admin pages, and settle each Delivery listed there, as
   [Uncertain Deliveries](#uncertain-deliveries) says. After a restore, look in
   Postfix's log for the Delivery's ID with any handover number, not only the one
   listed, since it may have been tried several times after the backup. A resend
   uses those numbers again, so later the log can have two messages with one name:
   if either was taken, it has gone. If the log was lost with the server, nobody
   can know: close it as not sent, unless a second copy does less harm than none. Whatever you
   looked up before the restore, look up again.
   The sender is then told that, as far as we can tell, it didn't arrive. More may
   come as Devices sync, [each with an alert](#one-a-device-tried-before-a-restore).
4. If this is production's server, run `bin/operator turn-sending-on "restored on <date>"`. It says
   how many Deliveries were waiting: those made since the restore, and any sent again in step 3.

On a restore drill's server, stop after step 2.

On the Mac, `bin/operator` runs a command on the production server, as its service runs. It needs
the name `posthouse` in `~/.ssh/config`
([how](../infra/ansible/README.md#how-ssh-reaches-the-server)):

```sh
bin/operator list-uncertain
```

For `send-file`, the file is one on the server, named by its whole path, which the user `posthouse`
can read there.

On any other server, such as a restore drill's, run it on that server:

```sh
sudo systemd-run --pipe --wait --collect --quiet \
  -p User=posthouse -p EnvironmentFile=/etc/posthouse/server.env \
  /usr/local/lib/posthouse/posthouse-server list-uncertain
```

## From a message to a Delivery

**From the app,** a message is a saved draft, and the Device sends it with a `send` Action
([Sending](specs/sync-protocol.md#sending)). `send` in `crates/server/src/drafts.rs` applies it:

1. Before the Mailbox is held, it reads the raw message from storage. That also
   [keeps it](deleted-mail.md#what-the-server-removes-and-when) from the clean-up job for a day,
   and from then on the Delivery does.
2. In one transaction, with the Mailbox held, it checks that the draft has no Delivery, that it is
   as the person sent it, that they were asked if its [message went
   already](specs/sync-protocol.md#a-draft-whose-message-went-already), and the rules above. Then it
   moves the Message from Drafts to Sent, marks the one it answers as Answered if it is a
   [reply](engine.md#replies), adds the Delivery, queues its `deliver` job, and keeps the Action's
   result. A crash leaves all of it or none, and the Device sends the Action again.

The Delivery has the draft's ID, and is what stops it being sent twice. Two Devices that send one
draft at the same moment take turns, and the second is told it has been sent.

The server is deployed before an app that sends, since an older one refuses the Action.

**A message file,** which an operator sends with `send-file` (`send` in
`crates/server/src/deliver.rs`), goes like this:

1. It checks the rules above.
2. It stores the raw message, encrypted, as a received one is
   ([Storing a message](receiving-mail.md#storing-a-message)). What is stored
   keeps its `Bcc` header, so the sender can see who they sent it to.
3. In one transaction, it adds the Message to the Mailbox under Sent, already
   Read and in its Thread, adds the Delivery, and queues its `deliver` job. The
   same file sent twice is one Message with two Deliveries. A file the Mailbox
   had already received is put under Sent and made Read too, and keeps its other
   Labels. If that is a draft, it leaves Drafts, since it is the sent Message now.

A Delivery is a row of `deliveries`:

| Column | What |
| --- | --- |
| `id` | Random, since every recipient may come to see it. |
| `message_id` | The Message, which keeps the ID its draft had, but for a few [sent again after a restore](#one-a-device-tried-before-a-restore). It isn't a foreign key, so it stays when the Message is deleted for good. |
| `raw_hash` | The hash of the raw message. |
| `sender`, `recipients` | The envelope: the From Address, and everyone in To, Cc and Bcc, each once. |
| `state`, `state_changed_at` | `waiting`, `handing_over`, `handed_over`, `uncertain` or `failed`, and since when. |
| `handovers` | How many times it has been marked as handing over. |
| `trying_since` | Its 5 days of trying ([How long it is tried for](#how-long-it-is-tried-for)). |
| `taken_handovers` | Which of them Postfix is known to have taken, by its answer or its report. |
| `late_alerted_at` | When Joel was told it hadn't gone after an hour. |
| `first_tried_in` | Only for [one a Device tried before a restore](#one-a-device-tried-before-a-restore): the History it was first tried in. |
| `doubt_alerted_at` | When Joel was last told of such a one. |

A Delivery goes with its Mailbox. Its changes aren't audited, since there are so
many, but settling an uncertain one is
([ADR 0028](adr/0028-operators-actions-audited-by-code.md)).

## Handing it to Postfix

The `deliver` job reads its Delivery, and does nothing unless it is waiting. It
hands it over in these steps:

1. It reads the stored message, and takes out every `Bcc` and `Sender` header, and
   every one that begins with `Resent-`. The parser that read the recipients says where each header
   starts and ends, so one that is badly laid out goes too. It adds a header
   on top with the Delivery's ID and which handover this is, such as
   `X-Posthouse-Delivery: 5b0c…e6:1`, and [signs](#signing) the result.
2. It connects to the outbound Postfix at `POSTHOUSE_OUTBOUND`, which is
   `127.0.0.1:2526` unless set, and names the sender and every recipient. If
   any is refused, nobody is sent the message.
3. It **marks the Delivery** as handing over, and commits that. The mark is set
   only on a Delivery that is waiting and hasn't been marked since the job read
   it, so two runs can't both set it. Nor is it set if sending is off, or if the
   Workspace has been paused by now, its Domain is no longer Sending-ready or Receiving, has a
   Review that isn't cleared, or no longer has the key the message is signed with: the Delivery is
   held. It takes the Domain's row first, so that
   [no Review is opened meanwhile](domain-checks.md#opening-one-as-mail-is-handed-over).
4. Only then does it give Postfix the message, and record the answer.
5. Once Postfix has it, it has Rspamd [score](#scoring) it.

**The state is written on a second connection,** never in the job's own
transaction, which rolls back if the job fails
([ADR 0017](adr/0017-a-job-runs-inside-the-transaction-that-claims-it.md)). So
the mark stays after a crash.

| What happens | The Delivery | The job |
| --- | --- | --- |
| Postfix takes it | Handed over | Finishes |
| Its Domain has no published DKIM key, or the key can't be read | Waiting | Finishes, and queues its next run. No try is used up. |
| Postfix or object storage can't be reached, Postfix refuses for now (4xx), or the connection fails before the whole message is given | Waiting | Finishes, and queues its next run. No try is used up. |
| Postfix refuses for good (5xx) | Waiting | Fails, which uses up a try |
| The whole message was given, and no answer came | Uncertain | Finishes |
| Its Domain was [decided against](domain-checks.md#deciding-one) | Failed | Finishes |
| A run finds it already handing over | Uncertain | Finishes, and never sends |
| The answer can't be recorded | Handing over, so the next run makes it uncertain | Fails |
| The job dies, after 8 tries | Failed if it was waiting, uncertain if it was being handed over. Any other state stays. | Is dead |

Each time a Delivery becomes uncertain or fails, an error is logged, which
reaches Joel through Sentry. One that fails since its Domain was decided against
logs none, as a person chose that. When it fails, [its sender is told](#telling-the-sender)
too. When it becomes uncertain, only Joel is.

**A late answer.** A run whose database connection drops doesn't know it, and
goes on talking to Postfix while another run takes the job. The second makes the
Delivery uncertain. The first's answer may still come:

- **That Postfix took the message is certain,** so the Delivery becomes handed over,
  even if it was uncertain, or was put back to waiting to be resent. Postfix's
  [report](#telling-the-sender) that it gave up is the same proof.
- **It counts whichever handover it is for,** even if a later one was refused for
  now. Every handover gives Postfix the same message for the same people, so any of
  them is proof that it has gone and mustn't go again. The number says only which
  try Postfix took.
- **A refusal, or an answer that never comes, counts only for its own handover,** and
  never undoes another. One that comes once the Delivery is uncertain changes
  nothing: only Joel puts that back to waiting.
- **A failed Delivery stays failed,** as one closed as not sent is. An error tells Joel
  that Postfix took it after all.
- **If Postfix takes two handovers, two copies go.** Nothing can stop that once Joel
  has resent it and Postfix has taken it again. An error tells him that it may have
  gone twice, unless a restore gave both handovers the same number. He is told once
  for each handover, as it is first known to be taken, however many reports come.

**A dead job that couldn't settle its Delivery.** The job queue lets a job die
even when what its death should leave can't be written. The hourly clean-up
queues a new job for any Delivery that is waiting or handing over with none, and
logs an error.

### Signing

Each message is signed with DKIM by the Domain of its From Address, with the
Domain's `ph1` key ([DKIM keys](domain-checks.md#dkim-keys)), so it passes DMARC
where it arrives. The server does it, in `crates/server/src/dkim/signing.rs`,
with the `mail-auth` crate. The key is decrypted there, for each message.

**What is signed** is the message exactly as Postfix is given it, after its
`Bcc` header is out and its `X-Posthouse-Delivery` header in. The signature
covers the body and the headers a reader sees or a thread is made from. Each is
named once more than the message has it, so nobody can add a second `Subject`
and have the signature still hold. It isn't in the message as stored.

**It must arrive as it was signed.** So the outbound Postfix is told to change
nothing: not to encode 8-bit text again, break long lines, cut short a long
header, or put right the headers of the message's parts and of messages attached
to it (`edge/postfix-outbound/main.cf`). Mail to our own Domains comes through the
inbound one already signed, so it leaves those headers alone too, and adds none
that are missing.

**One limit is left.** Where Postfix has a milter, as the inbound one has Rspamd,
it cuts any header over 60,000 bytes, whatever its settings say. So a message
between our own Domains with one, such as a To with a thousand names, arrives with
it cut, and its signature doesn't hold. It still passes DMARC by SPF. Other
providers that run Postfix with a milter do the same.

Postfix would still put right a message's own headers and line endings if they
aren't laid out as mail must be. So the server
does that first, to what it sends and never to what it stores (`lay_out` in
`crates/mime/src/lib.rs`):

- The headers are the ones the parser read the recipients from, and an empty line
  ends them where the parser says they end. A space before a header's colon goes.
  So does any line among them that is no header. Only a message stored before such
  lines were refused has one, but for a mailbox file's `From ` line.
- A CR just before a line ending goes, as in a file whose line endings were
  doubled. A CR anywhere else becomes a space.

**No key, no mail.** A key is stored only once it is published. While a Domain
has none, or has one that can't be read, its mail waits and is tried again. It
never goes unsigned, and Joel is told after an hour, as for any other delay. A
key replaced or removed while Postfix is being asked holds the Delivery too. One
removed after that is too late to stop: mail already in Postfix's queue, for up
to 5 days, is signed with the old key, whose record should outlive it.

### Scoring

Rspamd scores what is sent, and only that. The server gives it a copy over HTTP,
at `POSTHOUSE_RSPAMD`, which is `127.0.0.1:11333` unless set, after Postfix has
taken the message. So Rspamd can't change it or refuse it, whatever its settings
say, and if it is down or slow, mail goes all the same
(`crates/server/src/rspamd.rs`).

Rspamd's own log has the score and what it is made of, under the name the
Delivery has in Postfix's log, and the server's log has the score and what Rspamd
would have done. Rspamd isn't told the sender or the recipients on the envelope,
since it would log them. It isn't told of Domains' keys either, and its own
signing is off.

### How long it is tried for

A Delivery that can't go for a reason that may pass is tried for 5 days, as long
as Postfix's own queue does. The waits begin at a minute, and each is as long as
it has waited so far, up to 30 minutes. An alert tells Joel once it has been an
hour. After 5 days it fails, with another.

A Delivery is **held** in four cases. The job finishes and looks again every 5
minutes, which uses up no tries:

- **While sending is off.** That time doesn't count towards the 5 days: turning it
  on begins them for every waiting Delivery.
- **While its Workspace may not send.** That time doesn't count towards the 5
  days, whether or not a worker ran meanwhile. Allowing the Workspace again
  moves `trying_since` later by as long as the pause held it, counted from
  `sending_paused_at`.
- **While its Domain is [in review](domain-checks.md#reviews).** That time doesn't
  count either. Clearing a Review moves `trying_since` later by as long as that
  one was open, though another still holds the Domain, and clearing the last
  brings the Delivery forward to now. Where two of these holds overlap, the time
  they share may be taken off twice, so the Delivery may be tried for longer than
  5 days in all, and never for less. It never moves `trying_since` past now.
- **While its Domain isn't Sending-ready or later.** That time does count, so
  old mail doesn't go out weeks later, and Joel is told after an hour as above.

### Uncertain Deliveries

Postfix may or may not have the message, so only Joel can say what to do.
[Sending](#the-admin-pages), on the admin pages, lists them, the oldest first. Each has a page of its
own, with the steps below that are for it, and a button for each choice: send it again, close it as
sent, or close it as not sent. Each needs a reason, which the [audit trail](audit-trail.md) keeps
with who gave it, and none can be undone. The page of one that is settled already says how, when, and
who did it and why, if the audit trail has it, or that Postfix's word settled it and nobody did.

The page and Postfix's log name each one by the Delivery's ID and which handover is in doubt. So does
`list-uncertain`, for settling them with `resend-delivery` and `close-delivery`:

```
5b0c7f0e-3b7a-4c52-9e64-d1a2b3c4d5e6:1  since 2026-12-22 11:08:16 UTC, Workspace …, recipients: 3
```

**One marked `FIRST TRIED BEFORE A RESTORE` has
[steps of its own](#one-a-device-tried-before-a-restore).** Don't settle it by these. It may have
gone under another ID, so finding no line with its name proves nothing.

The page gives each command below as it is for the server it is about. These are production's. On
the local stack, Postfix's log is `bin/dev logs outbound`.

1. Look for the Delivery's ID in the outbound Postfix's log, with any handover number:

   ```sh
   sudo journalctl -u posthouse-postfix-outbound | grep <Delivery ID>
   ```

   Postfix logs it with its own queue ID as it reads the message. So this line alone proves nothing,
   since Postfix doesn't have the whole message yet:

   ```
   postfix/cleanup[323]: 4jtsmw4D7PzBYjv: info: header X-Posthouse-Delivery: 5b0c7f0e-3b7a-4c52-9e64-d1a2b3c4d5e6:1
   ```
2. Look for the lines with each queue ID. **`(queue active)` for any of them means Postfix took
   it:** close it as sent.
3. **Otherwise, check all of these before you conclude that it didn't.** `removed (canceled)`, neither
   of the two, or no line with the ID is no proof by itself. Postfix says that it has a message before
   it logs `(queue active)`. If it stops between the two, the message waits in its queue, and goes
   once it starts again. A crash can also lose the last lines of the log.
   - **Postfix is running now.** This must say `active`. If it doesn't, start it, and begin again:

     ```sh
     systemctl is-active posthouse-postfix-outbound
     ```
   - **Its queue doesn't hold the message.** This must print nothing. If it prints a file, don't
     settle the Delivery yet, and begin again in a few minutes:

     ```sh
     sudo grep -rlF <Delivery ID> /var/spool/postfix-outbound/{incoming,active,deferred,hold}
     ```

     It looks in the files since `postqueue -c /etc/postfix-outbound -p`, which lists the queue,
     doesn't show the Delivery's ID.
   - **The log is the one of the server that handed it over, and goes back to before the Delivery was
     made.** It [keeps 30 days at most](#its-log), and a new server begins an empty one. Even if it
     has a line, it can lack an earlier handover's. This shows when it begins:

     ```sh
     sudo journalctl -u posthouse-postfix-outbound --utc -o short-iso | head -n 2
     ```
   - **Postfix didn't stop, crash or start about when the message was handed over, and the log has no
     gap then.** That was just before the Delivery came to be uncertain, unless a restore made it so.
     Then it can be any time since it was made:

     ```sh
     sudo journalctl -u posthouse-postfix-outbound --utc -o short-iso \
       | grep -E 'Boot|daemon started|terminating|exited|fatal|panic'
     ```
4. **If every one is so, Postfix didn't take it:** resend it, or close it as not sent, which
   [tells its sender](#telling-the-sender). **If any isn't, or you can't tell, nobody can know:**
   close it as not sent, unless a second copy does less harm than none.

The page and the commands settle only the handover they name, and only while that one is
uncertain. So two people who settle the same one can't send it twice, even if it
has been resent and is uncertain again. Resending starts its 5 days again.

**What was looked up before a restore says nothing after it.** The backup can have as uncertain a
Delivery that has been sent again since. So a page names the [History](../GLOSSARY.md#sync) it was
made in, and settles nothing in another: it says that the database was restored, and to look at the
log again. The commands can't tell, since `list-uncertain` gives no History. If the database has been
restored since you ran it, run it again, and look each one up again, before you settle any.

**A reason can't have an `@` in it,** on the page or in a command, since the audit trail keeps it and
must never say who a message was to ([ADR 0028](adr/0028-operators-actions-audited-by-code.md)).

The ID is in the message each recipient gets, and in a bounce, which gives the
message's headers back.

If Postfix [reports](#telling-the-sender) that it gave up on a Delivery's message,
it must have had it. So one that is uncertain, or waiting to be resent, becomes
handed over by itself, whichever handover the report names. After a restore, that
can be one the database doesn't know.

#### One a Device tried before a restore

A Device can send a draft, hear no answer, and try again once the server has been restored. The
server may have accepted the first try, and the record of that went with the restore. So the
Delivery it makes now is uncertain from the start, as if at its first handover, and nobody is sent
anything until Joel settles it.

**It is marked wherever Joel looks,** since the ordinary steps would have him send a second copy.
`first_tried_in` keeps the mark. The alert says that a Device first tried it before a restore. So does
[Sending](#the-admin-pages), and the Delivery's own page has the steps below in place of the ordinary
ones, with when each restore since then was. `list-uncertain` says so too:

```
5b0c7f0e-3b7a-4c52-9e64-d1a2b3c4d5e6:1  since 2026-12-22 11:08:16 UTC, Workspace …, recipients: 3
  FIRST TRIED BEFORE A RESTORE, so it may have gone under another ID. Not finding this one in Postfix's log proves nothing. Restores since, in UTC: 2026-12-20 09:30:00, 2026-12-21 14:02:11
```

**Each such Delivery is a Sentry issue of its own,** so Joel gets an email for each, though another
is still open. The hourly clean-up logs the alert again each day until it is settled. Those repeats
join the same issue and send no new email, unless an alert rule in Sentry does. So the issue stays
open, and is the reminder: nothing else comes back to the Delivery, and the app shows its sender
that it was sent. If Joel resolves the issue without settling the Delivery, the next repeat opens it
again, and that does send an email. The clean-up also gives the first alert, if the server stopped
before it could.

To settle one, look for a handover that the database knows nothing of:

1. Look for this Delivery's own ID in Postfix's log, with any handover number. If there is one with
   `(queue active)`, close it as sent: it was resent, and a later restore lost that. **If no restore
   is on record, stop here, and unless it went, close it as not sent.**
2. **Make sure the log is all there.** Every restore that the page names lost some time:
   from the moment its backup went back to, until the restore. The log must have the whole of each,
   and be the one of the server that was sending then.
   See when it begins, as [above](#uncertain-deliveries). It keeps 30 days and
   1 GB at most, a new server begins an empty one, and a Mac can send what has waited for 90 days.
   Nor may Postfix have stopped, crashed or started in any of those times, or the log have a gap in
   them, and it must be running now, all as above.
   **If any of this isn't so, or you can't tell, stop here and close it as not sent.** A
   log that shows nothing because it is gone looks the same as one where nothing went.
3. For each of those times, list the IDs in the `X-Posthouse-Delivery` lines. There may be none. Add
   any that Postfix's queue still holds:

   ```sh
   sudo grep -rhao 'X-Posthouse-Delivery: [0-9a-f:-]*' \
     /var/spool/postfix-outbound/{incoming,active,deferred,hold}
   ```
4. Look each up in `deliveries`. One that isn't there was made after the backup, and may be this
   message under its first ID.
5. If every one is there, or there were none, this message never went: resend it. If any isn't, the
   log can't say whose it was, since it names nobody. Unless its time or its number of recipients
   rules it out, close this one as not sent.

Closing it as not sent [tells its sender](#telling-the-sender) that, as far as we can tell, it
didn't arrive. They can ask the recipient, which we can't. Resent, it goes under its own ID, so if
it is uncertain again it has no mark, and the ordinary steps settle it.

### The client and the log

**The SMTP client** is a small one of our own, in
`crates/server/src/outbound.rs`, like the LMTP listener on the way in. It speaks
to one known server on loopback, so it needs no TLS and no sign-in. A crate such
as `lettre` has both, but its way of sending a message hides whether a failure
came before or after Postfix was given it, and handing over once depends on
knowing.

**The log** has a line when a Delivery is made and one when it is handed over,
with the Delivery's ID, how many recipients it has, and Postfix's queue ID, which
finds it in Postfix's own log. The server never logs addresses, subjects or
anything a message says. Postfix's replies repeat addresses, so an error keeps
only their codes, such as `550 5.1.1`. Postfix's own log is
[filtered](#its-log) to match.

## Telling the sender

When a message can't be delivered, its sender finds a report in their Inbox, in
the Thread of that message. If the message has been deleted, or is in Junk, the report
starts a Thread. The same rule says where a report goes when it is taken out of Junk. It
is an unread Message like any other. The code is in
`crates/server/src/delivery_report.rs`. There are two kinds:

- **Postfix's own.** Once Postfix has a message, it reports each recipient it
  gives up on: at once if another server refuses it for good, or after 5 days of
  trying. Recipients can fail at different times, so one Delivery can have
  several reports. Each names only the recipients that failed.
- **The server's.** A Delivery is [handed over](#handing-it-to-postfix) for every
  recipient or for none, so when it fails, its report names them all. The `report-failure` job writes
  it, and is queued in the same transaction that fails the Delivery. So it is when a person
  [decides against its Domain](domain-checks.md#deciding-one). Closing an uncertain Delivery as not
  sent queues it too, and closing it as sent doesn't.

**What the server's report claims** depends on whether Postfix was ever handed the
message. If it wasn't, the report says "Your message wasn't sent". If it was, the
Delivery may have been closed as not sent with no log to check, or Postfix's
answer may have come too late. So the report says "As far as we can tell, your
message didn't reach" them, and that we can't be certain.

If its Domain was decided against, the report doesn't suggest sending the message again. It says that
the Domain can't send mail with Posthouse, and to write to postmaster@posthouse.email from an address
at another domain if that is wrong. The reason the person gave is never in it.

### How Postfix's reports come

They come to the server on a listener of their own, `POSTHOUSE_REPORTS_LISTEN`,
which is `127.0.0.1:2425` unless set. So they arrive whatever stage the Domain is
at, even while its other mail goes to its old provider
([ADR 0034](adr/0034-reports-come-by-a-path-of-their-own.md)).

- **Only Postfix's own reports are sent there.** In the outbound instance, the
  services that write reports use a `cleanup` service of their own, which sends
  what it is given to the server (`edge/postfix-outbound/`). What the server hands
  over goes through another, so no message can go that way, whatever is in it.
- **Mail from outside can't get there.** It arrives through the inbound Postfix,
  which gives all it takes to the listener for mail. A copy of a report sent to
  port 25 is ordinary mail. It changes nothing about the Delivery, and starts a
  Thread of its own.
- **The listener refuses mail whose envelope has a sender.** A report never has
  one.
- **A report is about the Delivery whose ID Postfix was given with the envelope**
  (`ENVID`, RFC 3461). Postfix gives it back among its own fields about the
  message. The ID in the message's headers isn't used, nor is anything another
  server said.

The listener believes whoever connects to it, as the ones for mail and lookups do,
so only Postfix may reach it.

### Once, and never answered

- **Each report is made once.** `delivery_reports` has a row for each, written in
  the same transaction as its Message. A job that runs again, or a report that
  Postfix brings again, finds the row and does nothing, even if the Message has
  been deleted since.
- **If a report can't be filed,** Postfix keeps it and tries again for 5 days. The
  server's own job is tried 8 times. If it dies, Joel is told, as of any dead job,
  and it can be [run again](job-queue.md#the-admin-page).
- **No report is about a report.** The server's own is put in the Mailbox, and
  never sent. Postfix's has no sender on its envelope, so if it can't be brought,
  Postfix drops it.
- **A report whose Delivery is gone** is dropped, with a warning in the log. Its
  Mailbox was deleted, or the database was restored from a backup made before the
  Delivery.
- **One that names no Delivery** is refused for now, and Joel is told. That would
  be a fault of ours, and Postfix keeps the report while it is put right.

### What is kept of it

`failed_recipients` has a row for each recipient that a report of Postfix's names.
It has the enhanced status code, such as `5.1.1` for an address that doesn't exist,
and the code of the other server's reply, such as `550`, if there was one.
Only a report that came by the path
above writes to it. The server's own reports don't, since they say nothing about
whether an address exists. The rows go with their Delivery. Those that say an address doesn't exist
make it a Suppressed address too, which stays.

## Suppressed addresses

A Workspace can't send to an address that our own mail server has reported doesn't exist. Repeated
mail to such addresses harms the sending IP for everyone. The code is in
`crates/server/src/suppressed.rs`.

**What suppresses an address** is a report that came by
[Postfix's own way](#how-postfixs-reports-come), about a recipient of its Delivery, with all three:

- the status `5.1.1` (no such mailbox) or `5.1.10` (its domain takes no mail);
- another server's reply that refuses it for good, 500 to 599;
- Postfix's word that the reply was to that recipient's own `RCPT TO`.

**The third matters for everybody else the message is to.** Some servers take every recipient, and
then refuse the message with `550 5.1.1` since one of them doesn't exist. Postfix gives that status
to all it had them take, and the part of its report for programs doesn't say which command was
refused. The part for people does, after the server's reply:

```
<ann@example.org>: host mx.example.org[192.0.2.1] said: 550 5.1.1 No such user
    (in reply to RCPT TO command)
```

So the server reads that (`refusals` in `crates/server/src/delivery_report.rs`), and needs nothing
of Postfix's settings. Postfix writes those words last, and begins a paragraph for each recipient,
so a reply can neither say what it was to nor speak of anybody but its own server's recipients.
Anything not just so suppresses nothing: other words, two paragraphs that differ, or a reply that
isn't the one in the part for programs. If a later Postfix words it otherwise, no address is
suppressed until the server knows its words, and `bin/dev smoke` fails.

Nothing else does: not a full mailbox (`5.2.2`), mail refused as spam (`5.7.1`), a failure that may
pass (`4.x.x`), a refusal with no reason (`5.0.0`), or a reason of Postfix's own, which has no
reply. Nor does a report that comes to port 25, whatever is in it, or the server's own report. So an
address whose server takes the mail and sends a report later isn't suppressed, and nor is one whose
server refuses only the message.

**Reports filed before the server had this list suppress nothing,** since what is kept of them
doesn't say which command was refused. The next report about the address does.

**An Address that a Receiving Domain of ours doesn't have counts.** Its mail goes to
[our own port 25](#mail-to-our-own-domains), whose `550 5.1.1` is another server's reply to the
outbound Postfix. If someone makes that Address later, it stays suppressed for whoever wrote to it
before, until an operator clears it.

**The list** is the table `suppressed_addresses`:

- **It is per Workspace,** so one Workspace's mistake never blocks another's mail. It holds for
  every Mailbox of the Workspace.
- **It outlives** the Delivery, the report and the Mailbox, and goes with the Workspace. Nothing on
  it expires.
- **Case is ignored,** and nothing else is: `ann+news@example.org` and `ann@example.org` are two
  addresses. The server compares them by the rule that makes a message's recipients one each
  (`ignoring_case` in `crates/server/src/address.rs`), and never by Postgres's `lower`, which
  differs for a few letters.
- **It is written in the transaction that files the report,** so once for each report. Postfix
  bringing the same one again after an operator cleared the address doesn't suppress it again.
- **After a restore,** what was suppressed since the backup isn't on it, and what was cleared since
  is on it again.

**A send to one is refused whole,** though only one recipient is suppressed, Bcc included. A Device
is told which, in the problem's [`addresses`](specs/sync-protocol.md#10-errors-and-busy-servers),
and the draft stays as it was. `send-file` names them on the operator's screen. No log says who they
are. The answer to a Device is kept with its Action for 90 days, addresses included.

**Once the report is filed, no new Delivery goes to the address,** from any Mailbox of the
Workspace. A send holds the Workspace's row while it asks and makes the Delivery, and so does filing
such a report, so they take turns. A Delivery made before that isn't stopped. If it is still
waiting, it goes to all its recipients.

**A send first tried before a restore isn't refused for it,** as it isn't for a pause, since the
message may have gone and the person would send it again. It becomes an
[uncertain Delivery](#one-a-device-tried-before-a-restore). If an operator then runs
`resend-delivery`, its job asks again whether the Workspace may send and its Domain is ready, but
not who is suppressed. So it goes to the Suppressed address too, as any resent Delivery does. If
that would do harm, close it as not sent.

### Clearing one

Someone whose address is right after all, such as one whose mailbox was made since, writes to
`postmaster@posthouse.email`. Then open [Suppressed addresses](#the-admin-pages) on the admin pages,
give the Workspace, by its ID or a Domain past Unverified, and clear the address, with a reason. The
address shows in that list and nowhere else: the page's own address and the form have only the ID of
its row. An address suppressed again after it was cleared has a row of its own, so an old page never
clears it.

Or use the commands:

```sh
bin/operator list-suppressed example.com
bin/operator clear-suppressed example.com ann@example.org "her mailbox is back"
```

The next send goes. If it comes back in the same way, the address is suppressed again. The
[audit trail](audit-trail.md) keeps the reason, and never the address, so a reason with an `@` in it
is refused.

`bin/operator` gives the server the address on standard input, with `-` in its place, since the logs
of `sudo` and systemd there keep the command line. You can do that yourself too, with `bin/operator
clear-suppressed example.com - "her mailbox is back" <<<ann@example.org`. It sends nothing if there
is an `@` in the Workspace or the reason. Do the same if you run the command on a server by hand:

```sh
posthouse-server clear-suppressed example.com - "her mailbox is back" <<<ann@example.org
```

## The outbound Postfix

It is an instance of its own, with its own queue and settings, in
`edge/postfix-outbound/`. The inbound one takes mail for our Domains from
anyone. This one takes mail for anyone, but only from the server:

- It listens on loopback, on port 2526, and turns away any other client as it
  connects. The `sendmail` command can't queue mail in it either.
- It sends each recipient's mail to their Domain's MX, unless that Domain is
  [Receiving](#mail-to-our-own-domains). It sends over IPv4 only, and uses TLS
  whenever the other server offers it.
- **It has two names.** `myhostname` is its own, and differs from the inbound
  one's. `smtp_helo_name` is the name it greets other servers with, which must
  match the sending IP's reverse DNS. Postfix refuses a server that greets it
  with its own `myhostname`, so with one name our own Domains would refuse our
  mail. Each environment sets both.

It logs the `X-Posthouse-Delivery` header each message starts with. It ignores
one inside an attached message, and the server takes out any the message already
had, so a sender can't write another Delivery's ID.

Once it has a message, it tries for as long as its queue allows, which is 5
days.

### Mail to our own Domains

A Domain can be here, with its Addresses, before its mail is. Until it is
Receiving, its mail still goes to its old provider.

| The recipient's Domain | Where the mail goes |
| --- | --- |
| Receiving | Our own port 25. The inbound Postfix takes it as it does anyone's: Rspamd scans it, and an Address that doesn't exist is refused. |
| Unverified, Verified or Sending-ready | Its MX, whether or not we have the Address. |
| Not ours | Its MX. |

The outbound Postfix asks the server which it is, through a socketmap as the
inbound one does ([Who mail is taken for](receiving-mail.md#who-mail-is-taken-for)),
but with a lookup of its own, `receiving`. The inbound one's lookups won't do:
they take mail for any Verified Domain. The server says only whether the Domain
is Receiving. Where such mail goes is Postfix's own setting
(`edge/postfix-outbound/main.cf`).

- **When the server can't say, the mail waits.** Postfix defers it, and tries
  again as it does any other, for up to 5 days. It never guesses. Its log says
  `status=deferred (address resolver failure)`. Postfix also asks about each
  recipient as the server names them, and a failure then leaves the Delivery
  waiting.
- **It asks each time it tries,** so mail that waits in its queue while its
  Domain changes stage goes where that Domain's mail goes by then. It keeps an
  answer for at most 30 seconds.
- **Mail can't go round in a loop.** The inbound Postfix gives what it takes to
  the server, or refuses it. It never gives it to the outbound one.
- **It finds the inbound one by name,** the one they share, and so comes to it
  from our public address. Rspamd checks no SPF or DKIM for mail from loopback.

### Its log

Postfix writes addresses in its log, and repeats whatever other servers reply.
So `edge/postfix-outbound/log-filter` runs Postfix, reads all it writes down a
pipe, and passes on only what is safe. The unfiltered log is never written
anywhere: the shared `main.cf` sends it to standard output, so an environment
that sets only its names is filtered too.

- **What is kept:** the time, the process, the queue ID, the Delivery's ID, the
  other server's name
  and IP, delays, sizes, TLS, the status, and reply codes such as `550 5.1.1`.
- **What isn't:** every address, Message-ID and header, and the text of other
  servers' replies. Each is replaced with `[address]` or `[removed]`.
- **It takes each line apart** and writes only the parts it knows, so a kind of
  line it doesn't know shows as `[removed]`. A warning keeps its reason only if
  that is one the system gives, such as `Permission denied`.
- **It is the main process** of its container, and of its service in production,
  `posthouse-postfix-outbound`. If it dies, Postfix stops too, rather than run
  unlogged. In production systemd then starts both again, and gives up if that
  keeps failing. The service can't reach the system log except through the filter.

In production, `sudo journalctl -u posthouse-postfix-outbound` shows it, under the
same limits on size and age as the inbound one's.

The stand-in's log is filtered in the same way. The inbound Postfix's isn't: it
names senders and recipients, as decided in M1.

`edge/test/test_log_filter.py` tests the filter, and CI runs it.

## Trying it locally

The local stack has two more parts for this:

- `outbound`, the outbound Postfix, on `127.0.0.1:2526`.
- `stand-in`, which plays another provider's mail server. It takes mail for any
  recipient at any domain and files a copy for each, but refuses one whose name
  starts with `refused`, and asks for one that starts with `later` to be tried
  again later. It takes one that starts with `unlisted`, and then refuses the
  message.

With the stack up (`bin/dev up`) and the server running (`bin/dev serve`), you
need sending on and a Domain that is Sending-ready. `bin/dev sender` turns it on,
since it is off here too until someone does, and makes a Domain,
`smoke-sending.posthouse.test`, with the Address `hello@`. The local DNS has no
records for it, so the server's hourly Checks drop it to Verified after two or
three hours. Run `bin/dev sender` again to make it Sending-ready again, which
works while the server is running. To use a Domain of your own, sign up with `records-ready.test` and follow the notes in
`infra/local/coredns/records.zone`.

Write a message file, with a blank line between its headers and its text:

```
From: hello@smoke-sending.posthouse.test
To: ann@example.org
Bcc: bob@example.net
Subject: Hello

It works.
```

Then allow the Workspace to send, send the file, and see what arrived:

```sh
bin/dev sender
bin/dev operator allow-sending smoke-sending.posthouse.test "trying it out"
bin/dev operator send-file hello@smoke-sending.posthouse.test hello.eml
bin/dev arrived 2
```

`bin/dev arrived` shows the latest message the stand-in was sent, or the latest
few, one for each recipient. The headers at the top say how it came:
`Return-Path` is the sender on the envelope, `X-Original-To` the recipient, and
the first `Received` the name it was greeted with and whether it used TLS.
`bin/dev mail` shows the Message in Sent, and `bin/dev logs outbound` Postfix's
side.

To see a report, send to `refused@example.org`, which the stand-in refuses.
`bin/dev mail` shows the report in the sender's Inbox. The address is then
[suppressed](#suppressed-addresses), so to send to it again, clear it:

```sh
bin/dev operator list-suppressed smoke-sending.posthouse.test
bin/dev operator clear-suppressed smoke-sending.posthouse.test refused@example.org "trying it out"
```

Both can be done at http://localhost:8091/suppressed too, which `bin/dev admin` serves.

To see a Delivery held, send with `bin/dev serve` stopped, run
`bin/dev operator pause-sending`, and start the server. Nothing arrives until
you allow the Workspace to send again. Or open a Review of its Domain in place of the pause, and
decide it at http://localhost:8091/reviews, which `bin/dev admin` serves:

```sql
BEGIN;
SET LOCAL posthouse.actor = 'operator: trying it out';
INSERT INTO domain_reviews (workspace_id, domain_id, reason)
SELECT workspace_id, id, 'new_domain' FROM domains WHERE name = 'smoke-sending.posthouse.test';
COMMIT;
```

`bin/dev smoke` checks the whole path with a server of its own.

### Nothing leaves the local stack

Whatever a message says and whoever it is to, no mail on the local stack can
reach another machine. Two things see to it (`infra/local/compose.yml`):

- **There is no way out.** All three Postfix containers are only on the `mail`
  network, which Docker makes `internal`: nothing on it has a route to any other
  machine. The `gate` (`infra/local/gate/haproxy.cfg`) is the one way between it
  and the Mac, and passes on five connections only: mail to each Postfix, and
  their lookups, the inbound one's deliveries and the outbound one's reports to the
  server. The outbound Postfix
  takes mail only from the gate's address.
- **Every domain's MX is the stand-in.** The outbound Postfix asks only the
  stack's own DNS, which gives that answer for any name. Mail to a Domain that
  is Receiving goes to the stack's inbound Postfix instead.

`bin/dev smoke` checks the first before it sends any mail.
