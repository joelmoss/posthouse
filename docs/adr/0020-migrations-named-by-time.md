# 0020. Migrations are named by time; the local stack passes over others'

Accepted, 2026-12-04.

A new migration is named by the UTC time it was written, as
`20261204190000_no_plus_in_addresses.sql`, the name `sqlx migrate add`
gives. The migrations before this one keep their numbers, 0001 to 0009,
which sort before every time.

On the local stack only, migrating passes over a migration the database has
but the code doesn't: `bin/dev` sets `POSTHOUSE_IGNORE_MISSING_MIGRATIONS`
to `yes`. Everywhere else, such a migration stops `migrate`.

Several workrooms build branches at once, and they share the local stack's
one database. With numbers, two branches took the same next number. And the
database then held a migration from one branch that another branch didn't
have, so that branch couldn't migrate at all.

## Considered options

- **Keep numbers, and renumber on a clash.** It works, but a clash shows
  only once a branch is rebased, and renaming an applied migration leaves
  its old number in every database that ran it.
- **A database per workroom.** It ends the sharing, but every workroom then
  has its own data, and Postfix, with its one SMTP port, still asks a single
  server.

## Consequences

- Migrations run in the order of their times, whatever order their
  branches merge in. A branch merged late can hold a migration older than
  one already applied, and it runs then.
- On the local stack, the shared database can hold tables and constraints
  that a branch's code doesn't know. Tests are not affected: each gets a
  new database of its own.
- Production refuses a migration it doesn't know, since that means the
  wrong code is running.
