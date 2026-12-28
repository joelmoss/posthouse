# 0039. Unfinished uploads are held on the server's own disk, encrypted, and may be lost

Accepted, 2026-12-28.

An upload that is cut off goes on from the bytes the server has
([sync protocol, section 7](../specs/sync-protocol.md#uploading-m2)), so the server must hold part
of a message for up to a day. It holds them in files in a folder of its own on its disk,
`/var/cache/posthouse` in production. Until now no mail was on that disk but in Postfix's queues and
the database.

Each file is one Mailbox's upload of one message. It is encrypted as stored mail is
([ADR 0018](0018-stored-mail-encrypted-per-workspace.md)): in chunks of 64 KiB, under a key made
from the Workspace's key, the Mailbox and the message's hash. Its name shows the Workspace and
the Mailbox, and hides the hash. Once a Workspace is deleted, the server can't read its unfinished
uploads either, though its key is in the database's backups for a while yet
([deleted mail](../deleted-mail.md#how-long-deleted-mail-can-last)). Each chunk has a random nonce,
because until the last byte comes nobody knows that the bytes are the ones the hash names, and two
uploads may bring different ones for the same place.

Only whole chunks are kept, as they arrive. A chunk is added only if it follows what is there, with
the file locked for that moment alone. So nothing waits for a connection that has stalled, two
uploads of one message can't spoil each other, and the server can be killed at any time. The chunk
with the last byte is never written: the whole message is then checked and stored in the bucket, in
the same way as one that came in one piece.

A whole message is taken even if part of it is held, for an app that knows nothing of parts. It goes
in a file of its own, under a random name and key, which nobody can go on with and which counts
towards the same limits.

Only in the last step is a whole message in memory, twice: as it is, and encrypted. So at most 3
messages over 1 MiB are there at once, and 32 smaller ones. Others wait up to 30 seconds for a turn,
and are then answered `503`. An Action that names a message takes a turn to read it too. A User has
one turn at a time, and one place among those who wait, so nobody can fill the queue. A turn lasts
as long as its work. So once the last byte has come the message is stored, even if the Device has
gone, and a server that is stopping waits for that.

With 8 messages of 25 MB sent at once and then named, before a User had only one turn, memory went
from 35 MB to a peak of 208 MB. It was 114 MB with one at a time, and 359 MB with no limit, which
more messages would raise.

The folder isn't backed up or flushed to the disk. Losing a file loses no mail, since the Device has
the message until the server says that it is stored.

## Considered options

- **The bucket,** in parts or as objects of their own. It would outlive the server's disk, and work
  with several servers. But every chunk would be a request to another machine, objects can't be
  added to, and the bucket hides what is deleted for 15 days, so each cut upload would be kept that
  long. S3's own multipart uploads need parts of at least 5 MB, which a slow connection may never
  manage.
- **Postgres.** It would write each byte twice, and put up to 25 MB of every cut upload in the
  backups for a month.
- **Memory.** A deploy would lose it, and 25 MB for each slow upload is more than the server has.

## Consequences

- With a second server, a Device must reach the same one again, or start from the beginning. Nothing
  breaks if it doesn't.
- One Mailbox may have 8 unfinished uploads and the server 100, so 2.5 GB at the most. To make room,
  the one that has waited longest goes, unless a byte came for it in the last 2 minutes. If all are
  that new, a Workspace that holds the most of the server's 100 gives up its longest waiting one, to
  one that holds none or would still hold no more than it. So nobody can keep every place. Otherwise
  the upload is answered `503`. One that fits in a single chunk needs no file, so a plain
  draft never meets this, nor a full disk.
- The server needs the folder to start, so `bin/provision` must run before the first `bin/deploy`
  that has this. `bin/deploy` stops at once if it hasn't. The operator's commands don't need it.
- Files are removed once they are finished or no byte has come for 24 hours. The hourly clean-up
  does that, so one can last 25 hours. After a rollback to a build from before this, they stay until
  a newer build runs.
