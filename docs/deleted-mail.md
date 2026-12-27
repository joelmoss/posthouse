# Deleted mail: how long it lasts, and bringing it back

When the server deletes a stored message, the mail bucket hides it for 15 days
before removing it for good. So a deletion made by a bug or by mistake can be
undone, and a database restored to an earlier point can still find the messages
it names.

It doesn't guard against a stolen key. Whoever holds the bucket's key can erase
the hidden messages too.

The bucket's settings are made and checked by `bin/mail-bucket` in the private
`posthouse-ops` repository, whose runbook has the exact commands. The local
stack's bucket has no such settings: there, a deleted object goes at once.

Each save of a draft is a message of its own, and leaves the one before it with no Message to
name it. The clean-up job that removes those, and uploads that nothing named, is POST-77's,
and isn't built yet, so for now they stay. `uploads` is what it will go by: a row for each
raw message a Device uploaded, or was told the server has, or that a save has replaced, and when.
An upload's row is written before its object is stored. So an uploaded object is there without one
only after the database has been restored: what was uploaded since the backup has lost its row. The
job is to remove those too. Mail that arrives has no row either, so the job must not take an object
for rubbish only because it has none.
The object is needed
for 24 hours after that, and for as long as a Message in the Workspace, or a Delivery that is
waiting, handing over or uncertain, names it. The job deletes the row before the object, so a
Device that asks meanwhile is told to upload it again.

## How the bucket hides and removes

- **Versioning** is on. Deleting an object puts a delete marker on top of it.
  The object then reads as not there, but its bytes stay as a hidden version.
- **Hidden versions are removed 15 days after the deletion**
  (`NoncurrentVersionExpiration`, with `NoncurrentDays` at 15). The days count
  from when the version was hidden, not from when the message arrived.
- **The delete marker goes after it** (`ExpiredObjectDeleteMarker`). The rule
  acts once the marker is the only thing left of the object, so on a later pass
  than the one that removed the version.

They are two rules, as in Hetzner's own examples, and both cover the whole
bucket. Neither touches an object that hasn't been deleted. If a bucket had two
rules for hidden versions, the shorter time would win, so the script refuses a
bucket whose other rules would remove mail sooner.

What Hetzner's documentation says, read on 24 December 2026:

