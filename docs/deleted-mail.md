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

## What the server removes, and when

Deleting a message for good removes its row at once. A job, `raw-clean-up`, removes its object
later, once nothing needs it. The same job removes what a draft's save replaced, and what was
uploaded or arrived and was never named. The hourly clean-up queues it, and it looks at 100 raw
messages at a time.

A raw message is kept:

- while a Message anywhere in the Workspace names it;
- while a Delivery that is waiting, handing over or uncertain names it, even once its Message has
  been deleted;
- for 24 hours after it was stored, a Device was told that the server has it, or a Message stopped
  naming it.

The first two are one rule in the database, the view `needed_raw`, and `missing-raw` [goes by it
too](#finding-a-messages-object). The third is the table `uploads`: a row for each raw message
that is about to be stored or named, or has stopped being named, and when. It covers arriving mail
as well as uploads. Deleting a message for good writes its row in the transaction that deletes it,
and never touches the bucket. The job goes by those rows and never lists the bucket, so it only ever removes
an object whose hash it knows. Once it has looked at one that a Message names, it drops the row,
and deleting that Message writes a new one.

**A needed copy is never lost,** whatever arrives, is saved, sent or uploaded at the same moment.
Whatever is about to name a raw message first writes its row, holding a lock on that one object,
and only then looks whether the object is there. The job holds the same lock alone, from before it
checks until the object has gone. So it either sees the row and keeps the object, or finishes
first, and the object is then stored again. The locks, and the order they are taken in, are
written down in `crates/server/src/storage/clean_up.rs`.

**It can stop anywhere.** It deletes the `uploads` rows before the object, and leaves a row in
`raw_removals` until the object has gone, so a later run finishes the work. The delete it was
making may still land, so for 5 minutes the server refuses to store that same message: Postfix
keeps the mail and tries again, and so does a Device.

It logs how many it removed, and nothing about them.

**An upload that was never finished** isn't in the bucket. The part that came is on the server's own
disk, encrypted under the Workspace's key
([ADR 0039](adr/0039-unfinished-uploads-on-the-servers-disk.md)). The hourly clean-up removes it
once no byte has come for 24 hours. A build from before this clears nothing, so after a rollback to
one it stays until a newer build runs. It is in no backup, and nothing hides it for 15 days.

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

Counted from when a person deletes it, or their Workspace:

| What | Where | How long |
| --- | --- | --- |
| The message itself, with its attachments | In the mail bucket, encrypted, and hidden there once the clean-up job has deleted it | About a day until the job deletes it, then 15 days, and up to a day or two more until Hetzner removes it. Longer while a Delivery that isn't finished needs it, and up to 15 days longer [after a restore](#what-restoring-the-database-undoes) |
| What the database held about it: addresses, subject, snippet, attachment names and the message's hash | The database's backups, encrypted | Up to about 32 days |
| A deleted Workspace's key, itself encrypted under the master key | The database's backups, encrypted | Up to about 32 days |
| For a message sent from Posthouse, its Delivery: the sender, every recipient, Bcc included, and the message's hash | The live database | As long as its Mailbox exists, then in backups for up to about 32 days |
| For each report from our own Postfix that it gave up on a message: each recipient's address, and why (`failed_recipients`) | The live database | As long as its Delivery, so as long as its Mailbox exists, then in backups for up to about 32 days |
| For each report we put in the sender's Inbox: its hash and when it came, with no address (`delivery_reports`) | The live database | The same |
| Each address that such a report said doesn't exist ([`suppressed_addresses`](sending-mail.md#suppressed-addresses)) | The live database | Until an operator clears it, or as long as its Workspace exists, then in backups for up to about 32 days |
| For a send refused since it was to such an address: that address, in the answer to the Device (`action_results`) | The live database | 90 days, or as long as its Mailbox exists if that is less, then in backups for up to about 32 days |
| The deletion marker, which holds only IDs | The database | 30 days, then in backups for up to about 32 more |
| Part of a message whose upload was cut off | The server's disk, encrypted. Once its Workspace is deleted the server can't read it, but whoever has the disk, a backup, the backups' passphrase and the master key still could | Up to 25 hours after its last byte came. After a rollback to a build that keeps none, until a newer build runs again |
| A Device's own copy | That Device | Until it next syncs |

A message deleted for good loses its database row first. Its object goes later,
a day or more later, when the clean-up job finds that nothing needs it, and the
15 days begin then.

**Deliveries outlast their Message.** A sent message's Delivery isn't deleted
with the Message, and today nothing deletes it but the deletion of its Mailbox
or Workspace. Its draft's ID must stay for
[at least 90 days](specs/sync-protocol.md), so the draft is never sent twice,
but nothing yet removes the Delivery, or its addresses, after that. The privacy
policy must say so, or a clean-up must be built first
([ADR 0032](adr/0032-what-outlasts-a-deletion-and-what-a-restore-undoes.md)).

**So does what a report said.** Deleting the message, or the
[report](sending-mail.md#telling-the-sender) itself, leaves `failed_recipients` and
`delivery_reports`. They go only with the Delivery. A Suppressed address stays even then. A report
is a Message of its own too, with the recipients' addresses in it, and Postfix's holds the headers
of the message it is about, and often its text. Deleting that message doesn't delete the report,
which lasts until it is deleted itself.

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
database, and every Delivery that is waiting, handing over or uncertain, and
prints the name of each object that one of them needs and the bucket lacks.
A Delivery needs its object even when its Message has been deleted for good. It
doesn't look for what only an `uploads` row names: that row is written before the
object is stored, and a Device uploads again what isn't there. It changes nothing. The script then takes the delete markers off the
objects named, which makes each one current again, byte for byte.

**The rows always come first, then the objects.** `missing-raw` finds only what
a Message or an unfinished Delivery names. The clean-up job deletes again any
other object that has an `uploads` row over a day old.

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
     It waits for the clean-up job if that is removing the same raw message, and refuses for 5
     minutes after a removal that stopped part-way: run it again then.
  3. Run `missing-raw` on the live server, and bring back what it names. Run it again 5 minutes
     later, in case a delete the server had already sent landed after the first time.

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
it prints nothing once every Message, and every Delivery that isn't finished, has
its object.

- **Stop the old server first,** if it still runs. Its database still holds the
  deletions, and its jobs would carry them out again on the same bucket.
- **The restored server's own jobs are safe.** The `raw-delete` job does nothing
  for a Workspace that exists. A Workspace deleted after the point restored to
  exists again, key included, and the job its deletion queued doesn't. A job that
  was queued by then is for a Workspace that was already gone.
- **Deletions people made after that point are undone too.** Their mail, and any
  Workspace they deleted, come back, and they must delete them again.
- **The clean-up job removes nothing for 15 days** after the restored server first
  starts. The rows it would go by are older than the bucket: they can say that nothing
  needs an object which mail that came after that point does need. For those 15 days a
  restore to a later point can still find that mail. A copy restored beside the live
  server, and started by mistake, removes nothing of the live server's either.
- **Objects the restored database has never heard of stay.** What was uploaded, and what
  arrived, after the point restored to is still in the bucket with no row at all. An object's
  name doesn't say which it was, nor whose, so the job can't tell a draft's old upload
  from mail that a later restore could bring back, and it leaves both. Nothing removes them
  until their Workspace is deleted.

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
