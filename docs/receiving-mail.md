# Receiving mail

How Posthouse takes, reads and stores a message that arrives (build plan,
step 7). This page starts with which recipients mail is taken for, then
how a message is read, then how it is stored and downloaded. The ingest
worker and the rest of step 7 are added as they are built.

## Who mail is taken for

Before Postfix takes a message, it asks the server about each recipient. It
asks through its socketmap table, over TCP: on the server's
`POSTHOUSE_SOCKETMAP_LISTEN`, which is `127.0.0.1:7025` unless set. Only
Postfix may reach it, since it tells whoever asks which Addresses exist.
Locally, Postfix runs in Docker and the server on the Mac, so Postfix
reaches it at `host.docker.internal`. The code is
`crates/server/src/socketmap.rs`, and Postfix's side is in
`edge/postfix/main.cf`.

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

**The replies.** Postfix asks three lookups, named `domain`, `mailbox`
and `recipient`, and gives these replies to the sender's `RCPT TO`:

| Recipient | Reply |
| --- | --- |
| An Address at a Verified Domain, with or without a `+` part | `250 2.1.5 Ok` |
| An unknown Address at a Verified Domain | `550 5.1.1 <…>: Recipient address rejected: No such address` |
| Any Address at an Unverified or unknown domain | `554 5.7.1 <…>: Relay access denied` |
| Any recipient while the server can't answer | `451 4.3.5` or another 4xx, so the sender tries again later |

The server answers "try again later" too when the database fails, never
"not found", so a fault can't bounce real mail.

Until the ingest worker exists, local Postfix puts the mail it takes into
one Maildir (`bin/dev mail` lists it). `bin/dev smoke` starts a server of
its own and checks each of the replies above through real Postfix.

## Reading a message

The `mime` crate (`crates/mime/`) reads a raw message and gives every field
a Message row holds, its threading keys, its snippet and its attachments. It
is plain code with no I/O, built on the `mail-parser` crate, so the engine
can use it too. Its tests run it on the sample messages in
`crates/mime/tests/samples/`.

**Fields.** `date` is the `Date` header in UTC, or null if it is missing or
unreadable. `from`, `to`, `cc` and `reply_to` are lists of `{name, address}`:
groups are flattened into their members, and an entry with no address is left
out. `subject` is decoded, and `""` if missing. `message_id` keeps its angle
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
   them.
3. Whitespace, line breaks included, is collapsed to single spaces.
4. A text longer than 200 characters is cut at the last space within the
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
transfer encoding (`none`, `base64` or `quoted-printable`). Decoding
`raw[start..end]` with that encoding gives the attachment. Spans aren't
synced: the server keeps them so a `/parts` download can read only the part
it needs ([#30](https://github.com/joelmoss/posthouse/issues/30)). An
attachment is always a part of the message itself, never of a message
forwarded inside it, so its offsets are into the raw message.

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
its mail can't be read from then on. Deleting the Workspace queues the
`raw-delete` job, which removes its objects 100 at a time, queueing itself
again until none are left. A job that dies tries again a day later. The job
is queued by the Workspace's deletion, not its key's, so a key deleted by
hand earlier doesn't stop the objects going with the Workspace; until then
they stay, unreadable.

A delivery can take a Workspace's key just before the Workspace is deleted
and finish writing after the job has cleared its objects. So after writing,
a delivery looks the key up again, and if it is gone, deletes what it wrote
and fails.

## Downloading a message

Devices download stored mail as the sync spec's section 7 says:

- `GET /v1/mailboxes/{mailbox_id}/raw/{hash}` gives the raw message as
  `message/rfc822`. It reads and decrypts 1 MiB at a time, so memory stays
  small whatever the message's size.
- `GET /v1/mailboxes/{mailbox_id}/raw/{hash}/parts/{part}` gives one part,
  decoded, with its own `Content-Type`. Finding a part means parsing the
  whole message, so this one reads and decrypts all of it, for now
  ([#30](https://github.com/joelmoss/posthouse/issues/30)).

Both answer only for a hash that a Message in the Mailbox holds. A hash held
only by another Mailbox, or by none, is `not-found`, as is a Mailbox the User
can't open, so the answer never says what is stored elsewhere.

A raw message's first 1 MiB is decrypted before anything is sent, so an
object that won't decrypt answers `500`. One that fails later can only cut
the download off. The request log names each download's route, never its
path, which holds the hash.

Both take a `Range` of one span of bytes (`bytes=a-b`, `bytes=a-` or
`bytes=-n`), answering `206` with its `Content-Range`; a raw message's range
decrypts only the chunks it falls in. A range that starts past the end gets
`416`. Several ranges, or a `Range` that can't be read, get the whole body,
and so does an `If-Range` that doesn't match the `ETag`. Downloads aren't
compressed, so a range counts the message's own bytes. They may be cached
for good, privately, since the bytes behind a hash never change, and they
tell a browser never to sniff their type or run them.
