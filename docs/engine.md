# The engine

The engine is the Rust core every app shares, in `crates/engine`. It keeps a
copy of each Mailbox's server state on the Device, syncs it with the server
(see the [sync protocol](specs/sync-protocol.md)), and answers the app's
reads. This page says how it works and how an app drives it.

## The store

The store is a SQLite database in a file the app chooses, opened with
`Store::open(path)`. It holds a copy of each Mailbox's server state, and the
Threads and Views worked out from it. It is plain Rust, with no network: the
sync client writes into it, and the app reads from it. The code is in
`crates/engine/src/store.rs` and `crates/engine/src/store/`.

### Writers and readers

SQLite runs in WAL mode through `rusqlite`, with its bundled SQLite
([ADR 0022](adr/0022-rusqlite-in-the-engine.md)). If SQLite won't use WAL
mode, as for an in-memory database, `Store::open` fails.

One writer thread takes every write. `Store::write` sends it a closure, which
runs inside one transaction. The transaction commits if the closure returns
`Ok`. An error or a panic rolls it all back. Calling `Store::write` from
inside a closure fails with `Error::NestedWrite`, since it would wait on
itself forever.

Reads go through a pool of four read-only connections. They never wait on a
write, and see the store as it was when the last write committed.

When the store is dropped, the readers close first and the writer last. The
writer's connection can write, so it checkpoints the WAL and removes the
`-wal` file as it closes.

```rust
store.write(move |w| {
    for label in &changes.labels {
        w.apply_label(mailbox_id, label)?;
    }
    for message in &changes.messages {
        w.apply_message(mailbox_id, message)?;
    }
    for deleted in &changes.deleted {
        w.apply_deleted(mailbox_id, deleted)?;
    }
    if let Some(version) = changes.version {
        w.set_synced_version(mailbox_id, version)?;
    }
    Ok(())
})?;
```

### What it holds

| Table | What |
| --- | --- |
| `mailboxes` | Each Mailbox from `/v1/me`, and the version the store has synced it to (`NULL` until its first sync ends) |
| `labels` | Each Label, as the protocol sends it |
| `messages` | Each Message, with every field in section 6 of the sync spec |
| `message_labels` | The Labels each Message carries |
| `threads` | One row per Thread, describing all its Messages |
| `view_threads` | One row per Label and Thread in which any Message carries that Label, with the newest `received_at` among those Messages |

Objects in a Mailbox are keyed by Mailbox and ID, as on the server
([ADR 0012](adr/0012-mailbox-scoped-keys.md)).

### Writing

- **Mailboxes.** `put_mailbox` adds a Mailbox or updates it. It keeps the
  synced version. `remove_mailbox` deletes the Mailbox and everything in it.
- **The higher version wins** (sync spec, section 4). `apply_message` and
  `apply_label` ignore a copy at the same or a lower version than the one
  held.
- **Deletion markers.** `apply_deleted` removes the Message or Label only if
  the marker's version is higher. A marker for something the store doesn't
  hold does nothing.
- **Deleted Labels.** A removed Label also comes off every Message carrying
  it, as on the server (sync spec, section 6). Its View empties at once,
  before those Messages arrive with their new versions.
- **Unknown Mailboxes.** Writing to a Mailbox the store doesn't hold fails.
  The whole write rolls back.
- **Threads.** A write notes each Thread whose Messages it changed. When a
  Message moves to another Thread, it notes both. Just before the write
  commits, each noted Thread's row and its place in every View are worked out
  again from its Messages, once. So reads inside the closure see the old
  Thread rows. A Thread with no Messages left disappears.

### Reading

- `mailboxes()`, `synced_version(mailbox)` and `labels(mailbox)` read what is
  stored.
- A `View` is one Label of one Mailbox. `row_count(view)` and
  `rows(view, offset, limit)` return the Threads in which any Message carries
  that Label. They are sorted by the newest `received_at` among the Messages
  carrying it, so an archived reply doesn't lift its Thread to the top of the
  Inbox.
- Each `Row` describes the whole Thread: the newest Message's `received_at`,
  subject and snippet, everyone in `from`, `to` and `cc` of any Message (each
  address once, oldest Message first), the Message count, and `unread` if any
  Message lacks the Read Flag. `sorted_at` is the time the View sorts it by.
- `thread(mailbox, thread_id)` returns the Thread's Messages, oldest first.

Times sort as text. This works because the server sends every time in one
form, in UTC to the second.

### Migrations

Migrations are numbered `.sql` files in
`crates/engine/src/store/migrations/`, run in order when the store opens.
`PRAGMA user_version` records how many have run. The store reads it and runs
the migrations inside one `BEGIN IMMEDIATE` transaction. So when two openers
make a new store at once, the second waits, then finds it made.

Until M2, a store at a `user_version` this engine doesn't know, such as one
left by a newer engine, is deleted with its `-wal` and `-shm` files and made
again. It opens empty, with no synced version for any Mailbox, so the engine
runs a first sync.

The store isn't encrypted: it lives in the app's sandbox container, under
FileVault.
