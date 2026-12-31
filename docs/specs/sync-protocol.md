# Sync protocol

Draft for review, 2026-12-02.

How the Mac and iPhone apps talk to the Posthouse server: how a Device signs
in, learns which Mailboxes its User can open, keeps a copy of each Mailbox up to
date, hears that something changed, and sends the Actions a User takes. The
words used here are defined in [GLOSSARY.md](../../GLOSSARY.md).

Each section is marked with the milestone that builds it. **M1** builds
sign-in, sync, bodies and nudges. **M2** builds Actions and uploads. The Action
rules are written now so the protocol doesn't change shape when they arrive.

The decisions behind this spec:

- [ADR 0006](../adr/0006-workspaces-own-mailboxes.md): Workspaces own Domains
  and Mailboxes; Users join them.
- [ADR 0007](../adr/0007-a-change-log-per-mailbox.md): one change log per
  Mailbox.
- [ADR 0008](../adr/0008-labels-on-messages.md): Labels on Messages, no
  folders.
- [ADR 0009](../adr/0009-changes-return-latest-state.md): changes return each
  object's latest state.
- [ADR 0010](../adr/0010-outbox-replayed-over-server-state.md): Devices replay
  the outbox over the server's state.

## Contents

1. [Conventions](#1-conventions) (M1)
2. [Signing in](#2-signing-in) (M1)
3. [What a User can open](#3-what-a-user-can-open) (M1)
4. [Versions and changes](#4-versions-and-changes) (M1)
5. [First sync and Resync](#5-first-sync-and-resync) (M1)
6. [Messages and Labels](#6-messages-and-labels) (M1)
7. [Bodies and uploads](#7-bodies-and-uploads) (M1, uploads M2)
8. [Nudges](#8-nudges) (M1)
9. [Actions](#9-actions) (M2)
10. [Errors and busy servers](#10-errors-and-busy-servers) (M1)
11. [Not covered](#11-not-covered)
12. [Testing this spec](#12-testing-this-spec)

## 1. Conventions

- **Transport:** HTTPS only, at `https://posthouse.email/v1/`. Every path
  starts with `/v1/`; a change that breaks existing apps gets a new prefix.
- **Format:** JSON, UTF-8. Responses are compressed when the request allows it
  (`Accept-Encoding: gzip` or `zstd`). The types live in `crates/protocol` and
  are shared by the server and the engine.
- **Field names:** `snake_case`. A field with no value is `null`, never left
  out, except where a section says otherwise.
- **IDs:** UUIDv7, sent as lowercase strings. A Device may create the ID of
  anything it creates (an Action, a draft, a Label), and the server keeps that
  ID.
- **Times:** RFC 3339, in UTC, with a `Z`: `"2026-12-02T09:14:07Z"`.
- **Versions:** integers, sent as JSON numbers. They stay below 2⁵³.
- **Content hashes:** SHA-256 of the raw bytes, as 64 lowercase hex characters.
- **App version:** every request carries a `Posthouse-App` header naming the
  app and its version, such as `Posthouse-App: mac 1.4.0 (212)`. If the server
  no longer supports that version, it answers `426 Upgrade Required` (see
  [section 10](#10-errors-and-busy-servers)) and the app asks the person to
  update.
- **Signing requests:** every request after sign-in carries
  `Authorization: Bearer <access token>`.

## 2. Signing in

A Device is one installed app signed in as one User. It has its own refresh
token, and the User can revoke it from the website. A Device is signed in as
one User at a time; switching User means signing out.

### Passkey (the default)

The app signs in with a passkey for the `posthouse.email` domain, so the same
passkey works on the website and in the apps.

```
POST /v1/auth/passkey/begin
```

Response:

```json
{
  "challenge_id": "0193a4f2-7c1e-7b3a-9d2e-5f6a7b8c9d01",
  "public_key": {
    "challenge": "q83vEjRWeJA",
    "rp_id": "posthouse.email",
    "timeout_ms": 120000,
    "user_verification": "required"
  }
}
```

`public_key` holds the WebAuthn request options the operating system's passkey
sheet needs. The challenge is used once and expires after its timeout. A
passkey is all it takes to sign in, so the person must be verified (Face ID,
Touch ID or a PIN), not just present.

```
POST /v1/auth/passkey/finish
```

```json
{
  "challenge_id": "0193a4f2-7c1e-7b3a-9d2e-5f6a7b8c9d01",
  "credential": {
    "id": "AbCdEf",
    "client_data_json": "eyJ0eXBlIjoid2ViYXV0aG4uZ2V0In0",
    "authenticator_data": "SZYN5YgOjGh0NBcPZHZgW4",
    "signature": "MEUCIQ",
    "user_handle": "AZOk8nwe"
  },
  "device": {
    "name": "Joel's MacBook Pro",
    "platform": "mac"
  }
}
```

The `credential` fields are the WebAuthn assertion, each base64url without
padding. `device.name` is shown on the website's list of Devices; `platform`
is `mac` or `ios`. The response is a [token pair](#token-pair).

### Password (the fallback)

For a User without a passkey on this Device, the app offers the same password
the website uses. The User signs in with their sign-in address, the Address
they signed up with, which belongs to them alone even though several Users
may open its Mailbox.

```
POST /v1/auth/password
```

```json
{
  "sign_in_address": "joel@example.com",
  "password": "correct horse battery staple",
  "device": {
    "name": "Joel's MacBook Pro",
    "platform": "mac"
  }
}
```

The response is a [token pair](#token-pair). A wrong sign-in address or
password gets the same `401` either way, so the answer never says which
sign-in addresses exist.

After too many failed guesses for one sign-in address, password sign-in for
that address answers `429` until the wait ends, even with the right password
and from anywhere. Someone who knows a User's sign-in address can therefore
keep them out of password sign-in. We accept that, because otherwise guesses
spread across many IP addresses would never be stopped, and passkey sign-in,
which asks for no address, is unaffected.

### Token pair

Every successful sign-in and refresh returns:

```json
{
  "device_id": "0193a4f2-7c1e-7b3a-9d2e-5f6a7b8c9d02",
  "access_token": "pha_3q2Z8x1VbN7kLm4Rt6Yw9Pd0",
  "access_expires_at": "2026-12-02T10:14:07Z",
  "refresh_token": "phr_7Hj2Kd9Ls1Qw5Er8Ty3Uo6Ip4",
  "refresh_expires_at": "2027-03-02T09:14:07Z"
}
```

- **Access tokens** are random strings the server stores (as a hash). Each
  lasts one hour.
- **Refresh tokens** belong to one Device. Each one is used once: a refresh
  returns a new pair and the old refresh token stops working. A refresh token
  expires after 90 days without use.
- If an old refresh token is used again, someone has a copy of it. The server
  revokes the Device, and both copies stop working.
- **Except a retry:** a refresh whose answer was lost (a weak signal) is sent
  again with the same token. If that token was first used under 60 seconds
  ago, and the refresh token it produced hasn't been used yet, the server
  returns a fresh pair and discards the pair the lost answer carried.
- The app keeps both tokens in the Keychain, and passes them to the engine.

### Refreshing and signing out

```
POST /v1/auth/refresh
```

```json
{
  "refresh_token": "phr_7Hj2Kd9Ls1Qw5Er8Ty3Uo6Ip4",
  "history": "5f0c8d1e-3b7a-4c52-9e64-d1a2b3c4d5e6"
}
```

`history` (M2) is the [History](#histories) in the Device's last `/v1/me`, or
`null` if it has none. The response is a new [token pair](#token-pair). The
engine refreshes a few minutes before the access token expires, and again after
any `401`.

- **One refresh at a time:** the engine never sends two refreshes at once; a
  second caller waits for the first one's result. The server also takes a lock
  while it refreshes, so two refreshes with one token can't both find it
  unused.
- **The old access token** keeps working until it expires, so requests already
  on their way don't fail during a refresh.
- **A Device whose refresh token has expired** (90 days unused) is removed, and
  drops off the website's list of Devices.

```
POST /v1/auth/sign-out
```

No body. Revokes the Device that sent it. The app then deletes its local
store, outbox included, and its tokens.

### After a restore

**M2.** A server restored from a backup doesn't know a token issued after that
backup. Nothing was revoked, and the Device may hold Actions and drafts that
exist nowhere else.

- If the server doesn't know a refresh token and `history` isn't its current
  History, it answers `401` with `sign-in-again`. If `history` is current or
  `null`, or an app from before M2 left it out, it answers `device-revoked`.
- On `sign-in-again` the app deletes its tokens, keeps its store, and asks the
  person to sign in.
- An app that named no `history` does the same on `device-revoked`, because the
  server can't tell it whether the token was revoked or lost. Only a store that
  has never recorded a History names none: one from before M2, or one just begun
  afresh, that hasn't fetched `/v1/me` since.
- The engine opens the kept store again only for the same User, whose ID the
  store holds. If someone else signs in, the app says what would be lost and
  asks before deleting it.
- A Device that was revoked before the backup, and hasn't connected since, gets
  the same answer, because the server can't tell the two apart. It can fetch
  nothing until someone signs in, but it keeps the mail it already had.

## 3. What a User can open

Workspaces, Mailboxes and settings are fetched with an ordinary call, not
synced through a change log.

```
GET /v1/me
```

```json
{
  "user": {
    "id": "0193a4f2-7c1e-7b3a-9d2e-5f6a7b8c9d03"
  },
  "history": "5f0c8d1e-3b7a-4c52-9e64-d1a2b3c4d5e6",
  "workspaces": [
    {
      "id": "0193a4f2-7c1e-7b3a-9d2e-5f6a7b8c9d04",
      "name": "Moss household"
    }
  ],
  "mailboxes": [
    {
      "id": "0193a4f2-7c1e-7b3a-9d2e-5f6a7b8c9d05",
      "workspace_id": "0193a4f2-7c1e-7b3a-9d2e-5f6a7b8c9d04",
      "primary_address": "joel@example.com",
      "name": "Joel Moss",
      "addresses": ["joel@example.com", "shop@example.com"],
      "version": 1042
    }
  ]
}
```

- `history` is the [History](#histories) every version in the answer belongs
  to.
- `workspaces` lists every Workspace the User is a member of, even one in
  which they can open no Mailbox.
- `mailboxes` lists every Mailbox the User can open, with its current version.
  The app syncs each one separately. `primary_address` is `null` while the
  Mailbox has no primary address. `addresses` is every Address whose mail comes to it, the primary
  one first, so that a reply to everyone leaves them all out. A server from before it leaves it out.
- `name` is what people see beside the address on mail from the Mailbox: the app puts it in the
  `From` of what is written there. It is `null` for a Mailbox that nobody has named, and a server
  from before it leaves it out. Both mean that `From` is the address alone. The server takes a draft
  with any name in `From`, or none, so one built before a change is still sent. A change nudges `me`,
  and leaves the Mailbox's version as it was.
- The app fetches `/v1/me` after signing in, whenever it gets a
  [`me` nudge](#8-nudges), and each time it connects to `/v1/live`.
- **A Mailbox that has gone from the list** (the User lost access to it, or it
  was deleted): the Device deletes its local copy of that Mailbox, drops that
  Mailbox's outbox entries, and tells the person if any Actions were dropped.
- **A new Mailbox in the list:** the Device runs a
  [first sync](#5-first-sync-and-resync) for it.

## 4. Versions and changes

### Versions

Each Mailbox has one Version, a counter that only goes up.

- Every Message and Label records the version at which it last changed.
- Everything one database transaction changes in a Mailbox shares one version.
- The server takes a lock on the Mailbox's row for every write to that
  Mailbox, so versions are used in the order their transactions commit. A
  Device that has seen version 6 can't later be missing a change made at
  version 5.
- A Message or Label removed from a Mailbox leaves a deletion marker, recording
  the version at which it went. Deletion markers are kept for 30 days.

### Histories

A version means something only within its History. When the server's data is
restored from a backup, each Mailbox goes back to an earlier version, and the
same numbers are then used again for other changes. So a restore begins a new
History, with a new random ID ([ADR 0026](../adr/0026-a-restore-begins-a-new-history.md)).

- The Device keeps the History its version belongs to, from first sync, and
  sends it with every request for changes.
- When `/v1/me` names another History than the Device's, every Mailbox is
  behind, even one whose version is the same.
- A Device that has a version but no History, since it synced before the server
  named them, does a [Resync](#resync).

### Asking for changes

```
GET /v1/mailboxes/{mailbox_id}/changes?since={N}&history={H}&cursor={cursor}
```

`since` is the last version the Device finished syncing, and `history` the
[History](#histories) it belongs to. `cursor` is left out for the first page.

The answer holds the latest state of every Message and Label whose version is
above `N`, sent whole, plus every deletion marker above `N`
([ADR 0009](../adr/0009-changes-return-latest-state.md)). A Message that
changed five times since `N` appears once.

A page that is not the last:

```json
{
  "labels": [],
  "messages": [
    {
      "id": "0193a4f2-7c1e-7b3a-9d2e-5f6a7b8c9d10",
      "thread_id": "0193a4f2-7c1e-7b3a-9d2e-5f6a7b8c9d11",
      "version": 1040,
      "raw": "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08",
      "size": 48213,
      "received_at": "2026-12-02T09:14:07Z",
      "date": "2026-12-02T09:14:02Z",
      "from": [{ "name": "Ada Lovelace", "address": "ada@example.org" }],
      "to": [{ "name": null, "address": "joel@example.com" }],
      "cc": [],
      "reply_to": [],
      "subject": "Plans for Thursday",
      "message_id": "<CAF3x9@mail.example.org>",
      "snippet": "Are we still on for Thursday? I've booked the room from two.",
      "attachments": [
        {
          "part": "2",
          "filename": "agenda.pdf",
          "type": "application/pdf",
          "size": 120394
        }
      ],
      "labels": ["0193a4f2-7c1e-7b3a-9d2e-5f6a7b8c9d20"],
      "flags": ["read"],
      "was_sent": false
    }
  ],
  "deleted": [],
  "next_cursor": "djEwNDA6MDE5M2E0ZjI",
  "version": null
}
```

The last page:

```json
{
  "labels": [
    {
      "id": "0193a4f2-7c1e-7b3a-9d2e-5f6a7b8c9d21",
      "version": 1041,
      "name": "Work/Clients",
      "role": null
    }
  ],
  "messages": [],
  "deleted": [
    {
      "kind": "message",
      "id": "0193a4f2-7c1e-7b3a-9d2e-5f6a7b8c9d12",
      "version": 1042
    }
  ],
  "next_cursor": null,
  "version": 1042
}
```

- **Order:** changed Labels come first, in version order, then by ID. Then
  Messages and deletion markers, together in version order, then by ID within
  a version. Labels go first because a Label's latest version can be higher
  than that of a Message that refers to it (the Label was renamed after the
  Message got it), and the Device should know every Label a Message names.
- **Pages** hold up to 500 objects in all. `next_cursor` is opaque; the Device
  passes it back unchanged with the same `since`.
- **The first page fixes where the pages stop.** The server reads the
  Mailbox's version `V` with the first page, and every page holds only what
  changed above `N` and up to `V`. Anything that changes while the Device
  pages through gets a version above `V`, so its next request, since `V`,
  picks it up. Without this, a Label changed after the Device had passed the
  Labels would be missed. Labels are the exception, because they don't stop at
  `V`. A Label renamed while the Device pages through the Labels is sent in its
  latest state, so a Message never names a Label the Device hasn't had. The
  Device may get that Label again on its next request, which is harmless.
- **Only the last page carries the new version**, which is `V`. On every
  other page `version` is `null` and `next_cursor` is not. The Device saves
  the new version only after the last page, so a Device stopped part-way
  through starts again from its old `N`. Seeing some objects twice is
  harmless (see below).
- **Nothing changed:** a single last page with empty lists and
  `version` equal to `N`.
- **Too far behind:** if `N` is older than the Mailbox's oldest kept deletion
  marker, the answer is `410 Gone` with the
  [`changes-expired` problem](#10-errors-and-busy-servers), and the Device does
  a [Resync](#resync).
- **Another History:** if `H` isn't the server's current one, the server was
  restored from a backup since the Device synced. The Device's copy can't be
  trusted, whatever `N` is, and the answer is the same `410 changes-expired`.
  An app from before Histories sends no `history`, and is checked by `N`
  alone.
- **Ahead of the server:** if `N` is above the Mailbox's current version, the
  answer is `410 changes-expired` too.
- **Bad requests:** a `since` that is missing or not a whole number of at
  least 0, a `history` that isn't a UUID, or a cursor the server didn't issue
  for this `since`, is a `400 bad-request`. A Mailbox ID that isn't a UUID is a
  `404 not-found`, as for a Mailbox the User can't open.

### Applying changes

**The higher version wins.** A Device keeps, for each Message and Label, the
copy with the highest version it has seen, wherever that copy came from: a
page of changes, a first-sync page, or an Action's result. It ignores any copy
with a lower version than the one it holds. A deletion marker removes the
object if the marker's version is higher than the copy the Device holds.

Applying changes updates the Device's copy of the server state only. What the
app shows is that state with the outbox's Actions laid on top (see
[section 9](#9-actions)).

## 5. First sync and Resync

A Device keeps the metadata of every Message in each Mailbox it syncs. Only
bodies and attachments are limited by its storage budget. (How much the
iPhone keeps is decided in M4.)

### First sync

1. **Labels, and the version to start from.**

   ```
   GET /v1/mailboxes/{mailbox_id}/labels
   ```

   ```json
   {
     "labels": [
       {
         "id": "0193a4f2-7c1e-7b3a-9d2e-5f6a7b8c9d20",
         "version": 1,
         "name": "Inbox",
         "role": "inbox"
       },
       {
         "id": "0193a4f2-7c1e-7b3a-9d2e-5f6a7b8c9d22",
         "version": 1,
         "name": "Archive",
         "role": "archive"
       },
       {
         "id": "0193a4f2-7c1e-7b3a-9d2e-5f6a7b8c9d21",
         "version": 1041,
         "name": "Work/Clients",
         "role": null
       }
     ],
     "version": 1042,
     "history": "5f0c8d1e-3b7a-4c52-9e64-d1a2b3c4d5e6"
   }
   ```

   Every Label, unpaged, read together with the Mailbox's current version `V`
   and the [History](#histories) it belongs to.

2. **Messages, newest first.**

   ```
   GET /v1/mailboxes/{mailbox_id}/messages?cursor={cursor}
   ```

   ```json
   {
     "messages": [],
     "next_cursor": "cjE3MzMxMzA4NDc6MDE5M2E0ZjI",
     "history": "5f0c8d1e-3b7a-4c52-9e64-d1a2b3c4d5e6"
   }
   ```

   Pages of up to 500 Messages, newest `received_at` first, with the same
   Message fields as changes. The inbox is usable after the first page. Bodies
   follow in the background. `next_cursor` is `null` on the last page.

   `history` is the History the page was read in. If it isn't the one the Labels
   came with, the server was restored in between, and the Device starts first
   sync again. It keeps nothing of that page.

3. **Changes since `V`.** Once the last page is in, the Device pulls
   [changes](#asking-for-changes) since `V` and from then on syncs as normal.

The Messages pages are not frozen at `V`. Mail that arrives, changes or is
deleted while they download may show up both in a page and in the changes
after `V`. The [higher-version rule](#applying-changes) makes that harmless:
the Device ends up with the newest copy of everything.

### Resync

When a Device gets `410 Gone` for changes, it has been away longer than the
Mailbox's deletion markers are kept, or the server was restored from a backup.
It runs first sync again, then removes any local Message or Label that the new
first sync didn't return.

Bodies and attachments already on the Device are kept: they are stored by
content hash and never change, so none is downloaded twice. The outbox is kept
too, and replays over the new state as usual.

If the [History](#histories) changed, an Action still in the outbox may already
have a result from the old one. That result's version means nothing now, and
the restore may have lost the Action's effect. So the Device forgets the result
and sends the Action again with the same ID. It goes before any Action taken later,
since the server takes no batch that names [another History](#sending-the-outbox).

A System label can come back with another ID: a restore to before the migration that
added Archive has it made again. A Label with the same `role` but a new `id` takes the
old one's place, on the Device's Messages and in the outbox, or an archive that named
the old one would [change nothing](#conflict-rules). So a Device sends none of a
Mailbox's Actions until its copy is of the server's History, however it heard of the
restore: it does the Resync first.

## 6. Messages and Labels

Only Messages and Labels travel in a Mailbox's changes. A Thread is not an
object of its own: it is the `thread_id` on each Message, and the Device works
out each Thread's subject, people, Labels and Flags from its Messages. When
the server joins or splits Threads (a late-arriving message links two of
them), each affected Message gets the new `thread_id` and a new version.

### Message fields

| Field | Meaning |
| --- | --- |
| `id` | The Message's ID |
| `thread_id` | The Thread it belongs to |
| `version` | The version at which it last changed |
| `raw` | Content hash of its raw message (see [section 7](#7-bodies-and-uploads)) |
| `size` | Size of the raw message, in bytes |
| `received_at` | When Posthouse received or stored it; for a draft, when it was last saved |
| `date` | Its `Date` header, or `null` if missing or unreadable |
| `from`, `to`, `cc`, `reply_to` | Lists of `{name, address}`; `name` may be `null` |
| `subject` | Its `Subject` header, decoded; `""` if missing |
| `message_id` | Its `Message-ID` header, or `null` |
| `snippet` | Up to about 200 characters of its text, for the message list |
| `attachments` | For each attachment: `part`, `filename`, `type` (MIME type) and `size` in bytes |
| `labels` | IDs of the Labels it carries |
| `flags` | The Flags set on it: any of `read`, `starred`, `answered` |
| `was_sent` | Whether it is [a draft whose message went already](#a-draft-whose-message-went-already). `false` for all other mail, sent mail included. A server from before this leaves it out, which says nothing either way |

The server parses every message when it arrives, so the snippet and the
attachment list cost it nothing extra, and the list can show them without
downloading a body. A draft is a Message carrying the Drafts label.

### Labels

| Field | Meaning |
| --- | --- |
| `id` | The Label's ID |
| `version` | The version at which it last changed |
| `name` | Its name, unique within the Mailbox (ignoring case) |
| `role` | `inbox`, `archive`, `sent`, `drafts`, `junk` or `trash` for a system label; `null` for others |

- Messages refer to Labels by ID, so renaming a Label changes one object.
- Apps find system labels by `role`, whatever their name or language. A
  system label can't be renamed or deleted.
- `archive` is new in M2. An engine from before it can't read a page that has a
  Label with that role, so its sync stops there, and goes on from the same
  version once the app is updated. So the app is updated before the server adds
  the Label. An engine that knows the role offers no archiving until its Mailbox
  has the Label.
- Each Mailbox made before then gains the Label at a new version, so its Devices
  hear of it as of any change. A person's own Label called Archive, in any case,
  becomes the system label: it keeps its ID and its Messages, and gains the
  `role`. So a Device must take a Label's `role` changing as it takes its name
  changing.
- **Nesting** comes from `/` in the name: `Work/Clients` sits under `Work`,
  whether or not there is a Label called that. There is no parent field.
  Folders from imported providers arrive this way.
- **A name** is tidied before it is kept. Each part between slashes loses the
  spaces around it, a run of spaces or control characters inside one becomes a
  single space, and a part with nothing in it goes: `/Work//Clients /` is
  `Work/Clients`. Letters are composed (NFC). What is left has 1 to 255
  characters. No two Labels of a Mailbox, System labels included, have names that
  differ only in case, as Postgres's `lower` compares them. `crates/protocol` has
  the rule, which the server applies and the app checks first. The server's index has the
  part about case too, and a test keeps the two in step.
- **Deleting a Label** removes it from every Message that carries it, in the
  same transaction, so each of those Messages gets the new version. Those nested
  under it stay.
- **A Message always has a Label.** One that would be left with none goes to the
  Inbox instead ([ADR 0037](../adr/0037-a-message-with-no-label-goes-to-the-inbox.md)).

### Flags

Flags are yes-or-no facts about a Message: `read`, `starred` and `answered`.
Unlike Labels, they say nothing about where a Message shows.

## 7. Bodies and uploads

Bodies are not part of changes. A Message's `raw` field is the content hash
of its raw message (RFC 5322 bytes). A received Message's hash never changes;
a draft gets a new one each time it is saved.

Raw messages are stored per Workspace and encrypted with the Workspace's key,
so every path names a Mailbox. The server answers only for content held in
that Mailbox; it never says whether a hash exists anywhere else.

### Downloading (M1)

```
GET /v1/mailboxes/{mailbox_id}/raw/{hash}
```

The raw message, as `message/rfc822`. The Device parses it with the shared
`mime` crate. The response may be cached for good: the bytes behind a hash
never change.

```
GET /v1/mailboxes/{mailbox_id}/raw/{hash}/parts/{part}
```

One attachment, decoded, with its own `Content-Type`. `part` is the value from
the Message's `attachments` list. Large attachments are fetched this way.

```
GET /v1/mailboxes/{mailbox_id}/raw/{hash}/body
```

The raw message without what its attachments hold, as `message/rfc822`. The headers of each are
there, so the parts keep their numbers and it reads as the whole does. The Device opens a message
with large attachments this way, so opening one doesn't download them, unless its text shows one of
them as a picture. Only the server knows where in the raw message they are. The bytes don't have the hash in the path, so the Device can't check them
against it. A server from before this answers `404 not-found`, and the Device then downloads the
whole.

All three support `Range` requests with the `ETag` in `If-Range`, so a broken download resumes.

### Uploading (M2)

Before a send or a draft save, the Device uploads the raw message it built,
then the Action refers to it only by hash. Action batches stay small, a large
attachment never holds up other Actions, and a retried upload is harmless. Only what
depends on an Action that waits for its upload waits with it: what is done to the same Message, and
the changes to Labels that must keep their order.

```
HEAD /v1/mailboxes/{mailbox_id}/raw/{hash}
```

`200` if the Mailbox already has the complete raw message (skip the upload).
Otherwise `404`, with an `Upload-Offset` header giving how many bytes of an
unfinished upload the server holds. A `404` with no such header is `not-found`:
there is no such Mailbox for this User.

```
PUT /v1/mailboxes/{mailbox_id}/raw/{hash}
Content-Range: bytes 1048576-2097151/5242880
```

Sends the raw message, whole or from `Upload-Offset` onwards. With no
`Content-Range`, the body is all of it, and must have a `Content-Length`. When the last
byte arrives, the server checks the bytes match the hash, and answers `204` if they
do. If they don't, it discards the upload and answers `422` with the
[`hash-mismatch` problem](#10-errors-and-busy-servers). While any are missing, it
answers `202` with `Upload-Offset`, which says where to go on from.

- **The offset is always the truth, and may be less than what was sent.** The server keeps whole
  chunks of 65,536 bytes, as they arrive, so it has them even if the connection then drops. It never
  keeps the chunk with the last byte, so the offset is always less than the total. A part that
  doesn't reach the end of a chunk makes no progress, so the Device never sends less than a chunk
  unless it is the rest of the message.
- **A part that doesn't begin at the offset** changes nothing, whether it begins before or after.
  The answer is `202` with the offset. So several uploads of one message at once can't spoil each
  other.
- **The whole message is taken whatever is held,** with a `Content-Range` from 0 to its end or with
  none. So an app that knows nothing of parts, or begins afresh, is never stuck. What is held is
  dropped once the whole is stored, and stays if the whole is cut off or doesn't match the hash. If
  nothing was held, what came of a whole that is cut off is kept as a part is. Otherwise it isn't.
- **A `204` answers any part** if the Mailbox has the whole message by then, as when another upload
  has just finished it.
- **The total can't change.** A part that isn't the whole, and gives another total, discards what is
  held.
- **An offset can fall,** to 0 even, since the server may lose an unfinished upload at any time or
  drop it to make room. The Device goes by the last answer. If it gets no further, it waits longer
  before each try.
- **The answer can come before the body has been read,** as for a wrong offset or a `413`, and the
  connection then closes. A Device that couldn't read it asks with `HEAD`.
- **An upload that sends nothing for 2 minutes** is ended, and so is one under way as the server
  stops. What came before is kept.
- **Too many at once:** a Mailbox may have only so many unfinished uploads. The one that has waited
  longest is dropped for a new one. If all are in use the answer is `503` with no `Retry-After`,
  and only that upload waits. The answer is the same, to an upload's last part or an Action that
  names its message, if the server has too many large messages in hand for 30 seconds. It takes one
  at a time from each User. The offset stays.
- **Once the last byte has come,** the server finishes even if the Device has gone. So a `HEAD` may
  answer `200` for an upload whose answer never came.

Unfinished uploads are discarded once no byte has come for 24 hours, by a clean-up that runs every
hour. They are the Mailbox's, whichever of its Devices sent them, and are held
[on the server's own disk](../adr/0039-unfinished-uploads-on-the-servers-disk.md).

A raw message may be up to 25 MB (26,214,400 bytes). A larger one, by its
`Content-Range` or its body, is answered `413` with `too-large`.

The answers say nothing of other Mailboxes. A Device that sends a raw message which only
another Mailbox has still sends every byte before it hears more than `Upload-Offset: 0`, and
an Action that names one is rejected as if nobody had it.

A finished upload that no Action has named yet is kept for at least 24 hours
after its last byte arrived or a `HEAD` last answered `200` for it. If it has
gone by the time an Action names it, that Action is rejected with
`raw-not-uploaded`. The engine then uploads it again and queues the same Action
under a new ID, because the server remembers the rejection under the old one.
The raw message that a draft's save replaces is kept for 24 hours from then too, and so is that of
a Message [deleted for good](#deleting-for-good). Each gets the same record that an upload does, in
the transaction that stops naming it.

After that a clean-up job removes it, unless a Message or an unfinished Delivery in the Workspace
names it ([deleted mail](../deleted-mail.md#what-the-server-removes-and-when)). For a few minutes after a
removal that stopped part-way, the server answers `500` for that hash, and the Device tries again.

## 8. Nudges

A Nudge tells an app that something it syncs has changed, so it fetches it
now. A Nudge never carries mail content.

### The live connection

While the app is open, each Device keeps one WebSocket open:

```
GET /v1/live
Authorization: Bearer <access token>
```

The server sends two kinds of message:

```json
{ "type": "mailbox", "mailbox_id": "0193a4f2-7c1e-7b3a-9d2e-5f6a7b8c9d05", "version": 1043 }
```

The Mailbox now has this version. If the Device's own version is lower, it
pulls changes.

```json
{ "type": "me" }
```

The User's Workspaces, Mailboxes or settings changed. The app fetches
[`/v1/me`](#3-what-a-user-can-open) again.

- The server nudges every connected Device of every User who can open the
  Mailbox, including the Device whose Action caused the change. That Device
  already has the version from the Action's result, so it does nothing.
- **Token expiry:** the server closes the socket with code `4001` when its
  access token expires, or at once when its Device is revoked. The app
  refreshes the token and reconnects; a revoked Device's refresh fails with
  `device_revoked`.
- **One socket per Device:** a new socket from a Device closes its older one
  with `1000`.
- **Other closes:** with `1012` the server may have missed a Nudge, and with
  `1001` it is stopping. Either way the app reconnects, as below.
- **Reconnecting:** each time the socket opens, the app fetches `/v1/me` and
  compares each Mailbox's version with its own, so a Nudge missed while
  disconnected doesn't matter. A reconnect that fails backs off as in
  [section 10](#10-errors-and-busy-servers).
- **Keeping it alive:** the server sends a WebSocket ping every 30 seconds. An
  app that hears nothing for 75 seconds reconnects. After the device wakes
  from sleep, the app pings the server, and reconnects if no pong comes
  within 10 seconds: the server may have dropped the socket while the device
  slept, and those 75 seconds count only time awake.
- The app sends nothing on the socket but WebSocket control frames: pongs, a
  ping after waking, and a Close when it disconnects.

### Silent push

When the app isn't connected, the same nudges arrive as silent pushes through
APNs. The payload carries exactly the same JSON under a `posthouse` key, with
no alert and no content:

```json
{
  "aps": { "content-available": 1 },
  "posthouse": { "type": "mailbox", "mailbox_id": "0193a4f2-7c1e-7b3a-9d2e-5f6a7b8c9d05", "version": 1043 }
}
```

The visible new-mail alert is a separate push, outside this spec.

## 9. Actions

**M2.** An Action is something a User does to mail on a Device. It is applied
there at once and sent to the server later.

### The outbox

A Device keeps its copy of the server state apart from its outbox
([ADR 0010](../adr/0010-outbox-replayed-over-server-state.md)):

1. An Action joins the outbox with an ID the Device creates. The ID is also
   its idempotency key.
2. What the app shows is the server state with every Action in the outbox
   applied on top, in order. So the UI changes at once.
3. When new changes arrive, the Device updates its copy of the server state
   and replays the outbox on top of it.
4. An Action leaves the outbox when its result arrives and the Device's
   version has reached the version in that result.
5. A rejected Action is dropped from the outbox, and its effect disappears at
   the next replay. The app says why.

Every Action must therefore be replayable on the Device: applying it to a state
depends only on that state and the Action.

### Sending the outbox

```
POST /v1/mailboxes/{mailbox_id}/actions
```

```json
{
  "history": "5f0c8d1e-3b7a-4c52-9e64-d1a2b3c4d5e6",
  "actions": [
    {
      "id": "0193a4f2-7c1e-7b3a-9d2e-5f6a7b8c9d30",
      "type": "change_labels",
      "message_ids": ["0193a4f2-7c1e-7b3a-9d2e-5f6a7b8c9d10"],
      "add": ["0193a4f2-7c1e-7b3a-9d2e-5f6a7b8c9d21"],
      "remove": []
    },
    {
      "id": "0193a4f2-7c1e-7b3a-9d2e-5f6a7b8c9d31",
      "type": "change_flags",
      "message_ids": ["0193a4f2-7c1e-7b3a-9d2e-5f6a7b8c9d10"],
      "add": ["starred"],
      "remove": []
    },
    {
      "id": "0193a4f2-7c1e-7b3a-9d2e-5f6a7b8c9d32",
      "type": "rename_label",
      "label_id": "0193a4f2-7c1e-7b3a-9d2e-5f6a7b8c9d20",
      "name": "Everything",
      "nested": []
    }
  ],
  "some_results": true
}
```

```json
{
  "results": [
    {
      "id": "0193a4f2-7c1e-7b3a-9d2e-5f6a7b8c9d30",
      "status": "applied",
      "version": 1044
    },
    {
      "id": "0193a4f2-7c1e-7b3a-9d2e-5f6a7b8c9d31",
      "status": "duplicate",
      "original": {
        "id": "0193a4f2-7c1e-7b3a-9d2e-5f6a7b8c9d31",
        "status": "applied",
        "version": 1039
      }
    },
    {
      "id": "0193a4f2-7c1e-7b3a-9d2e-5f6a7b8c9d32",
      "status": "rejected",
      "problem": {
        "type": "https://posthouse.email/problems/system-label",
        "title": "System labels can't be renamed",
        "status": 422
      }
    }
  ]
}
```

- **The batch names the [History](#histories)** the Device believes the server is
  in, the one it last heard of. If the server is in another, it was restored since,
  and Actions taken before these may have been lost. So it applies none of the
  batch, remembers none of it, and answers `410` with the
  [`changes-expired` problem](#10-errors-and-busy-servers), as for changes. The
  Device does a [Resync](#resync), then sends its outbox again in order. A Device
  that has not heard of a History yet sends no Actions, nor does one whose copy of
  the Mailbox isn't of that History, as before its first sync has ended.
- **Order:** the server applies a batch's Actions in order, each in its own
  transaction. A rejected Action doesn't stop the rest: later Actions apply to
  whatever the server's state is then.
- **If the server fails part way,** for a reason of its own, those it applied stay so. When the
  batch has `some_results` set, it answers `200` with their results alone, and the engine keeps
  those and sends the rest in the next batch. If it fails at the first, or the batch doesn't
  set that, it answers `500`. An engine from before `some_results` takes fewer results than
  Actions for a bug, and wouldn't try again by itself.
- **One result per Action,** in the same order:
  - `applied`, with the version it produced, or the Mailbox's current one when
    it changed nothing;
  - `duplicate`: the server had already seen this ID, and `original` is the
    result it gave then;
  - `rejected`, with a [problem](#10-errors-and-busy-servers) saying why.
- **After its Label is made:** the engine sends an Action that names a Label it has
  just made only once it has the result of the `create_label`, so never in the same
  batch. A rejected one doesn't stop the Actions after it, and its result says what
  they should name instead ([Labels made on two Devices](#labels-made-on-two-devices)).
- **Batches** hold up to 100 Actions, in a request of up to 64 KiB. One Action
  names up to 1,000 Messages; one that names more is rejected with `too-large`.
  The engine splits what is larger.
- **One batch at a time per Mailbox,** and beside it one save of a draft. The engine sends each
  Mailbox's outbox in order and waits for a batch's results before sending the next. A `save_draft`
  goes in a batch of its own, after its upload, while the others go on.
  What [depends on one that waits](#uploading-m2) waits with it, and the rest go ahead.
  Mailboxes are sent independently, so one failing doesn't hold up another.
- **If the request fails** (no connection, a timeout, `5xx`), the engine sends
  the same Actions again with the same IDs. The server applies each ID once.
- **Remembering Action IDs:** the server keeps each Action's ID and result for
  90 days, the time a refresh token lasts without use. The engine never sends an
  Action that has waited longer than that. It drops it, and tells the person what
  was dropped. A `save_draft` is never dropped so, since that would lose what was typed:
  the engine sends it as a new Action, under a new ID. If the server had applied the first,
  the draft has its `raw` already, or has been saved since, and then both are kept.
- **A Device that hasn't connected for 90 days** usually has no outbox left to
  drop. Its refresh token has expired, so the server answers `device-revoked`, and
  the engine [deletes the store](#10-errors-and-busy-servers), outbox included. Only
  a store kept through that, such as after a [restore](#after-a-restore), still has
  old Actions to drop and tell of.
- **A `device-revoked` that deletes the store**, for whatever reason the Device was
  revoked, loses the Actions the server hasn't answered, except any it applied
  without the Device hearing so. The engine counts them, and keeps the number
  outside the store, before it deletes the store. Until the next sign-in, the
  sign-in screen says how many may not have reached the server, but not which. If
  they can't be counted, it says that some may not have. If counting or keeping the
  number fails, the store is deleted all the same. Someone who signs out is warned
  before, and isn't told again.

### The Actions

| `type` | Fields | Does |
| --- | --- | --- |
| `change_labels` | `message_ids`, `add`, `remove` (Label IDs), `drafts` | Adds and removes Labels on each Message. `drafts` says which text of a draft it is for ([below](#changing-the-labels-of-a-draft)) |
| `change_flags` | `message_ids`, `add`, `remove` (Flags) | Sets and clears Flags on each Message |
| `delete_forever` | `message_ids`, `drafts` | Removes Messages in Trash for good, leaving deletion markers ([below](#deleting-for-good)) |
| `save_draft` | `message_id`, `base_raw`, `raw` | Creates or updates a draft (see [Drafts](#drafts)) |
| `send` | `message_id`, `raw`, `answers`, `first_tried_in` | Sends a draft (see [Sending](#sending)) |
| `create_label` | `label_id`, `name` | Creates a Label with the ID the Device chose |
| `rename_label` | `label_id`, `name`, `nested` | Renames a Label and those listed, all or none ([below](#renaming-a-label)) |
| `delete_label` | `label_id` | Deletes a Label and removes it from every Message |

A Flag or Label in both `add` and `remove` ends up removed.

A Message that a `change_labels` or a `delete_label` leaves with no Label gains Inbox.
The server decides that when it applies the Action, by what the Message carries then. So
it holds when two Devices each take one off, or one deletes a Label and the other takes
the Message out of Trash. A Message left with only Trash stays there, and goes to the Inbox
when it comes out. A Device shows the same as it replays its outbox.

**Archiving** a Thread is a `change_labels` that removes Inbox and adds Archive,
the System label with the `role` `archive`
([ADR 0025](../adr/0025-archive-is-a-system-label.md)). It names only the
Messages that carry Inbox and aren't in Trash, so a sent reply in the Thread isn't
archived:

```json
{
  "id": "0193a4f2-7c1e-7b3a-9d2e-5f6a7b8c9d35",
  "type": "change_labels",
  "message_ids": ["0193a4f2-7c1e-7b3a-9d2e-5f6a7b8c9d10"],
  "add": ["0193a4f2-7c1e-7b3a-9d2e-5f6a7b8c9d22"],
  "remove": ["0193a4f2-7c1e-7b3a-9d2e-5f6a7b8c9d20"]
}
```

Undoing it is another `change_labels`, the opposite of what the first did to each
Message on the Device. If several touched the same Message, they are undone in the
opposite order. A Message that carried Archive already keeps it, so it needs an
Action of its own.

**Deleting** is a `change_labels` that adds Trash and removes nothing, and taking mail
out of Trash is one that removes only Trash
([ADR 0035](../adr/0035-deleting-adds-trash-and-keeps-the-other-labels.md)). Deleting a
Thread names each of its Messages that isn't in Trash already, sent ones included. A
Message in Trash keeps its other Labels, and a Device shows it in no View but Trash. Removing mail
for good is [another Action](#deleting-for-good).

Snooze and send-later arrive in M5.

**Marking as Junk** is a `change_labels` that adds Junk and removes Inbox, Archive and
every Label a person made that the Message carries
([ADR 0036](../adr/0036-junk-keeps-no-other-label-but-sent.md)). Marking as not Junk removes
Junk and adds Inbox. The app does either to one Message at a time, and to none in Trash. It
puts no Label on a Message in Junk or Trash. If another Device does so before it hears, the
Message has both.

**Junk changes Threads.** A Message that gains Junk moves to a Thread of its own,
which no later Message joins, and one that loses it is threaded as if it had just
arrived, or as it was filed if it is a report of ours that a Delivery failed. When
several gain it in one Action, each gets its own. The server does this when it
applies the `change_labels`, whatever other Labels the Message carries, Trash
included. A Thread left with no Messages is gone. A Message that carries Junk
already stays in its Thread. A Device replaying the Action changes only the
Labels, and gets the new `thread_id` with the changes.

### Changing the Labels of a draft

Two Devices, or two windows of one, can each have a text of their own for one draft. A person who
deletes theirs doesn't mean the other. So for each draft that a `change_labels` names, `drafts`
gives the `raw` of the text that the person saw or wrote:

```json
{
  "id": "0193a4f2-7c1e-7b3a-9d2e-5f6a7b8c9d38",
  "type": "change_labels",
  "message_ids": [
    "0193a4f2-7c1e-7b3a-9d2e-5f6a7b8c9d13",
    "0193a4f2-7c1e-7b3a-9d2e-5f6a7b8c9d10"
  ],
  "add": ["0193a4f2-7c1e-7b3a-9d2e-5f6a7b8c9d24"],
  "remove": [],
  "drafts": {
    "0193a4f2-7c1e-7b3a-9d2e-5f6a7b8c9d13": "60303ae22b998861bce3b28f33eec1be758a213c86c93c076dbe9f558c11c752"
  }
}
```

- **The server passes over a draft that has another `raw`,** as it applies the Action, and changes
  the other Messages. The Action is `applied`, as when a Message is gone. So the other Device's text
  stays where it was, even if it was saved just before the Action came.
- **It passes over one that has been sent too,** whatever its `raw`. That is a Message with a
  Delivery, as for a `save_draft`, or one with Sent and without Drafts, which is what a Device goes by.
  One that has lost its Drafts label in any other way is still that draft, if it has that `raw`.
- **It is left out** for mail that isn't a draft. A `change_labels` from an app that knows nothing
  of it is for whatever text the draft has.
- **The Device keeps it right** until the Action is sent. If a save that the change came after is
  replaced by a later one or gets another `Message-ID`, the change is for the new `raw`. If that
  save is rejected, it is for the save's `base_raw`.
- **A Device replaying it** applies it only over the text it names, so the person sees what the
  server will do.
- **An undo or a redo** is for the text that the first change was for, or what that Device has saved
  in its place since. If the draft has another Device's text by now, it does nothing.
- **After a restore** the same rule holds. If the server went back to an older text of the draft,
  the change does nothing, and the draft is there to be deleted again.

The engine names up to 100 drafts in one Action, to stay within the size of a batch, and splits what
is larger. A Flag is on the Message, whatever its text, so a `change_flags` has no such list.

### Deleting for good

A `delete_forever` removes Messages, and nothing brings them back. A person does it from Trash, and
the app asks first.

```json
{
  "id": "0193a4f2-7c1e-7b3a-9d2e-5f6a7b8c9d39",
  "type": "delete_forever",
  "message_ids": [
    "0193a4f2-7c1e-7b3a-9d2e-5f6a7b8c9d13",
    "0193a4f2-7c1e-7b3a-9d2e-5f6a7b8c9d10"
  ],
  "drafts": {
    "0193a4f2-7c1e-7b3a-9d2e-5f6a7b8c9d13": "60303ae22b998861bce3b28f33eec1be758a213c86c93c076dbe9f558c11c752"
  }
}
```

- **Only what the person saw goes.** The server decides that as it applies the Action, holding the
  Mailbox, and passes over the rest. The Action is `applied` all the same.
  - A Message that isn't in Trash by then stays: another Device has moved it out.
  - For a draft, `drafts` gives the `raw` of the text that the person saw, as [for its
    Labels](#changing-the-labels-of-a-draft). One that has another by now stays, and so does one
    that has been sent. A draft that isn't in `drafts` stays too, whatever it says: this is the one
    difference from `change_labels`, since no app sends this without it.
- **What goes** is the Message, its Labels and Flags, and its Thread if that has no other. Each
  leaves a [deletion marker](#versions), so every Device removes its copy, body included. The stored
  raw message is needed for 24 hours more, as one that a save replaced is. After that the clean-up
  job removes it, if nothing in the Workspace names it.
- **A sent Message** can be deleted, as mail. Its Delivery stays, so the draft it was is never sent
  again, and one that is still on its way is delivered.
- **A save of a draft that has gone** becomes a new draft, as [ever](#drafts). So what is typed in a
  window that is open on it is kept.
- **A Device replaying it** goes by the same rule, over what it shows. The Messages show nowhere
  from then on, and no later Action does anything to them. If the server passes over one, it shows
  again once that has synced.
- **What it waits behind:** a save that comes back with `saved_as` takes with it a `delete_forever`
  that names its text, as it does a change of Labels. A save made after the Action never takes the
  place of one before it, or the Action would name text that the server never had. If the save
  before it is given up, the Action still names that save's text, so the server keeps what it has.
- **A draft that was begun and then emptied** is deleted this way as its window closes. A save that
  hasn't been tried is withdrawn. If the server may have an earlier one, a `change_labels` puts that
  in Trash and a `delete_forever` follows, both naming the text last saved there.
- **After a restore** the deletions that were lost with the rest are undone, and the mail is there
  to be deleted again. One that waits, or has yet to sync, is sent again.

The engine names up to 100 drafts in one Action, as for a change of Labels.

### Renaming a Label

A `rename_label` renames a Label, and those in `nested`, each with the name it is to have. The
Device works them out as the person renames, from what it shows: with `Work/Clients` nested under
`Work`, renaming that to `Jobs` lists `Work/Clients` as `Jobs/Clients`.

```json
{
  "id": "0193a4f2-7c1e-7b3a-9d2e-5f6a7b8c9d37",
  "type": "rename_label",
  "label_id": "0193a4f2-7c1e-7b3a-9d2e-5f6a7b8c9d23",
  "name": "Jobs",
  "nested": [
    { "label_id": "0193a4f2-7c1e-7b3a-9d2e-5f6a7b8c9d24", "name": "Jobs/Clients" }
  ]
}
```

- **The server moves no others.** It never looks for them by name, since the names it has may not be
  the ones the person saw: another Device may have changed some, or an earlier rename may have been
  rejected. A Label that another Device nested there meanwhile stays where it is.
- **All or nothing.** If any of the new names is another Label's or is too long, or any is a
  System label's, the Action is rejected and every one keeps its name. A name that one of them
  gives up is free to another of them, so `Work` can be renamed to `Work/A` as `Work/A` goes
  to `Work/A/A`.
- **One that is gone** is passed over, and the rest are renamed, even if it is the one in
  `label_id`.
- **Too many:** the app refuses a rename whose list wouldn't fit in a request.
- **Rejected on the way:** since each `rename_label` says where its Labels go, wherever they were,
  one that is rejected matters only for a Label that nothing waiting renames again or deletes. The
  app says why if there is any such, and nothing otherwise.

### Conflict rules

- **Labels and Flags merge.** They travel as add and remove operations, never
  whole lists, so changes from two Devices both take effect.
- **Other fields:** the last change the server receives wins (a Label renamed
  on two Devices keeps the name that arrived last).
- **Delete beats edit.** An Action on a Message or Label that no longer exists
  is `applied` and changes nothing, so the app shows no error for mail
  someone else already deleted. Saving a draft is the one exception (see
  [Drafts](#drafts)). When only some of what an Action names is gone, the rest is
  still changed. So a `change_labels` whose Labels to `add` are all gone still takes off
  those to `remove`, and a Message it leaves with none goes to the Inbox.
- **New mail arrives with Inbox,** so its Thread shows in the inbox again,
  whatever happened to the Thread's earlier Messages. If they are archived, it
  shows in both Inbox and Archive. If they are in Trash, they stay there.
- **Drafts:** if two Devices edit one draft, both copies are kept (see
  [Drafts](#drafts)).

### Labels made on two Devices

A `create_label` or `rename_label` whose name another Label has is rejected with
`label-name-taken`. If a person made that Label, the problem gives its ID in `label_id`:

```json
{
  "id": "0193a4f2-7c1e-7b3a-9d2e-5f6a7b8c9d36",
  "status": "rejected",
  "problem": {
    "type": "https://posthouse.email/problems/label-name-taken",
    "title": "Another label has that name",
    "status": 422,
    "label_id": "0193a4f2-7c1e-7b3a-9d2e-5f6a7b8c9d23"
  }
}
```

For a `rename_label`, see [above](#renaming-a-label). For a `create_label`, there are two cases:

- **Another Device got ahead.** The Device puts the Label in `label_id` in the place of its own, in
  the outbox and in any later undo. So mail that was given the one gets the other, and the app says
  so.
- **The person has both,** and each has its own mail. That is so if the Device had the Label in
  `label_id` when the other was made, since it then had another name here, or if anything that
  waits names it, as to take it off mail. It is taken to be so too if anything that waits renames
  or deletes the rejected one, by itself or in a list. Then the Device makes the rejected one under a name to spare, by a new Action in the same place, and sends the rest in turn.
  If nothing waiting renames or deletes it, a `rename_label` at the end of the outbox asks for its
  own name again. So it ends with the name that the person last gave it.
  - The name to spare is the taken one with a number, as in `Work 2`, that no Label has or is
    nested under, and nothing waiting asks for. If another Device has that one too, the next
    number is tried.
  - Other Devices may show the name to spare until the rename arrives. If that is rejected too, the
    Label keeps it, and the app says so.
- **With no `label_id`,** as for a System label, and nothing that renames or deletes the Label, the
  Actions that put it on mail are dropped too, and the app says what each would have done.

Dropping a `create_label` for any other reason, such as its age, drops those after it the same
way. But a `rename_label` of another Label, which only lists this one, stays and renames the rest.

### Drafts

A draft is a Message carrying the Drafts label. Each `save_draft` uploads the
new raw message first, then names it:

```json
{
  "id": "0193a4f2-7c1e-7b3a-9d2e-5f6a7b8c9d33",
  "type": "save_draft",
  "message_id": "0193a4f2-7c1e-7b3a-9d2e-5f6a7b8c9d13",
  "base_raw": "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08",
  "raw": "60303ae22b998861bce3b28f33eec1be758a213c86c93c076dbe9f558c11c752"
}
```

- `base_raw` is the `raw` of the draft this edit started from, or `null` for a
  new draft (the Device chose `message_id`). For a save made while an earlier
  one is on its way, it is the earlier one's `raw`.
- It isn't the draft's `version`, because that also changes when a Flag, a Label
  or the Thread does, and means nothing in another [History](#histories).
- If the draft's `raw` on the server still equals `base_raw`, the save replaces
  it. If it already equals the save's own `raw`, the save is `applied` and
  changes nothing.
- A save the engine has already tried to send is never replaced by a later one,
  since the server may have applied it. One it hasn't tried is, so the outbox holds the
  latest save of each draft, and at most one more on its way.
- **After its save's result:** an Action that names a draft, another save of it included,
  is sent only once the engine has the result of the save before it, so never in the same
  batch. That result may give the draft another ID.
- A new draft is Read from the start. Unless it replies to something, it starts a Thread with
  the draft's own ID, so the Device can show it there before the server has answered. A Device
  must not count on that: the Thread may be another. A new draft that replies to something joins
  its Thread, [as mail that comes does](../receiving-mail.md#threads), so a Device can show it
  there.
- A save changes what the draft says, its `received_at` and its version. It keeps its
  Labels, Flags and Thread. So one deleted while a save was on its way stays in Trash.
- If another Device saved it since, the server keeps both: this save becomes a
  new draft with an ID the server creates, and the result names it:

  ```json
  {
    "id": "0193a4f2-7c1e-7b3a-9d2e-5f6a7b8c9d33",
    "status": "applied",
    "version": 1046,
    "saved_as": "0193a4f2-7c1e-7b3a-9d2e-5f6a7b8c9d14",
    "saved_because": "changed"
  }
  ```

- The same happens if the draft is gone (deleted, or sent from another
  Device): the save becomes a new draft rather than being lost. This is the
  one exception to "delete beats edit". A `base_raw` that isn't `null` for a draft the
  server doesn't know means it is gone, though no deletion marker is left. A Message that no longer
  carries Drafts is no draft, so then the draft is gone too, and a save never changes that Message.
- A raw message is in one Message of a Mailbox. If a save's `raw` is in another already,
  nothing is written, and `saved_as` names that one, which has the text.
- `saved_as` and `saved_because` appear only in these cases. `saved_because` is `changed` if another
  Device saved the draft since, `deleted` if it is gone, which includes a Message that no longer
  carries Drafts, and `sent` if it was sent. It is `sent` whenever the draft has been sent, even if
  the sent Message has since been deleted for good. The server keeps the draft's ID with its
  Delivery for at least 90 days after the send, as long as an outbox can wait.
- On replay, the Device moves to the new ID the later saves that were written from this one, and the
  changes of Labels and [deletions](#deleting-for-good) meant for any of their texts. It moves a
  change of Flags chosen while one of them was the draft's last save, and an undo goes by when what
  it undoes was chosen. Another window's saves, and what was done to them, stay with the old ID. The
  Device gives its next save another `Message-ID`, so that the two drafts are two messages if both
  are sent. The exception is a `send` that waits behind the save, unless `saved_because` is
  `changed`: the Device drops it, keeps the new draft, and tells the person. After `sent`, the
  message has already gone out once. After `deleted`, nobody can tell whether whoever deleted it
  wanted it sent, and a send can't be undone. The new draft would go as a second message, so after
  `sent` [every Device asks](#a-draft-whose-message-went-already) before it sends that. A send goes
  on after `deleted` in two cases: it was first tried before a restore, so it may have gone already,
  or the Device knew that the draft had gone when the person sent it, so they meant to. What it knew
  no longer counts once the server has been restored, which may have lost that the draft was sent.
  The Device must still save the draft under its old ID first. Only the server knows whether it was
  `sent` before it went.

- **After a restore that lost a draft,** the Device saves it again, with the same ID and `base_raw`
  `null`, if it was written or opened there and isn't in Trash. A Resync into another History finds
  that out. A save that waits, or is still to come, changes too if it was written from what the
  restore lost and the Device hadn't heard before then that the draft had gone: its `base_raw`
  becomes `null`, or the server would take that for a deletion. A deletion that the server still
  knows of is `deleted` all the same. If the draft is there with an older text, `base_raw` is the
  `raw` this Device has, so the server keeps both. If another Device had saved the draft over this
  one's text before the restore, that Device brings back what it typed, and this one does nothing.
  It may bring back a draft that another Device had deleted for good, which is better than losing
  one that nobody had.

What the raw message of a draft holds, and what makes the same draft give the same one, is in
[the engine's page](../engine.md#drafts).

#### A draft whose message went already

A save answered with `sent` leaves a draft whose message has gone out once. The server marks that
draft, with `was_sent` in its Message, in the transaction that makes it. So every Device that has the
draft has the mark, however it came by it, and asks the person before sending it.

- **The mark stays with the text.** Later saves, Labels and Trash leave it as it is, whichever Device
  they are from. A draft that the server makes from a marked one, for a save answered with `changed`
  or `deleted`, is marked too. The deletion marker of one deleted for good keeps the mark, for as long
  as there is a marker. If a save's text is in another draft already, `sent` marks that one.
- **Sending it** takes the mark off, since it is no draft any more.
- **The yes comes with a save.** Once the person has agreed that the message goes twice, the Device
  saves the draft with `may_repeat`, though its text may be the same, and puts the `send` behind that.
  The save takes the mark off whatever draft the text ends up in, so no Device asks about it again.
  The yes isn't left to the `send`, since many a `send` never reaches the server: the person may call
  it off, it may be too old, or the save before it may be `deleted`. A save always gets there, as the
  text does. And a refused `send` writes nothing.
- **A yes is for the message that had gone by then.** If the save is answered with `sent`, another has
  gone since, so the new draft is marked all the same.
- **What a Device knows and the server doesn't** is in `was_sent` of the save. After `already-sent`,
  the Device makes a new draft of the text by itself. After a restore, it may save a marked draft that
  the server has lost. The server goes by `was_sent` only for a draft it knows nothing of. Of any
  other it knows better, since somebody may have said yes and the Device may have yet to hear.

```json
{
  "id": "0193a4f2-7c1e-7b3a-9d2e-5f6a7b8c9d38",
  "type": "save_draft",
  "message_id": "0193a4f2-7c1e-7b3a-9d2e-5f6a7b8c9d14",
  "base_raw": "60303ae22b998861bce3b28f33eec1be758a213c86c93c076dbe9f558c11c752",
  "raw": "60303ae22b998861bce3b28f33eec1be758a213c86c93c076dbe9f558c11c752",
  "was_sent": true,
  "may_repeat": true
}
```

- **Both are left out when they are `false`,** as by an app from before this.
- **A Device may have yet to hear of the mark** as the person presses Send. It may be offline, or the
  mark may come to a draft that it has, when `sent` marks one that is there already. So each `send`
  says in `may_repeat` whether the person had agreed. With `false`, a marked draft is refused with
  `repeat-not-agreed`, and stays where it is with its mark. The Device notes the mark, tells the
  person that the message wasn't sent, and asks when they send it again. The problem's `version` is
  the Mailbox's as that was so. A Device that has synced the draft since goes by what it synced:
  somebody may have said yes on another.
- **An app from before this** leaves `may_repeat` out of a `send`, and is never refused for that, since
  it has no way to ask. So it sends such a draft without a question, as it did.
- **With a server from before this,** a Device asks only about the drafts whose `sent` or
  `already-sent` it was told itself. The server passes over the new fields.
- **What isn't marked:**
  - A draft that an app from before this makes by itself, after `already-sent` or a restore, since it
    doesn't say what it knows.
  - One whose record of being sent a restore has lost. The backup has it as any other draft.

### Sending

```json
{
  "id": "0193a4f2-7c1e-7b3a-9d2e-5f6a7b8c9d34",
  "type": "send",
  "message_id": "0193a4f2-7c1e-7b3a-9d2e-5f6a7b8c9d13",
  "raw": "60303ae22b998861bce3b28f33eec1be758a213c86c93c076dbe9f558c11c752",
  "answers": "0193a4f2-7c1e-7b3a-9d2e-5f6a7b8c9d10",
  "first_tried_in": "5f0c8d1e-3b7a-4c52-9e64-d1a2b3c4d5e6",
  "may_repeat": false
}
```

- `message_id` is a saved draft, and `raw` is its `raw`: the complete message
  the engine built. The draft becomes the sent Message: it loses Drafts and
  gains Sent, and is Read. It keeps its ID, its `received_at`, its Thread and its other
  Labels and Flags. In the same transaction the server makes the
  [Delivery](../sending-mail.md#from-a-message-to-a-delivery), to everyone in To, Cc and Bcc.
- **After its save's result:** the engine posts a `send` only once it has the
  result of that draft's last `save_draft`, so never in the same batch. A
  rejected or conflicting save doesn't stop the Actions after it, and only its
  result says which draft the send is for.
- **The server checks the draft** in the transaction that sends it, in this order:
  1. If `message_id` has already been sent, the send is rejected with `already-sent`,
     even if the sent Message has since been deleted for good.
  2. If the draft is gone, no longer carries Drafts, or has a `raw` that isn't the one named, it is
     rejected with `draft-changed`. After this or `already-sent`, the engine saves the `raw` it
     holds as a new draft, so no text is lost, and tells the person.
  3. If the draft is in Trash, it is rejected with `draft-in-trash`, and stays there. The server
     can't tell whether the person chose to send it before or after someone deleted it. A deletion
     can be undone and a send can't, so the app says how to take it out of Trash.
  4. If it is [a draft whose message went already](#a-draft-whose-message-went-already), and
     `may_repeat` is `false`, it is rejected with `repeat-not-agreed`, and stays as it is.
  5. If the server doesn't have the raw message, it is rejected with `raw-not-uploaded`, as a save
     is.
- **Then it checks the message,** and whether it [may be sent](../sending-mail.md#who-may-send).
  If not, the send is rejected for one of the [reasons in section
  10](#10-errors-and-busy-servers), the draft stays as it was, and the app says why. These are
  checked in that transaction too, so a Workspace paused before then doesn't send, nor does a Domain
  that came to be [in review](../domain-checks.md#reviews) before then, and nothing goes
  to an address suppressed before then. If any recipient is
  [suppressed](../sending-mail.md#suppressed-addresses), Bcc included, the message goes to nobody.
  It is refused whole too if it would take the Workspace past its
  [daily limit](../sending-mail.md#the-daily-limit), which sends at the same moment can't pass
  between them.
  Sending that is off for the whole server is no reason to refuse: the Delivery waits.
- **A rejected send writes nothing** but its result, which its ID keeps. Trying again takes a new
  ID.
- `answers` is the Message this one replies to, which gains Answered, or `null`. One that is gone
  is passed over, and the message goes all the same. A Device that opened a reply begun on another
  finds it by the draft's `In-Reply-To`. If it can't tell which of several that is, it says `null`.
- `first_tried_in` is the [History](#histories) the Device was in when it first
  tried this send, and stays the same on every retry, even under a new ID. See
  [below](#a-send-first-tried-before-a-restore).
- **A first try refused with `410 changes-expired` was no try.** The send goes in a batch by itself,
  the server applies nothing of one that names another History, and no other request ever held the
  send. So it can't have been accepted. The Device forgets the try, and the next one is the first.
  This holds only if every request before the refusal was answered, as by a `401` before a refresh.
  If an earlier one got no answer, it may have been accepted, and `first_tried_in` stays. So it does
  if the Device can't tell, as when the app was killed before it could note the refusal.
- The app shows "Waiting to send" until the Action is `applied`. `applied`
  means the server has accepted the message for delivery, not that it has
  been delivered; a later bounce reaches the Mailbox as new mail.
- The Action's ID means a retry over a flaky connection never sends twice. The Delivery keeps the
  draft's ID, so neither does a send of the same draft under another ID or from another Device.
- **The server is updated before the app.** One from before `send` answers the whole batch with
  `bad-request`.

#### A send first tried before a restore

If `first_tried_in` isn't the server's History, a restore may have lost the record of accepting the
send, and the message may have gone. So the server never lets it go out by itself. It makes the sent
Message, and a Delivery that is [uncertain](../sending-mail.md#uncertain-deliveries) from the start,
which an operator settles.

- **It isn't rejected for what the restore may have changed,** since the person would then send the
  message again, and it could arrive twice. So never with `draft-changed`, `draft-in-trash`,
  `repeat-not-agreed`, `sending-not-allowed`, `domain-in-review`, `domain-refused`, `domain-not-ready`,
  `suppressed-address`, `daily-limit` or `too-many-for-any-day`. If an operator has it sent, whether
  the Workspace and the Domain may send is checked again, and who is suppressed isn't. Its recipients
  count towards the day the server accepts it.
- **It is still rejected** with `already-sent` if there is a Delivery of the draft, or of the same
  `raw` in the Mailbox. It is too for what the message itself says, for a From that isn't an Address
  of the Mailbox, and with `raw-not-uploaded`.
- **Which Message it is:** the draft, if it has that `raw`, wherever it is. If the draft is lost,
  the server makes the Message from `raw`, with the draft's ID.
- **Otherwise the result names it,** in `saved_as`. `saved_because` is `changed` if `message_id`
  holds another text, which stays the draft it was. It is `deleted` if the draft was deleted for
  good, or is no draft any more. Unlike a save's, this `saved_as` is a Message that was sent, so the
  Device makes no other draft of its text.

## 10. Errors and busy servers

Every error is a problem document (RFC 9457), as
`application/problem+json`:

```json
{
  "type": "https://posthouse.email/problems/changes-expired",
  "title": "Too far behind to sync changes",
  "status": 410,
  "detail": "This Mailbox keeps changes back to version 812; resync it."
}
```

The engine acts on `type`; `title` and `detail` are for people and logs.

| Status | `type` (after `/problems/`) | Meaning, and what the engine does |
| --- | --- | --- |
| 400 | `bad-request` | The request doesn't match this spec. A bug: report it, don't retry. |
| 401 | `unauthorized` | Access token missing or expired. Refresh, then retry once. |
| 401 | `sign-in-failed` | Wrong sign-in address, password or passkey. Show the sign-in screen. |
| 401 | `sign-in-again` | The server was restored and no longer knows the refresh token (M2). Delete the tokens, keep the store; show the sign-in screen. |
| 401 | `device-revoked` | The Device was revoked or signed out. If the refresh named a `history`, delete the local store and tokens. If it named none, delete the tokens and [keep the store](#after-a-restore). Show the sign-in screen. |
| 404 | `not-found` | No such Mailbox for this User, or no such raw message in it. A Mailbox the User can't open also answers `404`. Fetch `/v1/me`. |
| 410 | `changes-expired` | `since` is older than the oldest kept deletion marker, or it or a batch of Actions belongs to another History. [Resync](#resync). |
| 413 | `too-large` | The upload or request is over the size limit. Show the person. |
| 422 | `hash-mismatch` | The uploaded bytes don't match the hash. Upload again, after a wait. |
| 422 | (Action rejections) | Inside an Action result only. See below. |
| 426 | `upgrade-required` | This app version is no longer supported. Ask the person to update. |
| 429 | `rate-limited` | Too many requests. Wait for `Retry-After`. |
| 503 | `unavailable` | The server is busy or down for maintenance, or can't reach its database. Wait for `Retry-After`, which is 5 seconds for the database. |

**Action rejections** carry a problem with one of these types:
`label-name-taken`, `label-name-invalid` (nothing is left of it once tidied, or it is
too long), `system-label`, `raw-not-uploaded` and `too-large`. A [`send`](#sending) has these
too:

| `type` (after `/problems/`) | The send is rejected because |
| --- | --- |
| `already-sent` | The draft has a Delivery, even if the sent Message was deleted for good. |
| `draft-changed` | The draft is gone, is no draft any more, or has another `raw`. |
| `draft-in-trash` | The draft is in Trash. |
| `repeat-not-agreed` | The draft's message [went already](#a-draft-whose-message-went-already), and the person wasn't asked whether it goes again. `version` is the Mailbox's then. |
| `sending-not-allowed` | The Workspace can't send, for example during the receive-only trial, or its sending is paused. |
| `from-not-allowed` | From isn't exactly one Address that delivers into this Mailbox: one header, with no group in it and nobody without an address. |
| `domain-in-review` | That Address's Domain has an open [Review](../domain-checks.md#reviews), so a person is to look at it. The message can be sent once that is done. |
| `domain-refused` | A person decided that the Domain can't send mail with Posthouse. |
| `domain-not-ready` | That Address's Domain isn't Sending-ready or Receiving. |
| `no-recipients` | Nobody is in To, Cc or Bcc. |
| `bad-recipients` | Somebody there has no address, or one that mail can't be sent to. |
| `too-many-recipients` | There are over 1,000. |
| `suppressed-address` | Our own mail server reported that some of those addresses don't exist ([Suppressed addresses](../sending-mail.md#suppressed-addresses)). `addresses` names them. |
| `daily-limit` | With it, the Workspace would pass its [daily limit](../sending-mail.md#the-daily-limit) of recipients. `retry_at` says when it could go. |
| `too-many-for-any-day` | It is to more people than the Workspace's daily limit allows on any day, so waiting won't help and it needs fewer recipients. |
| `bad-message` | A line among its headers is no header, or there is a `Sender` header or one that begins with `Resent-`. The engine never builds such a message, so this is a bug. |

Neither `title` nor `detail` ever holds an address, or anything a message says. `addresses` alone
does, and only with `suppressed-address`. It has each recipient that is why, once, as the message
has it, for the app to show and never to log:

```json
{
  "type": "https://posthouse.email/problems/suppressed-address",
  "title": "Somebody it is to has an address that doesn't exist",
  "status": 422,
  "detail": "earlier mail to 1 of its recipients was refused since the address doesn't exist, so it was sent to nobody",
  "addresses": ["Ann@example.org"]
}
```

The server keeps it with the Action's result, for [90 days](#sending-the-outbox). An app from before
`addresses` passes over it, and shows the `title`.

`retry_at` comes only with `daily-limit`. It is the earliest moment the message could be sent, in
Unix seconds, if the Workspace sends nothing else first:

```json
{
  "type": "https://posthouse.email/problems/daily-limit",
  "title": "The message would pass the limit on how many people can be sent mail in a day",
  "status": 422,
  "detail": "the message has 20 recipients, and the Workspace has 5 left of its 25 for today (UTC). The earliest it can go is 2026-12-30T00:00:00Z",
  "retry_at": 1798588800
}
```

An app from before `retry_at` drops it as it keeps the refusal, and shows the `title`. So does a
later one that finds a `daily-limit` kept without it. That is why a message that no day has room for
is refused as `too-many-for-any-day` instead. Nothing sends the message again by itself: the person
does, as a new Action.

A later server will have more reasons, so the engine takes one it doesn't know as it does the
others: nothing was sent, and the draft stays as it was.

**Backing off.** On `429` or `503` the engine waits for `Retry-After`. With no
`Retry-After`, and after network errors and other `5xx`, it waits
exponentially longer between tries (from 1 second, doubling, up to 5 minutes),
each wait randomised by up to half its length so Devices don't retry in step.
Opening the live connection is tried more often after no answer, or a `5xx`
with no `Retry-After`: at most 10 seconds apart for the first 10 minutes, then
at most 1 minute, so that mail comes soon after the server is back.
A Nudge or the person pulling to refresh resets the wait. The real rate limits
are server config kept outside this repository, so this spec names the
responses and no numbers.

## 11. Not covered

These are deliberately left out of this spec, and will be added when their
time comes:

- **Search on the server** (M5). Devices search their own copy until then.
- **Snooze and send-later** (M5). They will be Actions that become scheduled
  jobs on the server.
- **Shared Mailboxes:** how they behave once a Workspace has several Users.
  The protocol already syncs a Mailbox to everyone who can open it.
- **Import**, which runs on the server; imported mail reaches Devices as
  ordinary changes.
- **The website:** sign-up, Domains, Addresses, billing and the Device list are
  web pages served by the same binary, not part of this API.
- **The visible new-mail alert** and its notification service extension.
- **Several Users on one Device.** Tokens already belong to a Device, so this
  can be added later without changing the protocol.

## 12. Testing this spec

Every JSON example in this document is also a test fixture in
`crates/protocol`: each is read into the shared types and written back out,
and must come out the same. A change to this spec or to those types that
breaks an example fails the build, so the two can't drift apart.
The test finds the examples in this document itself.

How the server and the engine behave (versions, paging, conflict rules,
replaying the outbox) is tested in those crates, where the behaviour lives.
