# Reading the job queue

The job queue holds the work the server does in the background, such as
checking a Domain's records (build plan, step 6). Until the admin pages
arrive in M2, it is read with SQL on the server. The table is made in
`migrations/0005_jobs.sql`, and the code is in `crates/server/src/jobs.rs`.

## How it works

Four workers in the server look for due jobs every second. A worker claims
a job with `FOR UPDATE SKIP LOCKED` and runs it inside that same
transaction ([ADR 0017](adr/0017-a-job-runs-inside-the-transaction-that-claims-it.md)).
The job deletes its own row first, so a finished job leaves no row behind.
Its writes to audited tables are recorded under the actor
`job: <kind> <id>`.

A job that fails rolls back all its writes. Its attempt and error are then
recorded, and it runs again after 1 minute, then 2, 4, 8, 16 and 32 minutes,
then 1 hour. After 8 failed attempts it is dead: it never runs again, it is
logged as an error, and the hourly clean-up deletes it 30 days later.

A job that runs for more than 5 minutes counts as failed, as does one that
panics, or one that carries on after a database error aborted its
transaction.

On shutdown, each worker finishes the job it is running and stops.

## The kinds of job

| Kind | What | Key |
| --- | --- | --- |
| `dbl-lookup` | Retries a blocklist lookup that failed at sign-up ([the domain checks](domain-checks.md)), and raises `dbl_unknown` once it is dead. | `dbl-lookup:<domain id>` |
| `rdap-age` | Looks up a Domain's age, and raises `age_unknown` once it is dead. | `rdap-age:<domain id>` |
| `domain-check` | Checks a Domain's records ([the records page and its Checks](domain-checks.md#the-records-page-and-its-checks)), and queues its own next run: hourly for 7 days after the Domain was added or changed stage, then daily. It stops for a Domain another Workspace has verified, or the blocklist lists. Once dead, it queues a fresh one a day later. | `domain-check:<domain id>` |
| `dkim-publish` | Makes a Domain's two DKIM keys if it has none, publishes them, stores them encrypted, and brings its `domain-check` forward to now ([DKIM keys](domain-checks.md#dkim-keys)). Queued when the Domain becomes Verified, and by the hourly clean-up for one left without keys. A failed try rolls back, and the next makes new keys. For a Domain gone, it removes both records. Once dead, it queues a fresh one a day later. | `dkim-publish:<domain id>` |
| `deliver` | Hands a Delivery to the outbound Postfix, once ([sending mail](sending-mail.md#handing-it-to-postfix)). While it is held, or can't go for a reason that may pass, the job finishes and queues its own next run, so only a permanent refusal or a fault of ours uses up a try. Once dead, a Delivery still waiting becomes failed, and one being handed over uncertain. The hourly clean-up queues one for any Delivery left without. | `deliver:<delivery id>` |
| `dkim-unpublish` | Removes a deleted DKIM key's published record. Queued by a trigger on `dkim_keys`, so a Domain deleted by hand is caught too. Once dead, it queues a fresh one a day later. | `dkim-unpublish:<record name>` |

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

## Fixing by hand

The jobs table isn't audited, so changing it needs no actor. To give a
dead job another go, after fixing what made it fail:

```sql
UPDATE jobs SET dead_at = NULL, attempts = 0, run_at = now()
WHERE id = '<job id>';
```

If a pending job with the same key exists already, the update is refused:
that job will do the same work.

## Queries

### What is waiting, by kind

```sql
SELECT kind, count(*) AS waiting, min(run_at) AS next_due
FROM jobs
WHERE dead_at IS NULL
GROUP BY kind
ORDER BY kind;
```

### Jobs that are overdue

A job overdue by more than a few seconds means the workers are busy,
stuck, or not running.

```sql
SELECT id, kind, run_at, now() - run_at AS overdue
FROM jobs
WHERE dead_at IS NULL AND run_at < now() - interval '1 minute'
ORDER BY run_at
LIMIT 50;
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

### Jobs that are failing

```sql
SELECT id, kind, key, attempts, last_error, run_at
FROM jobs
WHERE dead_at IS NULL AND attempts > 0
ORDER BY attempts DESC, run_at;
```

### Dead jobs

```sql
SELECT id, kind, key, payload, attempts, last_error, dead_at
FROM jobs
WHERE dead_at IS NOT NULL
ORDER BY dead_at DESC;
```

### What one job changed

```sql
SELECT at, table_name, row_id, action, before, after
FROM audit_entries
WHERE actor = 'job: <kind> <job id>'
ORDER BY at;
```
