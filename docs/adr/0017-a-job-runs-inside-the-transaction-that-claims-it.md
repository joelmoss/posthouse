# 0017. A job runs inside the transaction that claims it

Accepted, 2026-12-03.

Background jobs wait in a `jobs` table in Postgres. A worker claims a due
job with `SELECT … FOR UPDATE SKIP LOCKED` and runs it inside that same
transaction. The job deletes its own row first, then does its work, and the
transaction commits both together. If the job fails, the whole transaction
rolls back, and the failure is recorded in a second transaction: the
attempt count, the error, and when to try again.

The row lock is the claim. While the transaction is open, no other worker
can take the job. If a worker crashes, Postgres ends its connection, the
lock goes with it, and the job runs again. Nothing needs a lease, a
heartbeat or a sweeper for stuck jobs. A failed job leaves nothing half
done, because its writes roll back with it. Deleting the row before the
work lets a job queue its own next run under the same key, such as a
Domain's next check.

## Considered options

- **Claim, commit, then run.** The worker marks the job as running and
  commits, then does the work in other transactions. Connections aren't
  held while a job waits on the network, but a crashed worker leaves the job
  marked as running. It then needs a lease that expires and a sweeper that
  frees it, and its writes may be half done.
- **A separate queue**, such as Redis or a message broker. It is another
  service to run and back up. A job could also be queued in a transaction
  that later rolls back, or lost when a transaction commits but the queue
  write fails.

## Consequences

- Each running job holds a database connection and a transaction until it
  finishes. Jobs should be short: a slow lookup has a timeout, and long work
  is split into several jobs.
- A job can run more than once: after a crash, or when another worker takes
  it in the moment between its rollback and the recording of the failure.
  Every job must be safe to run twice.
- Queueing a job is an insert, so it commits or rolls back with the
  transaction that queues it.
- Queueing a job whose key belongs to a job that is running waits until
  that job's transaction ends, since its deleted row isn't gone until then.
  A transaction that queues a keyed job does so before it locks any row
  that job locks, such as its Domain, so the two can't deadlock.
- A job that runs for more than 5 minutes counts as failed, so a stuck job
  can't hold its connection and its key, or hold up a shutdown, for good.
  Each statement it runs is held to the same limit, so a statement still
  running when the job is stopped ends within 5 minutes too.
- A job's writes are audited as `job: <kind> <id>`, which it names before
  it runs (ADR 0015).
- The `jobs` table holds only pending and dead jobs. A finished job leaves
  no row behind; what it changed in audited tables is in the audit trail.
