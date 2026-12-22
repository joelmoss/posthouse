# Sending mail

How a message leaves Posthouse (build plan, Milestone 2, step 1). This page
starts with who may send and the commands that decide it, then how a message
becomes a Delivery, how a job hands that to the outbound Postfix, and how
Postfix sends it on. It ends with how to try it locally.

This is the first path through sending. It isn't on production yet, and some
of it is still to come:

- Messages aren't signed with DKIM yet
  ([#125](https://github.com/joelmoss/posthouse/issues/125)).
- Mail to our own Receiving Domains follows their MX, like any other
  ([#126](https://github.com/joelmoss/posthouse/issues/126)).
- **A crash can send a message twice.** If the server stops after Postfix takes
  a message and before that is recorded, the job runs again and hands it over
  again. The outbound Postfix isn't deployed until
  [#127](https://github.com/joelmoss/posthouse/issues/127) fixes this.
- Sending isn't turned off after a restore
  ([#128](https://github.com/joelmoss/posthouse/issues/128)).

## Who may send

Anyone can sign up, so a Workspace can't send until Joel allows it. Two columns
of `workspaces` hold this:

- `sending_allowed` says whether it may send now. It starts false.
- `sending_first_allowed_at` is when it was first allowed. Pausing keeps it, and
  so does allowing it again, since the sending limits will count from it.

A message is sent only if:

- its From header names one person, at the Address it is sent from;
- that Address delivers into a Mailbox of the Workspace, at a Domain that is
  Sending-ready or Receiving;
- the Workspace is allowed to send;
- it names somebody in To, Cc or Bcc, and every address there can be put on an
  envelope. An address with a quoted local part, such as `"a b"@example.org`,
  is refused, and so is a domain with no dot.

### Operator commands

They are run with the server's own program and its settings:

| Command | What it does |
| --- | --- |
| `posthouse-server allow-sending <Workspace> <reason>` | Lets the Workspace send, and brings its waiting Deliveries forward to now. |
| `posthouse-server pause-sending <Workspace> <reason>` | Refuses its new sends, and holds its waiting Deliveries until it is allowed again. |
| `posthouse-server send-file <From Address> <file>` | Sends a message file. Lines that end in LF alone are given CRLF first. |

A Workspace is named by its ID, or by one of its Domains that is past
Unverified. The reason is kept in the [audit trail](audit-trail.md), as the
actor `operator: <reason>`. A command that would change nothing says so, and
writes no entry.

The code is in `crates/server/src/operator.rs` and
`crates/server/src/sending.rs`.

## From a message to a Delivery

Sending a message (`send` in `crates/server/src/deliver.rs`) does this:

1. It checks the rules above.
2. It stores the raw message, encrypted, as a received one is
   ([Storing a message](receiving-mail.md#storing-a-message)). What is stored
   keeps its `Bcc` header, so the sender can see who they sent it to.
3. In one transaction, it adds the Message to the Mailbox under Sent, already
   Read and in its Thread, adds the Delivery, and queues its `deliver` job. The
   same file sent twice is one Message with two Deliveries.

A Delivery is a row of `deliveries`:

| Column | What |
| --- | --- |
| `id` | Random, since every recipient may come to see it. |
| `message_id` | The Message, which keeps the ID its draft had. It isn't a foreign key, so it stays when the Message is deleted for good. |
| `raw_hash` | The hash of the raw message. |
| `sender`, `recipients` | The envelope: the From Address, and everyone in To, Cc and Bcc, each once. |
| `state`, `state_changed_at` | `waiting`, `handing_over`, `handed_over`, `uncertain` or `failed`, and since when. `handing_over` and `uncertain` aren't used until #127. |

A Delivery goes with its Mailbox. It isn't audited, since it is mail.

## Handing it to Postfix

The `deliver` job reads its Delivery, and does nothing unless it is waiting.

**Held Deliveries.** While the Workspace may not send, or the Domain isn't
Sending-ready or later, the job finishes without sending and queues itself to
look again in 5 minutes. A job that finishes has used up no tries, so a Delivery
can be held for as long as it takes.

**Handing over.** The job reads the stored message, takes out every `Bcc` header
(and `Resent-Bcc`), and connects to the outbound Postfix at `POSTHOUSE_OUTBOUND`,
which is `127.0.0.1:2526` unless set. It names the sender and every recipient
first, and gives the message only if Postfix accepts them all. If one is
refused, nobody is sent it, so the next try can't send anyone a second copy.

**The result** is written on a connection of its own, not in the job's
transaction, which rolls back if the job fails
([ADR 0017](adr/0017-a-job-runs-inside-the-transaction-that-claims-it.md)). A
Delivery that Postfix took is `handed_over`. One whose job has failed 8 times
and is dead is `failed`.

**The SMTP client** is a small one of our own, in
`crates/server/src/outbound.rs`, like the LMTP listener on the way in. It speaks
to one known server on loopback, so it needs no TLS and no sign-in. A crate such
as `lettre` has both, but its way of sending a message hides whether a failure
came before or after Postfix was given it, and #127 depends on knowing.

**The log** has a line when a Delivery is made and one when it is handed over,
with the Delivery's ID, how many recipients it has, and Postfix's queue ID, which
finds it in Postfix's own log. The server never logs addresses, subjects or
anything a message says. Postfix's replies repeat addresses, so an error keeps
only their codes, such as `550 5.1.1`. Postfix's own log is
[filtered](#its-log) to match.

## The outbound Postfix

It is an instance of its own, with its own queue and settings, in
`edge/postfix-outbound/`. The inbound one takes mail for our Domains from
anyone. This one takes mail for anyone, but only from the server:

- It listens on loopback, on port 2526, and turns away any other client as it
  connects. The `sendmail` command can't queue mail in it either.
- It sends each recipient's mail to their Domain's MX, over IPv4 only, and uses
  TLS whenever the other server offers it.
- **It has two names.** `myhostname` is its own, and differs from the inbound
  one's. `smtp_helo_name` is the name it greets other servers with, which must
  match the sending IP's reverse DNS. Postfix refuses a server that greets it
  with its own `myhostname`, so with one name our own Domains would refuse our
  mail. Each environment sets both.

Once it has a message, it tries for as long as its queue allows, which is 5
days.

### Its log

Postfix writes addresses in its log, and repeats whatever other servers reply.
So `edge/postfix-outbound/log-filter` runs Postfix, reads all it writes down a
pipe, and passes on only what is safe. The unfiltered log is never written
anywhere.

- **What is kept:** the time, the process, the queue ID, the other server's name
  and IP, delays, sizes, TLS, the status, and reply codes such as `550 5.1.1`.
- **What isn't:** every address, Message-ID and header, and the text of other
  servers' replies. Each is replaced with `[address]` or `[removed]`.
- **It takes each line apart** and writes only the parts it knows, so a kind of
  line it doesn't know shows as `[removed]`. A warning keeps its reason only if
  that is one the system gives, such as `Permission denied`.
- **It is the main process** of its container, and must be of its service in
  production. If it dies, Postfix stops too, rather than run unlogged.

The stand-in's log is filtered in the same way. The inbound Postfix's isn't: it
names senders and recipients, as decided in M1.

`edge/test/test_log_filter.py` tests the filter, and CI runs it.

## Trying it locally

The local stack has two more parts for this:

- `outbound`, the outbound Postfix, on `127.0.0.1:2526`.
- `stand-in`, which plays another provider's mail server. It takes mail for any
  recipient at any domain and files a copy for each, but refuses one whose name
  starts with `refused`.

With the stack up (`bin/dev up`) and the server running (`bin/dev serve`), you
need a Domain that is Sending-ready. `bin/dev smoke` makes one,
`smoke-sending.posthouse.test`, with the Address `hello@`. To use a Domain of
your own, sign up with `records-ready.test` and follow the notes in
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

To see a Delivery held, send with `bin/dev serve` stopped, run
`bin/dev operator pause-sending`, and start the server. Nothing arrives until
you allow the Workspace to send again.

`bin/dev smoke` checks the whole path with a server of its own.

### Nothing leaves the local stack

Whatever a message says and whoever it is to, no mail on the local stack can
reach another machine. Two things see to it (`infra/local/compose.yml`):

- **There is no way out.** All three Postfix containers are only on the `mail`
  network, which Docker makes `internal`: nothing on it has a route to any other
  machine. The `gate` (`infra/local/gate/haproxy.cfg`) is the one way between it
  and the Mac, and passes on four connections only: mail to each Postfix, and
  the inbound one's lookups and deliveries to the server. The outbound Postfix
  takes mail only from the gate's address.
- **Every domain's MX is the stand-in.** The outbound Postfix asks only the
  stack's own DNS, which gives that answer for any name.

`bin/dev smoke` checks the first before it sends any mail.