- [Lifecycle rules](https://docs.hetzner.com/storage/object-storage/howto-protect-objects/manage-lifecycle)
  and [how they act on a bucket with versioning](https://docs.hetzner.com/storage/object-storage/faq/buckets-objects#what-are-lifecycle-policies-and-how-do-i-use-them).
  They apply to objects already in the bucket as well as new ones. It gives no
  time of day for the removal, so allow a day or two more than 15.
- [Supported actions](https://docs.hetzner.com/storage/object-storage/supported-actions):
  `NoncurrentDays` is the only option for hidden versions. Keeping a number of
  versions isn't supported.
- [Versioning](https://docs.hetzner.com/storage/object-storage/howto-protect-objects/protect-versioning),
  and [a change takes up to 15 minutes to apply everywhere](https://docs.hetzner.com/storage/object-storage/faq/buckets-objects#why-should-i-wait-a-moment-before-uploading-objects-after-making-changes-to-a-bucket-configuration).
  Until then a deletion may still be final.

## How long deleted mail can last

Counted from when the server deletes it:

| What | Where | How long |
| --- | --- | --- |
| The message itself, with its attachments | Hidden in the mail bucket, encrypted | 15 days, and up to a day or two more until Hetzner removes it |
| What the database held about it: addresses, subject, snippet, attachment names and the message's hash | The database's backups, encrypted | Up to about 32 days |
| A deleted Workspace's key, itself encrypted under the master key | The database's backups, encrypted | Up to about 32 days |
| For a message sent from Posthouse, its Delivery: the sender, every recipient, Bcc included, and the message's hash | The live database | As long as its Mailbox exists, then in backups for up to about 32 days |
| For each report from our own Postfix that it gave up on a message: each recipient's address, and why (`failed_recipients`) | The live database | As long as its Delivery, so as long as its Mailbox exists, then in backups for up to about 32 days |
| For each report we put in the sender's Inbox: its hash and when it came, with no address (`delivery_reports`) | The live database | The same |
| The deletion marker, which holds only IDs | The database | 30 days, then in backups for up to about 32 more |
| A Device's own copy | That Device | Until it next syncs |

A message deleted for good loses its database row first. Its object goes later,
when the clean-up job finds that nothing needs it, and the 15 days begin then.

**Deliveries outlast their Message.** A sent message's Delivery isn't deleted
with the Message, and today nothing deletes it but the deletion of its Mailbox
or Workspace. Its draft's ID must stay for
[at least 90 days](specs/sync-protocol.md), so the draft is never sent twice,
but nothing yet removes the Delivery, or its addresses, after that. The privacy
policy must say so, or a clean-up must be built first
([ADR 0032](adr/0032-what-outlasts-a-deletion-and-what-a-restore-undoes.md)).

**So does what a report said.** Deleting the message, or the
[report](sending-mail.md#telling-the-sender) itself, leaves both of the rows above.
They go only with the Delivery. A report is a Message of its own too, with the
recipients' addresses in it, and Postfix's holds the headers of the message it is
about, and often its text. Deleting that message doesn't delete the report, which
lasts until it is deleted itself.

**Why 32 days.** pgBackRest keeps 14 days of nightly backups. The last one
holding a deleted row can be a day old when the next is taken, and goes only
once a newer one is 14 days old, at that night's run. The backup bucket has
versioning too, so what pgBackRest deletes is hidden for 15 more days. That is
31 days, and a day for Hetzner to remove it. Postgres can also carry a deleted
row's bytes in its files until it next vacuums the table, which adds to this on
a quiet database.

**A deleted Workspace.** The server can't read its mail once its key is
deleted. Until the hidden objects go, though, someone with the bucket, a
backup, the backups' passphrase and the master key still could. So its mail is
beyond everyone's reach only after the 15 days, not at once
([ADR 0031](adr/0031-deleted-mail-is-kept-15-days.md)).

The [off-site backups](build-plan.md#off-site-backups) will add a time of their
own, which must be added here when they are built.

## Finding a message's object

An object's name shows neither its message nor its hash, and it is encrypted
with a key made from both the Workspace's key and the message's hash
([ADR 0018](adr/0018-stored-mail-encrypted-per-workspace.md)). So both the
Message's row and the Workspace's key are needed, first to find the object and
then to read it. Both can come from a backup.

`posthouse-server missing-raw` does the finding. It reads every Message in the
database and prints the name of each object that one needs and the bucket
lacks. It changes nothing. The script then takes the delete markers off the
objects named, which makes each one current again, byte for byte.

**The rows always come first, then the objects.** `missing-raw` finds only what
a row names, and the server's clean-up may delete again any object that no row
names.

## Bringing one message back

- **Its row is still there,** and only the object went, by a bug: run
  `missing-raw` and bring back what it names.
- **It was deleted for good,** so its row is gone:
  1. Restore a backup from before the deletion to a throwaway server.
  2. Copy the Message's row from it to the live database, with
     `infra/recovery/copy-message.sql` and `infra/recovery/paste-message.sql`.
     The copy needs both the Mailbox's ID and the Message's, since two Mailboxes
     can hold the same Message ID
     ([ADR 0012](adr/0012-mailbox-scoped-keys.md)). It comes back as a new
     Message with a new ID, since the old ID's deletion marker tells Devices to
     remove it. It keeps the Labels that still exist, apart from Trash, or goes
     to the Inbox if it has none. It is threaded as arriving mail is, so it
     joins any reply that came while it was gone. Junk stays in a Thread of its
     own.
  3. Run `missing-raw` on the live server, and bring back what it names.

  The Mailbox and its Workspace must still exist.

The SQL writes to the live database by hand, which
[ADR 0032](adr/0032-what-outlasts-a-deletion-and-what-a-restore-undoes.md)
allows for this alone.

## What restoring the database undoes

**A plain restore undoes almost no deletions.** It starts from a nightly backup,
then replays the archived change log to its end, and the deletions made since
that backup are in the change log. Only what was deleted after the last archived
change comes back, which is usually the last few minutes before the server was
lost. Everything else that happened in those minutes is lost too.

**Undoing older deletions takes a restore to a point in time,** before they were
made. On the live database, that loses everything after that point, for every
Workspace: mail that arrived, mail sent and the record that it was sent, Labels
and flags, sign-ups and settings. The lost mail's objects stay in the bucket, but
without its rows nobody can find or read them. So it is for a disaster that is
worse than that loss. For anything less, restore to a throwaway server, and bring
back the messages one at a time, as above.

After either, the database's rows can name objects deleted after the point it
was restored to. Run `missing-raw`, bring back what it names, and run it again:
it prints nothing once every Message has its object.

- **Stop the old server first,** if it still runs. Its database still holds the
  deletions, and its jobs would carry them out again on the same bucket.
- **The restored server's own jobs are safe.** The `raw-delete` job does nothing
  for a Workspace that exists. A Workspace deleted after the point restored to
  exists again, key included, and the job its deletion queued doesn't. A job that
  was queued by then is for a Workspace that was already gone.
- **Deletions people made after that point are undone too.** Their mail, and any
  Workspace they deleted, come back, and they must delete them again.

## What can't be brought back

- A message whose object was deleted more than 15 days ago, or before versioning
  was turned on.
- A message whose row the database's backups and change log don't hold. Its
  object may still be hidden in the bucket, or even still be current, but
  without the message's hash nobody can find it or read it. This covers mail
  that arrived after the last archived change before a server was lost.
- A message deleted before the oldest backup, about 14 days, even if its object
  is still hidden.
- One message of a deleted Workspace or Mailbox. Its key and rows are in the
  backups, but the steps above don't rebuild a Workspace. Only restoring the
  whole database to before the deletion brings it back, and the `raw-delete` job
  would delete the objects again if they came back without it.
- Anything erased with the bucket's own key, by version.
