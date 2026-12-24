# 0032. What outlasts a deletion, what a restore undoes, and bringing a message back by hand

Accepted, 2026-12-24. It supersedes two consequences of
[ADR 0031](0031-deleted-mail-is-kept-15-days.md), and adds an exception to
[ADR 0002](0002-only-the-server-touches-postgres.md). The rest of both stands.

## What outlasts a deletion

ADR 0031 says a deleted message's addresses last up to about 32 days, in the
backups. That is true of its Message's row, but not of a message sent from
Posthouse. Its Delivery keeps the sender, every recipient, Bcc included, and the
message's hash, in the live database. Deleting the Message leaves it there, and
nothing deletes it but the deletion of its Mailbox or Workspace.

The Delivery must outlast the Message, since its draft's ID stops the same draft
being sent twice, and the sync protocol wants that for at least 90 days. Nothing
needs its addresses for ever. Until a clean-up removes them, the privacy policy
must say that they stay as long as the Mailbox does.

## What a restore undoes

ADR 0031 says restoring the database undoes the deletions people made since the
backup. A plain restore replays the archived change log to its end, so it
repeats those deletions. It undoes only what was deleted after the last archived
change, usually a few minutes. Only a restore to a point in time undoes older
ones, and on the live database it also loses everything else after that point.
People must be told what came back only for the time that was lost.

Hidden objects are still worth keeping for 15 days. They are what a deletion by
mistake is undone from, one message at a time, and what a restore to any point
in the backups needs.

## Bringing a message back by hand

ADR 0002 says only the server reads or writes Postgres. One exception:
`infra/recovery/copy-message.sql` reads one Message from a restored database, and
`infra/recovery/paste-message.sql` writes it to the live one. An operator runs
them with `psql`, and is there while they run.

- **Why not the server:** the database holding the lost row is on a throwaway
  server, where Posthouse must not run, since it would start work on old jobs. A
  command in the server would need the same row handed to it from outside, for
  something done rarely, if ever.
- **What ADR 0002 protects still holds.** The write takes the Mailbox's next
  version under its lock, so every Device fetches it, and the triggers nudge the
  apps. It threads the Message by ingest's rule. Tests run both files against the
  current schema and through the sync API.
- **Its limits:** one named Message in one named Mailbox, into a Mailbox that
  still exists. It adds that Message, and otherwise changes only the Mailbox's
  version and, when it links several Threads, merges them. It is never run by a script on a timer, a job
  or the server, and it is no precedent for other writes by hand.

## Considered options

- **Correct ADR 0031 where it stands.** Accepted records are never rewritten, so
  that what was believed at the time stays readable.
- **Delete a Delivery with its Message.** A Device that had been offline could
  then send the same draft again.
- **Send the recovered message through ingest again.** It would need the message
  decrypted outside the server, and would lose its Labels, flags and date of
  arrival.

## Consequences

- The threading rule is written twice, in `thread` in
  `crates/server/src/ingest.rs` and in `paste-message.sql`. A change to one needs
  the other, and tests of both catch only the cases they name.
- A migration that adds a required column to `messages` can stop a Message copied
  from an older backup. The paste then fails and changes nothing.
- [Deleted mail](../deleted-mail.md) holds the current times, and what can't be
  brought back.
