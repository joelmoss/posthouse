# 0015. Audit by trigger, with an actor on every write

Accepted, 2026-12-03.

The audit trail is written by Postgres triggers on each audited table, not by
the application. Every transaction that writes to an audited table first
names who is acting, with `SET LOCAL posthouse.actor`. The trigger refuses
the write if no actor is set. That applies to requests, jobs, the clean-up,
migrations that change rows, and fixes made by hand in `psql`. Events that
are not row changes, such as a sign-in or a failed one, are written by the
code.

A trigger can't be forgotten. Every write to an audited table produces an
entry, whatever code or person made it, and a write with no actor fails
loudly instead of leaving an unexplained gap. A test makes the same true of
tables: each one must have the trigger or be on a short list of exempt
tables, each with its reason, so a new table can't be missed either.

## Considered options

- **The application writes each entry.** It's easy to read in the code and
  knows the most context. But each write path needs its own call, a missed
  call leaves no trace, and migrations and manual fixes are never recorded.
- **Read the database's change stream** (logical decoding) in a separate
  process. Nothing could be missed, but it is another process to run, and
  the change stream doesn't carry who made the change.

## Consequences

- A write in any transaction without an actor fails, including in tests,
  which set one as requests do.
- Each audited table lists its bookkeeping columns, such as a Domain's last
  check time. An update that changes only those writes no entry, so routine
  writes don't bury the changes that matter.
- Secret columns are never copied into an entry, only marked as changed.
