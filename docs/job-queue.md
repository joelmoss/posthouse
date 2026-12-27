# Reading the job queue

The job queue holds the work the server does in the background, such as
checking a Domain's records (build plan, step 6). It is read on the admin
pages. The table is made in `migrations/0005_jobs.sql`, and the code is in
`crates/server/src/jobs.rs`.

## The admin page

Open `https://<the server's tailnet name>:8443/jobs`, as for
[the audit trail](audit-trail.md#the-admin-page). It lists the jobs that are:

- **Dead:** failed too often, and never run again by themselves.
- **Failing:** failed at least once, and due to be tried again.
- **Waiting:** not failed yet. One more than a minute late is marked
  "Overdue", which means the workers are busy, stuck or not running.

Each job has a page with its payload and last error. A job being run right now
is still listed as waiting or failing.

To give a dead job another go, unless it is
[a `deliver` job](#a-dead-deliver-job), first fix what made it fail, then give a
reason on its page and press "Run again". It is due at once, with all its tries
again. The audit trail records who did it and why.

Four kinds queue a fresh job with the same key as they die, due a day later:
`domain-check`, `dkim-publish`, `dkim-unpublish` and `raw-delete`. While a job
with the same key is waiting, "Run again" makes that one due now, instead of
the dead one, since two pending jobs can't have the same key. The page says so
first, and links to it. Only its time changes: any failed tries it has still
count. The audit trail names the waiting job, with its old and new time. The
dead job stays as it was, since it is the only record of why it failed.

Nothing is changed, and the page says so, when the job with the same key:

- is due already;
- is still running after 5 seconds, or finishes or is queued in that time. Look
  at the page again in a few minutes.

If two people press the button at once, the first changes one job, once. The
second is told that someone else is running it again, and changes nothing.

A key, payload and last error are shown only for the kinds of job listed in
`crates/server/src/admin/jobs.rs`, which never read mail. For any other kind
the page says they aren't shown, since an error can quote what the job was
reading, such as a mail server's answer that names a recipient. Add a new kind
to that list only once its key, payload and every error it can give, a panic
included, are known to hold no subject, content or recipient of a message.

`deliver` is not on the list. Its key and payload hold only a Delivery's random
ID, which its page shows, and the errors it returns only codes and IDs. But it
runs the mail parser over the raw message, to take its `Bcc` out, and a panic
there could quote a header.

`report-failure` isn't either. Its key and payload hold only the same ID, but it
reads the message's subject and recipients, and a database error could quote them.

### A dead `deliver` job

A dead `deliver` job can't be run again. Its page has no "Run again", and the
server refuses the request, changes nothing and writes no audit entry. As the
job died, its Delivery was settled as failed or uncertain, and the job does
nothing for one in either state.

The page names the Delivery by its ID and handover, as `list-uncertain` and
Postfix's log do. One that was never handed over has only its ID. The page says
what state the Delivery is in now, and what to do:

| The Delivery is | What to do |
| --- | --- |
| Uncertain | Postfix may or may not have the message. Check Postfix's log before you resend it, or the message could be sent twice. The steps are in [sending mail](sending-mail.md#uncertain-deliveries). |
| Failed, and never handed over | It was not sent, and won't be tried again. The message has to be sent afresh. |
| Failed, after a handover | It won't be tried again, but Postfix may have the message: it may have been closed as not sent with no log to check, or its answer came too late. Look for the Delivery's ID, with any handover number, in Postfix's log and the server's errors before you send the message afresh, or it could be sent twice. |
| Handed over | Nothing. Postfix has the message. |
| Waiting | Nothing. The job's death couldn't settle it, or it has been resent since. The page links to its new job. If there is none yet, the hourly clean-up queues one. |
| Being handed over | Wait for its new job, as above. That job sends nothing: it makes the Delivery uncertain, unless Postfix's answer comes first. Then settle it. |
| Gone | Nothing. It was deleted with its Mailbox. |

The kinds that can't be run again are listed in `crates/server/src/jobs.rs`.

## How it works

Four workers in the server look for due jobs every second. A worker claims
a job with `FOR UPDATE SKIP LOCKED` and runs it inside that same
transaction ([ADR 0017](adr/0017-a-job-runs-inside-the-transaction-that-claims-it.md)).
The job deletes its own row first, so a finished job leaves no row behind.
Its writes to audited tables are recorded under the actor
`job: <kind> <id>`.

A job that fails rolls back all its writes, but for those that `deliver`,
`report-failure` and `raw-clean-up` [make elsewhere](#writes-outside-the-jobs-transaction). Its attempt and error are then
recorded, and it runs again after 1 minute, then 2, 4, 8, 16 and 32 minutes,
then 1 hour. After 8 failed attempts it is dead: it never runs again, it is
logged as an error, and the hourly clean-up deletes it 30 days later.

A job that runs for more than 5 minutes counts as failed, as does one that
panics, or one that carries on after a database error aborted its
transaction.

On shutdown, each worker finishes the job it is running and stops.

### Writes outside the job's transaction

Three kinds write in transactions of their own, which stay when the job then fails:

- **`deliver`** records its Delivery's state, so that a crash can't hide that
  Postfix may have the message
  ([sending mail](sending-mail.md#handing-it-to-postfix)).
- **`report-failure`** files its report. Every write to a Mailbox is a transaction
  of its own, which takes the Mailbox's next version, and the same code files
  Postfix's reports, which have no job. The report and its row in
  `delivery_reports` are written together, so if the job fails after that, its next
  run finds the row and files nothing. If it fails before, neither is there, and the
  next run files it.
- **`raw-clean-up`** records each removal before it deletes the object, so that a run
  that stops part-way is finished by a later one.

## The kinds of job

| Kind | What | Key |
| --- | --- | --- |
| `dbl-lookup` | Retries a blocklist lookup that failed at sign-up ([the domain checks](domain-checks.md)), and raises `dbl_unknown` once it is dead. | `dbl-lookup:<domain id>` |
| `rdap-age` | Looks up a Domain's age, and raises `age_unknown` once it is dead. | `rdap-age:<domain id>` |
| `domain-check` | Checks a Domain's records ([the records page and its Checks](domain-checks.md#the-records-page-and-its-checks)), and queues its own next run: hourly for 7 days after the Domain was added or changed stage, then daily. It stops for a Domain another Workspace has verified, or the blocklist lists. Once dead, it queues a fresh one a day later. | `domain-check:<domain id>` |
| `dkim-publish` | Makes a Domain's two DKIM keys if it has none, publishes them, stores them encrypted, and brings its `domain-check` forward to now ([DKIM keys](domain-checks.md#dkim-keys)). Queued when the Domain becomes Verified, and by the hourly clean-up for one left without keys. A failed try rolls back, and the next makes new keys. For a Domain gone, it removes both records. Once dead, it queues a fresh one a day later. | `dkim-publish:<domain id>` |
| `deliver` | Hands a Delivery to the outbound Postfix, once ([sending mail](sending-mail.md#handing-it-to-postfix)). While it is held, or can't go for a reason that may pass, the job finishes and queues its own next run, so only a permanent refusal or a fault of ours uses up a try. Once dead, a Delivery still waiting becomes failed, and one being handed over uncertain. The hourly clean-up queues one for any Delivery left without. | `deliver:<delivery id>` |
| `report-failure` | Tells the sender that a Delivery failed before Postfix had it, once ([sending mail](sending-mail.md#telling-the-sender)). Queued as the Delivery fails, in the same transaction. | `report-failure:<delivery id>` |
| `dkim-unpublish` | Removes a deleted DKIM key's published record. Queued by a trigger on `dkim_keys`, so a Domain deleted by hand is caught too. Once dead, it queues a fresh one a day later. | `dkim-unpublish:<record name>` |
| `raw-delete` | Removes a deleted Workspace's raw messages from object storage, a batch at a time, and queues its own next run while any are left. Queued by a trigger on `workspaces`, so one deleted by hand is caught too. It removes nothing for a Workspace that still exists. Once dead, it queues a fresh one a day later. | `raw-delete:<workspace id>` |
| `raw-clean-up` | Removes the stored raw messages that nothing needs, 100 at a time, and queues its own next run while there are more ([deleted mail](deleted-mail.md#what-the-server-removes-and-when)). Queued by the hourly clean-up when there are any to look at, so one that dies is followed by another. It does nothing for 15 days after a restore. | `raw-clean-up` |

A kind can do something when one of its jobs dies, in the same transaction
that marks it dead, acting as the job. If that fails, it is logged as an
error, and the job dies without it.

## What a row holds

`jobs` has one row per pending or dead job:

| Column | What |
| --- | --- |
| `kind` | What to do, such as `rdap-age`. |
| `payload` | What the job needs to know, as JSON, such as the Domain's ID. |
| `key` | Optional. While a job with a key is pending, queueing another with the same key does nothing, such as a second `rdap-age:<domain id>`. |
| `run_at` | When it is next due. |
| `attempts`, `last_error` | Failed tries so far, and the last one's error. |
| `dead_at` | When it failed for the last time. Empty while it is pending. |
| `created_at` | When it was queued. |

A job being run right now still has its row, locked by the worker running
it, until that worker's transaction commits.

The jobs table isn't audited, so changing it by hand needs no actor.

## Queries

For questions the admin page doesn't answer.

### What is waiting, by kind

```sql
SELECT kind, count(*) AS waiting, min(run_at) AS next_due
FROM jobs
WHERE dead_at IS NULL
GROUP BY kind
ORDER BY kind;
```

### Jobs running right now

The pending jobs a worker holds. The query locks every other pending job
while it runs, so run it in a transaction and roll it back straight away:

```sql
BEGIN;
SELECT id, kind, attempts
FROM jobs
WHERE dead_at IS NULL
  AND id NOT IN (SELECT id FROM jobs WHERE dead_at IS NULL FOR UPDATE SKIP LOCKED);
ROLLBACK;
```

### What one job changed

```sql
SELECT at, table_name, row_id, action, before, after
FROM audit_entries
WHERE actor = 'job: <kind> <job id>'
ORDER BY at;
```
