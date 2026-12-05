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

## The sanitiser

The sanitiser turns a Message's body into safe HTML for the app's web view.
It is pure: it reads nothing and writes nothing. The code is
`crates/engine/src/sanitise.rs`.

**Calling it.** An HTML body goes to `sanitise_html(body, &options)`, and a
plain-text body to `sanitise_text(body)`. Both return a whole document as
`html`, and `has_remote_content`, which says whether the body asked for any
remote content. When it did, the app can offer to load it. The options are:

| Option | What |
| --- | --- |
| `message_id` | The Message's ID, which `posthouse-part:` URLs name. |
| `content_ids` | Each inline part's Content-ID, mapped to its MIME part number, such as `<logo@example.com>` to `1.2`. Angle brackets and case don't matter. |
| `allow_remote` | Whether remote images may load, for this open only. |

**The document.** The sanitiser cleans the body as a fragment, then wraps it
in its own `<html>`, `<head>` and `<body>`. The first thing in `<head>` is a
CSP:

```
default-src 'none'; img-src posthouse-part: data:; style-src 'unsafe-inline'
```

With `allow_remote`, `https:` is added to `img-src`. A charset and a
`no-referrer` policy follow it. The body's own `<html>`, `<head>`, `<meta>`
and `<title>` are removed, so a CSP of its own never comes first.

**What is kept.** The body is cleaned by `ammonia`, with its default
allow-list and what email layout needs: `<font>`, `<style>`, `<center>` and
the table attributes, `style`, `class` and `bgcolor` among them. Everything
else is removed, including:

- scripts, event handlers such as `onload`, and forms with all they hold;
- `<iframe>`, `<object>`, `<embed>`, `<base>`, `<meta>` and `<link>`;
- `<title>`, `<noscript>`, `<textarea>` and `<select>`, with their text.

**Links.** A link keeps its target if it is `http:`, `https:`, `mailto:`,
`tel:` or a `#` within the body. Any other target, such as `javascript:`,
`data:` or `cid:`, is removed and its text stays. Links get
`rel="noopener noreferrer"`. The app opens them in the browser.

**Images.** An image in `src`, `srcset` or `background` keeps a `http:` or
`https:` URL, a `data:image/` URL, or a `cid:` URL that is rewritten.
Anything else is removed, relative URLs among them, since they would
resolve against the app's own scheme. A URL starting `//` becomes `https:`.

**`cid:` images.** `cid:logo@example.com` becomes
`posthouse-part://<message id>/<part>`, which the app's web view serves
through the engine. The Content-ID is matched after decoding `%` escapes,
and without angle brackets or case. A `cid:` with no part in `content_ids`
is removed.

**Remote content.** The CSP blocks every remote image unless the open allows
it. Even then, only `https:` images load: `http:` ones stay blocked.
Whether allowed or not, the body has remote content when it has a `http:`,
`https:` or `//` URL in an image's `src`, `srcset` or `background`, or in
a `url()` or `@import` in a `style` attribute or a `<style>` element. CSS
is read loosely, so it can say yes for a font or stylesheet that allowing
would still not load. Links never count. Removed elements never count
either, so a `<link rel=stylesheet>` doesn't: it is always removed.

CSS is not rewritten. A `url()` in it keeps whatever it names, `cid:` and
`posthouse-part:` among them, and the CSP decides what loads. So the
engine, when it serves a `posthouse-part:` URL, should check it names the
Message on show.

**Stylesheets.** `<style>` elements are kept as they are: much mail needs
them, and a browser runs no script from CSS. The CSP stops anything they
load from far away, other than images when allowed. Remote stylesheets and
fonts never load, even when remote content is allowed.

**Plain text.** A plain-text body is escaped, and kept in a
`white-space: pre-wrap` block, so its line breaks show. Its `http:` and
`https:` URLs and its email addresses become links, with the same `rel` as
in HTML. It gets the same document and CSP, and never has remote content.
