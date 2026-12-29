# Receiving mail

How Posthouse takes, reads and stores a message that arrives (build plan,
step 7). This page starts with which recipients mail is taken for, then how
the ingest worker delivers a message, how a message is read, and how it is
stored and downloaded. It ends with how to try it all locally.

## Who mail is taken for

Before Postfix takes a message, it asks the server about each recipient. It
asks through its socketmap table, over TCP: on the server's
`POSTHOUSE_SOCKETMAP_LISTEN`, which is `127.0.0.1:7025` unless set. Only
Postfix may reach it, since it tells whoever asks which Addresses exist.
Locally, Postfix runs in Docker, on a network with no way out, and the server
on the Mac, so Postfix reaches it through the gate
([Nothing leaves the local stack](sending-mail.md#nothing-leaves-the-local-stack)).
The code is
`crates/server/src/socketmap.rs`, and Postfix's side is in
`edge/postfix/main.cf`.

The outbound Postfix asks the server a question of its own, about where mail to
each recipient goes ([Mail to our own Domains](sending-mail.md#mail-to-our-own-domains)).

**The rules.**

- Mail is taken for Domains that are Verified or later. An Unverified
  Domain and a domain Posthouse doesn't know are treated alike: mail for
  them is refused as relaying.
- At a Verified Domain, mail is taken for its Addresses. An Address is
  matched in lower case, and anything from the first `+` in the part
  before the @ is dropped first, so `Joel+News@example.com` is taken for
  `joel@example.com` ([ADR 0019](adr/0019-no-plus-in-addresses.md)).
- Addresses can't contain a `+`: sign-up refuses one, and so does the
  database.
- Every Verified Domain has `postmaster@` and `abuse@`, its Required
  addresses ([ADR 0021](adr/0021-required-addresses.md)). The Check that
  verifies a Domain makes them, and each later Check makes any missing.
  They go in the Mailbox of the Domain's oldest Address, or the
  Workspace's oldest Mailbox if it has none. They are ordinary Addresses,
  so the socketmap and ingest find them like any other. The database
  refuses to delete one while its Domain exists. Other names, such as
  `hostmaster@`, are unknown Addresses unless a Workspace creates them.

**The replies.** Postfix asks three lookups, named `domain`, `mailbox`
and `recipient`, and gives these replies to the sender's `RCPT TO`:

| Recipient | Reply |
| --- | --- |
| An Address at a Verified Domain, with or without a `+` part | `250 2.1.5 Ok` |
| `postmaster@` or `abuse@` at a Verified Domain, its Required addresses | `250 2.1.5 Ok` |
| An unknown Address at a Verified Domain | `550 5.1.1 <…>: Recipient address rejected: No such address` |
| Any Address at an Unverified or unknown domain | `554 5.7.1 <…>: Relay access denied` |
| Any recipient while the server can't answer | `451 4.3.5` or another 4xx, so the sender tries again later |

The server answers "try again later" too when the database fails, never
"not found", so a fault can't bounce real mail.

`bin/dev smoke` starts a server of its own and checks each of the replies
above through real Postfix.

## Delivering a message

Postfix hands each message it takes to the server's ingest worker over LMTP,
on the server's `POSTHOUSE_LMTP_LISTEN`, which is `127.0.0.1:2424` unless set.
As with the socketmap, only Postfix may reach it: it has no authentication,
and listens on loopback in M1 (locally, Docker's bridge on Linux). It moves
to the private network when the edge gets a server of its own. The code is
`crates/server/src/lmtp.rs` for the protocol and `crates/server/src/ingest.rs`
for the rest.

**Replies.** LMTP gives each recipient its own reply after the message:

| What happened | Reply | Postfix then |
| --- | --- | --- |
| The raw message is in object storage and its Message committed | `250 2.0.0` | Removes it from its queue |
| The recipient's Address was deleted, or its Domain went below Verified, since Postfix asked | `550 5.1.1` | Bounces it, for that recipient alone |
| Anything failed, a Mailbox's delivery took over 2 minutes, or the whole delivery took over 8 | `451 4.3.0` | Keeps it and tries again later |
| The message is over 51 MB | `552 5.3.4` | Bounces it |
| 4 messages are being delivered already | `451 4.3.2`, to `DATA` | Tries again later |

The server never answers 550 for a fault, so a fault can't bounce real mail.
Postfix's `message_size_limit` is 50 MB, and the server takes 1 MB more,
for the headers Postfix and Rspamd add after Postfix checks the size. Its
LMTP transport delivers at most 4 messages at once. So the last two rows are
only a guard. Each message is held whole in memory while it is delivered, so
4 at once is about 200 MB at most.

Postfix waits 10 minutes for the replies, and then tries every recipient
again, so a delivery to many Mailboxes stops at 8 minutes: the Mailboxes it
hasn't reached get `451`, and those already delivered keep their `250`.

A recipient is looked up as the recipient check looks it up, by the same
code (`crates/server/src/address.rs`): in lower case, with any quotes round
its local part removed, and anything from the first `+` dropped.

**Each Mailbox gets one Message.** Every recipient of one delivery gets the
same bytes: Postfix's LMTP client adds no header per recipient, and a retry
sends the same queue file. So recipients are grouped by the Mailbox their
Address delivers into, and each Mailbox gets one Message:

1. The Workspace's key is made if it has none, and the raw message stored
   under it. A message already stored isn't written again.
2. If the Mailbox already has a Message with the same SHA-256 hash, the
   recipients are added to it, and that is all: a retry, or a second
   Address of the same Mailbox in another delivery, merges. This changes
   nothing a Device sees, so it takes no Mailbox version.
3. Otherwise, through a `MailboxWrite`, the Message is added at the
   Mailbox's next version, in its Thread, with its Label. A failure undoes
   all of it, but not the stored object, which a retry finds again.

Copies merge only when they are byte for byte the same, with or without a
Message-ID: a mailing list's copy, with its footer, is kept beside the
direct one. Each Workspace has its own key, so mail to two Workspaces is
stored twice, once under each.

**`delivered_to`** lists each recipient as Postfix gave it, in lower case,
with any `+tag` kept, each once: mail to `Joel+News@example.com` and
`joel@example.com` keeps both. A merging copy adds its own. It isn't synced
yet.

**The actor.** The ingest worker's writes are made as
`ingest: <queue id>`, Postfix's queue ID from the `Received` header it adds
on top, or as plain `ingest` when that can't be read. Only a Workspace's
first key is audited: mail itself isn't.

**The log.** Each Mailbox's delivery logs one line: Postfix's queue ID, the
Mailbox and Message IDs, whether the Message was new or merged, its Label,
and the outcome. A recipient refused with `550` logs a line too, as does a
`451` with no Mailbox to name. Never addresses, subjects, Message-IDs or
headers.

**A message that won't parse** is stored anyway, with whatever fields could
be read (see [Reading a message](#reading-a-message)). One that makes the
parser fail outright is stored with no fields, since every retry would fail
the same way. Characters Postgres
can't hold, such as NUL, are dropped from them, and a `Date` outside the
years 1 to 9999 is left out, so nothing a sender writes can make a delivery
fail for good.

### Threads

A new Message joins a Thread through the Message-IDs it names, in the same
Mailbox:

- It is **linked to** the Messages its `In-Reply-To` and its last 100
  `References` name (the nearest ancestors), those that share its own
  Message-ID, and those that arrived earlier and name it. A Message-ID over
  998 characters, a header line's limit, is passed over.
- It joins only the Threads it is linked to whose **subject key** matches its
  own. A reply whose subject was changed starts a Thread of its own, and so
  does a late parent whose subject doesn't match its replies'.
- **A late parent** can link several Threads: replies that arrived first,
  each in a Thread of its own. Then the later Threads' Messages move into the
  earliest, each at the new version, as the sync spec describes, and the
  emptied Threads go.
- **Junk is never threaded with other mail.** A Message filed as Junk starts
  a Thread of its own, which no later Message joins. So does one that is marked
  as Junk later. One taken out of Junk is threaded by these same rules, as if it
  had just arrived (`thread_again` in `crates/server/src/ingest.rs`), except that a
  [report of ours](sending-mail.md#telling-the-sender) goes back to the Thread of the
  message it is about.

Each Message's linked Message-IDs are kept in `message_references`, as their
hashes, so a parent arriving late finds its replies.

### Inbox or Junk

New mail is filed under Inbox, or under Junk when Rspamd marks it:

- its action is `add header` or `rewrite subject`, read from the top
  `X-Rspamd-Action` header; or
- the top `X-Spamd-Result` header lists the symbol `DMARC_POLICY_QUARANTINE`:
  it fails DMARC, and its domain asks for quarantine.

Nothing else in those headers is read. A header counts only under its exact
name, so a sender's `X-Rspamd-Action :`, with a space before the colon,
which Rspamd doesn't remove, is never read as Rspamd's. In `X-Spamd-Result`
only a symbol's name counts, not its options, which can hold the sender's text.
`X-Spamd-Result` holds no action, only whether Rspamd rejects, which is why
the action comes from its own header.

Rspamd itself refuses during SMTP mail whose action is `reject`, such as
GTUBE, and mail that fails DMARC under `p=reject`
(`edge/rspamd/local.d/dmarc.conf`). Its thresholds are Rspamd's defaults
locally, and live in the private overlay in production.

**Forged verdicts.** Rspamd removes every incoming copy of the headers it
adds before adding its own (`edge/rspamd/local.d/milter_headers.conf`), so a
sender can't file their own mail. **Unscanned mail waits:** Postfix's
`milter_default_action` is `tempfail`, so while Rspamd is down senders are
told to try again later. A message that still reaches the ingest worker
without Rspamd's verdict goes to the Inbox, with a warning in the log.

## Reading a message

The `mime` crate (`crates/mime/`) reads a raw message and gives every field
a Message row holds, its threading keys, its snippet and its attachments. It
is plain code with no I/O, built on the `mail-parser` crate, so the engine
can use it too. Its tests run it on the sample messages in
`crates/mime/tests/samples/`.

**Fields.** `date` is the `Date` header in UTC, or null if it is missing or
unreadable. `from`, `to`, `cc` and `reply_to` are lists of `{name, address}`:
groups are flattened into their members, and an entry with no address is left
out. So is `bcc`, which only a message on its way out has
([sending mail](sending-mail.md)). Should `From`, `To`, `Cc` or `Bcc` be there
more than once, everyone in every copy is read. `subject` is decoded, and `""` if missing. `message_id` keeps its angle
brackets, as in the sync spec, such as `<CAF3x9@mail.example.org>`.

**Malformed messages never fail.** Broken MIME, junk headers and a charset
that can't be decoded give whatever fields could be read. Text in an unknown
charset is read as UTF-8, with bytes that aren't valid replaced. Bytes that
aren't a message at all, such as an empty file, give empty fields.

### Threading keys

- **`in_reply_to` and `references`** are the Message-IDs in those headers,
  in the same form as `message_id`, with angle brackets.
- **The subject key** is what a reply's subject is compared against, to tell
  whether it still belongs to its Thread. It is the subject without its
  prefixes, in lower case, with runs of whitespace made one space. The
  prefixes are `Re:`, `Fwd:` and `Fw:` in any case, however often they
  repeat, the common foreign ones such as `AW:`, `SV:` and `VS:`, the French
  spacing `RE :`, and `[list-tag]`s. So `Re: [dev-list] AW: Release notes`
  and `release   notes` have the same key.

`mail-parser` decides what a prefix is. It also strips any word of up to
four letters before a colon at the start, so `Note: lunch` has the key
`lunch`. Both sides of a comparison are stripped the same way, so this
only makes a split slightly less likely.

### The snippet

The snippet is up to about 200 characters of the message's text, for the
message list:

1. The text is the `text/plain` body. When there is none, it is the HTML
   body turned into text, with every `<blockquote>` and what it holds taken
   out first, since that is where an HTML reply puts the message it quotes.
   Comments are passed over. A blockquote that is never closed is kept, with
   everything after it.
2. Quoted lines, those starting with `>`, are dropped. So is a line that
   starts with `On ` and ends with `wrote:`. Gmail wraps a long one into two
   lines, and those two are dropped only when a quote or nothing comes after
   them. So a [reply written here](engine.md#replies) shows only what was typed.
3. A line such as `---------- Forwarded message ----------` with a `From:` line below it begins a
   message forwarded, as here and in Gmail. What stands above it is all that shows. If nothing
   does, the lines that say who sent it are dropped, and what the message says shows.
4. Whitespace, line breaks included, is collapsed to single spaces.
5. A text longer than 200 characters is cut at the last space within the
   final 20, or at 200 characters if there is none.

### Attachments

An attachment is any part marked `Content-Disposition: attachment`, any
part with a filename, or a forwarded message (`message/rfc822`). Two kinds
are left out, since they show in the message:

- A part whose `Content-ID` the HTML uses as `cid:`: an inline image.
- A text part that `mail-parser` shows as part of the body, even with a
  filename.

Apple Mail marks every attachment as inline, so a part marked inline with a
filename is still an attachment when it doesn't show in the body.

A forwarded message is one attachment, with or without a name. The parts
inside it aren't listed.

Each attachment has its part number, its filename (or null), its MIME type in
lower case and its size in bytes once decoded, as in the sync spec.

**Spans.** For each attachment, `attachment_spans` also gives where its
body lies in the raw message, still encoded: its start and end byte, and its
transfer encoding (`none`, `base64` or `quoted-printable`), with its MIME
type and `charset`. Decoding `raw[start..end]` with that encoding gives the
attachment, and `decode_span` does that just as `decode_part` would. The
server keeps them in the Message's `attachment_spans`, under each part
number, as `{"2": {"start": 616, "end": 2040, "encoding": "base64",
"content_type": "application/pdf", "charset": null}}`. Spans aren't synced:
the server keeps them so a `/parts` download reads only the part it needs. An
attachment is always a part of the message itself, never of a message
forwarded inside it, so its offsets are into the raw message. A span whose
MIME type or `charset` holds a NUL isn't kept, since Postgres can't store
it as it is.

**Part numbers** are IMAP's:

- A message that isn't multipart has one part, `1`, its body.
- The parts of a multipart are numbered `1`, `2` and on, and their own
  parts `1.1`, `1.2` and so on.
- Inside a forwarded message numbered `4`, its parts are `4.1`, `4.2` and
  on, or `4.1` alone is its body if it has one part.

`decode_part` decodes one part by its number, for
`/raw/{hash}/parts/{part}`. It undoes base64 or quoted-printable and gives
the bytes with the part's MIME type, filename and `charset`. A text part's
bytes stay in its own charset, so the server sends that charset in its
`Content-Type`. A number that names no part gives nothing.

## Storing a message

Raw messages live in object storage: SeaweedFS on the local stack, Hetzner
Object Storage in production. Each is encrypted with a key that belongs to
its Workspace, in chunks, under a name that hides its hash
([ADR 0018](adr/0018-stored-mail-encrypted-per-workspace.md)). The code is in
`crates/server/src/storage/`, and object storage sits behind its `Blobs`
seam, which tests keep in memory.

**Workspace keys.** A Workspace's key is 256 random bits, made the first time
it receives mail. It is kept in `workspace_keys`, encrypted with AES-256-GCM
under the master key, with the master key's version beside it, as DKIM keys
are. The Workspace's ID is bound into the encryption, so a key moved to
another Workspace's row doesn't decrypt. A key is committed on its own,
before any mail is stored under it, so a delivery that fails leaves its
object under a name a retry finds again. When two deliveries make a
Workspace's first key at once, the first one stored wins and both use it.
The table is audited, and the key shows in entries only as `"[secret]"`.

**Objects.** From the Workspace's key, HKDF-SHA256 derives two keys: one
that names objects, and one for each message, from its hash, that encrypts
it. A message is stored at `workspaces/<workspace id>/raw/<name>`, where the
name is the HMAC-SHA256 of the message's SHA-256 hash, in hex, so the storage
never sees the hash. Its bytes are:

- a version byte, `1`;
- the message sealed with AES-256-GCM in 64 KiB chunks, using the STREAM
  construction: each chunk's nonce is its index and whether it is the last,
  and the version byte is bound into every chunk. Chunks can't be reordered,
  dropped or cut off at the end without failing to decrypt. An empty message
  is one empty chunk.

Since each message has its own key, sealing is the same every time, and a
message already stored isn't written again.

**Deleting a Workspace** deletes its key first, in the same transaction, so
the server can't read its mail from then on. The key stays in the database's
backups for a while, and the deleted objects stay hidden in the bucket for 15
days ([deleted mail](deleted-mail.md)). Deleting the Workspace queues the
`raw-delete` job, which removes its objects 100 at a time, queueing itself
again until none are left. A job that dies tries again a day later. The job
is queued by the Workspace's deletion, not its key's, so a key deleted by
hand earlier doesn't stop the objects going with the Workspace; until then
they stay, unreadable.

A delivery can take a Workspace's key just before the Workspace is deleted
and finish writing after the job has cleared its objects. So after writing,
a delivery looks the key up again, and if it is gone, deletes what it wrote
and fails.

**Removing what nothing needs** in a Workspace that stays is the `raw-clean-up` job's
work ([deleted mail](deleted-mail.md#what-the-server-removes-and-when)). So that it never
takes a copy that a delivery is about to rely on, a delivery writes a row in `uploads` before it
looks whether the message is stored. The row is needed for a day, and then the job drops it.

## Downloading a message

Devices download stored mail as the sync spec's section 7 says:

- `HEAD` and `PUT` on the same path are for [uploads](specs/sync-protocol.md#uploading-m2),
  in `crates/server/src/uploads.rs`. What has come of an unfinished one is on the server's disk
  until it is whole ([ADR 0039](adr/0039-unfinished-uploads-on-the-servers-disk.md)), in
  `crates/server/src/storage/partials.rs`.
- `GET /v1/mailboxes/{mailbox_id}/raw/{hash}` gives the raw message as
  `message/rfc822`. It reads and decrypts 1 MiB at a time, so memory stays
  small whatever the message's size.
- `GET /v1/mailboxes/{mailbox_id}/raw/{hash}/parts/{part}` gives one part,
  decoded, with its own `Content-Type`. For an attachment, it reads and
  decrypts only the chunks its span lies in, then decodes the span, so
  memory is bounded by the part. Any other part, and an attachment whose
  span is missing or was recorded before spans held its type, is found by
  parsing the whole message, which reads and decrypts all of it.
- `GET /v1/mailboxes/{mailbox_id}/raw/{hash}/body` gives the raw message
  without what its attachments hold, by the same spans, for a Device that
  opens a message with large ones. It reads at most once for each 1 MiB of
  the message, however many attachments there are. If any listed has no span
  that can be used, the whole message is parsed.

All three answer only for a hash that a Message in the Mailbox holds. A hash held
only by another Mailbox, or by none, is `not-found`, as is a Mailbox the User
can't open, so the answer never says what is stored elsewhere.

A raw message's first 1 MiB is decrypted before anything is sent, so an
object that won't decrypt answers `500`. One that fails later can only cut
the download off. The request log names each download's route, never its
path, which holds the hash.

Both take a `Range` of one span of bytes (`bytes=a-b`, `bytes=a-` or
`bytes=-n`), answering `206` with its `Content-Range`; a raw message's range
decrypts only the chunks it falls in. A part's range counts its decoded
bytes, so the part is decoded whole and the range sliced from it. A range
that starts past the end gets `416`. Several ranges, or a `Range` that can't
be read, get the whole body, and so does an `If-Range` that doesn't match the
`ETag`. Downloads aren't compressed, so a range counts the message's own
bytes. They may be cached for good, privately, since the bytes behind a hash
never change, and they tell a browser never to sniff their type or run them.

## Nudging the apps

Once a message is stored, every Device that is connected to
[`/v1/live`](specs/sync-protocol.md#8-nudges) hears that its Mailbox has a
new version, and pulls the changes.

- **Triggers send the nudges.** A trigger on `mailboxes` sends a `NOTIFY`
  on the `nudges` channel whenever a Mailbox's version changes. Postgres
  delivers a `NOTIFY` only when its transaction commits, so a rolled-back
  write nudges no one. Because the trigger is on the table, every write that
  bumps a version nudges, the ingest worker's or anything else's. Triggers
  on `workspace_members`, `mailbox_access` and `addresses` send `me` nudges
  to the Users whose `/v1/me` they change. For an Address, that is everyone
  who can open its Mailbox, or either Mailbox if it moves. A trigger on deleting from
  `devices` closes the revoked Device's socket with `4001` at once
  (`migrations/*_nudges.sql` and `*_nudge_every_address.sql`).
- **The server routes each one.** It listens on `nudges` and, for each
  Mailbox nudge, looks up in `mailbox_access` who can open the Mailbox now.
  Nothing is cached per socket, so a User whose access was just removed
  hears nothing more of it.
- **A lost nudge closes every socket.** Postgres doesn't keep a `NOTIFY` for
  a listener that isn't connected. So when the server's listening connection
  drops, or it can't look up who can open a Mailbox, it closes every socket
  with `1012`. The apps reconnect and catch up through `/v1/me`, which the
  spec already has them do each time a socket opens. While the connection is
  down the server tries to listen again each second, and once it is
  listening it closes every socket once more, for any that opened in
  between. A failed lookup is tried again for about a second first.
- **A socket that falls behind is closed.** One that answers none of three
  pings, can't take a write within 10 seconds, or has 32 nudges waiting is
  closed, and its app catches up when it reconnects.
- **One socket per Device.** A new socket from a Device closes its older one
  with `1000`.

## Trying it locally

With the local stack up (`bin/dev up`) and the server running
(`bin/dev serve`), Postfix takes mail for the Addresses of Verified Domains,
and the ingest worker stores it in the local SeaweedFS and Postgres.

- `bin/send-mail joel@example.test` sends a test message through Postfix and
  Rspamd. `--subject` and `--body` set its text, `--reply-to <message-id>`
  makes it a reply, `--gtube` sends GTUBE, which Postfix refuses, and
  `--spam` sends a message whose subject the local Rspamd scores past
  `add header` (`infra/local/rspamd/override.d/regexp.conf`), which is filed
  as Junk. `--file` sends a message file as it is. Name several Addresses to
  send to them all at once.
- `bin/dev mail` lists the latest Messages stored, with their Labels and who
  they were delivered to. One the Mailbox sent has only its Label.
- `bin/dev logs postfix` shows Postfix's side, and the server logs each
  delivery.

`bin/dev smoke` checks the whole path with a server of its own: a message
to two Addresses of one Mailbox is one Message in the Inbox, a forged
Rspamd verdict is ignored, spam is filed as Junk, and GTUBE is refused.
