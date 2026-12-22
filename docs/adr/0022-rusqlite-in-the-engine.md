# 0022. rusqlite in the engine, with one writer and a pool of readers

Accepted, 2026-12-05.

The engine keeps its local store in SQLite through `rusqlite`, with its
bundled SQLite, in plain SQL. The server uses sqlx
([ADR 0011](0011-sqlx-and-plain-sql.md)), but the engine's needs differ:

- **Synchronous reads.** The message list asks for rows as it scrolls, from
  the app's own threads. A plain function call that returns rows suits it;
  sqlx is async only, and would put a runtime between every row and the list.
- **One writer and a pool of readers.** The store runs in WAL mode. One
  writer thread takes every write, and reads go through a pool of read-only
  connections, so a long sync never makes the list wait. With `rusqlite`
  this is a thread, a channel and a few connections we control.
- **The same SQLite everywhere.** The bundled SQLite is the same version,
  with FTS5, on macOS, iOS and every other platform, whatever the operating
  system ships.

The SQL stays plain, as on the server, and migrations are numbered `.sql`
files in `crates/engine/src/store/migrations/`, tracked by
`PRAGMA user_version`. The server's migrations are named by time because
branches built at once share one local database
([ADR 0020](0020-migrations-named-by-time.md)). A store is one file, with one
writer, that only the engine built into the app opens, so a count in the
file's header is enough.

## Considered options

- **sqlx with SQLite:** one library on both sides, but async only, and its
  compile-time checks need a schema or committed query data for every query.
- **The system SQLite:** a smaller app, but its version and its FTS5 differ
  by platform and release.
- **An ORM such as diesel:** stronger types, but it hides the SQL the Views
  depend on.

## Consequences

- Queries aren't checked at compile time; the store's tests run every one.
- Each write runs inside one transaction on the writer thread, so a page of
  changes and the version it reaches are stored together.
- Migrations must keep what the store holds, since the outbox has Actions the
  server hasn't seen. For the same reason, a store at a `user_version` the
  engine doesn't know is left as it is, and the app says to update. (Until M2
  such a store was wiped and synced again, as it held nothing the server
  lacked.)
