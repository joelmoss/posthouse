# 0011. sqlx and plain SQL migrations

Accepted, 2026-12-02.

The server talks to Postgres through sqlx: queries are plain SQL, checked
against the real schema at compile time, and migrations are plain `.sql` files
in the top-level `migrations/` folder. The change log depends on exact SQL (the
Mailbox row lock, version stamps, paging in version order), so the SQL stays in
view rather than behind a query builder or ORM.

## Considered options

- **diesel:** the strongest type checking, but its DSL fights hand-tuned SQL
  and async needs an add-on.
- **tokio-postgres with refinery:** the leanest, but no compile-time checks.
- **SeaORM:** an ORM in the Active Record style; heavier, and hides the SQL.

## Consequences

- Compile-time checks need the schema: the checked query data is committed in
  `.sqlx/`, so CI and builds without a database still compile.
- Tests use sqlx's per-test databases against the local stack's Postgres.
- Migrations only go forward, and run through the server's `migrate`
  subcommand (from `bin/dev`, CI and the deploy), never on their own when the
  server starts.
