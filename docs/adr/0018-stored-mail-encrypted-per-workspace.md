# 0018. Stored mail is encrypted per Workspace, in chunks, under hidden names

Accepted, 2026-12-04.

Raw messages in object storage are encrypted with a key that belongs to
their Workspace. That key is 256 random bits, made the first time the
Workspace receives mail, and kept in Postgres encrypted under the master key,
the same way DKIM private keys are kept. Each object is sealed with
AES-256-GCM in 64 KiB chunks, using the STREAM construction, behind a
version byte. Each object is stored at
`workspaces/<workspace id>/raw/<name>`, where the name is an HMAC of the raw
message's SHA-256 hash, keyed from the Workspace's key. Deleting a Workspace
deletes its key first, and a Job removes its objects afterwards.

Chunks let a 50 MB message be written and read as a stream, and let a Range
request or a `/parts` request decrypt only the chunks it needs, so memory stays
small whatever the size of the message. Hidden names stop whoever runs the
storage from checking whether a message they already have is stored there.
Deleting the key makes the Workspace's mail unreadable at once, even before
its objects are gone and in any copy of the storage.

## Considered options

- **One AES-GCM block per object.** Simpler, but every download, Range
  request and `/parts` request has to decrypt the whole message in memory.
- **One key for all Workspaces.** Simpler, but a Workspace's mail can then
  only be removed by deleting every object, not by deleting its key.
- **Objects named by the plain content hash.** Simpler, but the names would
  show which known messages are stored.

## Consequences

- Changing the format means re-encrypting every stored object. The version
  byte lets old and new formats be read side by side while that happens.
- Losing the master key loses all stored mail. It lives in Secret Manager
  (ADR 0005), with its version stored next to each wrapped key, so it can be
  rotated.
- The server can only find an object through its Workspace's key, so the
  sync API answers only for content held in the Mailbox named, as the sync
  protocol already says.
- An object written before its transaction fails to commit is left behind.
  A retry reuses it, because its name is the same. Clean-up of objects no
  Message names comes with deleting Messages, in M2.
