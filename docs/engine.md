# The engine

The engine is the Rust core every app shares, in `crates/engine`. It keeps a
copy of each Mailbox's server state on the Device, syncs it with the server
(see the [sync protocol](specs/sync-protocol.md)), and answers the app's
reads. This page says how it works and how an app drives it.

## The store

The store is a SQLite database in a file the app chooses, opened with
`Store::open(path)`. It holds a copy of each Mailbox's server state, the
[outbox](#the-outbox), and the Threads and Views worked out from both. It is plain Rust, with no network: the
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
| `last_me` | What the last `/v1/me` said: the User the store belongs to, and the server's History. A sign-in records it before the first sync. It is empty in an older store until its next `/v1/me` |
| `mailboxes` | Each Mailbox from `/v1/me`, its name, all its Addresses, the version the store has synced it to, and the History that version belongs to (both `NULL` until its first sync ends) |
| `labels` | Each Label, as the protocol sends it, and after which Action it came |
| `messages` | Each Message as the server last described it, with every field in section 6 of the sync spec, the History that says so, and where the outbox stood when another Device's text came into a draft. `was_sent` is `NULL` if the server hasn't said |
| `message_labels` | The Labels each Message carries |
| `threads` | One row for a Thread's Messages in Trash and one for the rest, if it has any, with the outbox laid over them |
| `view_threads` | One row per Label and Thread in which any Message carries that Label, with the newest `received_at` among those Messages, and which of the Thread's rows the View lists. A Message in Trash counts only towards Trash |
| `outbox` | The Actions taken here, in order, until each one's result has synced, with that result, and where the outbox stood when the person chose it, if that was earlier |
| `outbox_messages` | The Messages each Action in the outbox names |
| `outbox_drafts` | The `save_draft`s and `send`s in the outbox, with what each one's Message says, and whether it has been tried. For a `send`, also which row of `drafts` it sends, and the History it was first tried in. For a [reply](#replies), also the Message whose Thread it shows in |
| `drafts` | Each draft being written here, as typed, the hash of the raw message that holds all of it, if one was queued or opened, that of the one it was written from, and the History the server had it in, if its Mailbox has gone. Also whether [its message went already](#sending), and whether the person has agreed that it goes twice |
| `drafts_meant` | Which text of a draft each of the last 1,000 changes of drafts' Labels was for, and what it is by now, for an undo |
| `drafts_saved_as` | The last 1,000 times that the server kept a save as another Message: which it was and is, and the positions in the outbox where what it showed was that save or one written from it |
| `drafts_forgotten` | The last position in the outbox that a row since dropped from `drafts_meant` or `drafts_saved_as` was for |
| `draft_raws` | The raw messages of the drafts written or opened here, while a draft or a save names them, without what their [files](#files) hold |
| `draft_raw_files` | Which files go in each of those, and where |
| `replies` | What makes a draft a [reply](#replies) or a [forward](#forwarding): whom and what it answers, what it quotes, and what was left out for its size, from when it is begun |
| `reply_pictures` | The pictures each quote shows, in order |
| `reply_files` | The files each forward begins with, in order |
| `draft_files` | The files attached to each draft here, in order, with those taken out that can still be put back |
| `outbox_labels` | The Actions in the outbox that make, rename or delete a Label, and which |
| `replaced_labels` | The IDs that Labels were known by here before the server's took their place |
| `dropped_actions` | The Actions given up, with the Labels they named, and why, until the person has been told. For a `send`, also which row of `drafts` has its text |

Objects in a Mailbox are keyed by Mailbox and ID, as on the server
([ADR 0012](adr/0012-mailbox-scoped-keys.md)).

### Writing

- **Mailboxes.** `put_mailbox` adds a Mailbox or updates it. It keeps the
  synced version. `remove_mailbox` deletes the Mailbox and everything in it.
- **The higher version wins** (sync spec, section 4). `apply_message` and
  `apply_label` ignore a copy at the same or a lower version than the one
  held.
- **Replacing.** `replace_message` and `replace_label` keep the copy given,
  whatever version is held, as a first sync does. `remove_absent` removes
  every Message and Label not named, as a first sync ends.
- **Deletion markers.** `apply_deleted` removes the Message or Label only if
  the marker's version is higher. A marker for something the store doesn't
  hold does nothing.
- **Deleted Labels.** A removed Label also comes off every Message carrying
  it, as on the server (sync spec, section 6), and a Message left with none goes
  to the Inbox. Its View empties at once, before those Messages arrive with their
  new versions.
- **Unknown Mailboxes.** Writing to a Mailbox the store doesn't hold fails.
  The whole write rolls back.
- **Threads.** A write notes each Thread whose Messages it changed. When a
  Message moves to another Thread, it notes both. Just before the write
  commits, each noted Thread's row and its place in every View are worked out
  again from its Messages, once. So reads inside the closure see the old
  Thread rows. A Thread with no Messages left disappears.
- **Trash.** A Message in Trash counts only towards the Trash View, whatever
  other Labels it carries
  ([ADR 0035](adr/0035-deleting-adds-trash-and-keeps-the-other-labels.md)). So a
  Thread partly in Trash has two rows, each worked out from its own Messages.

### Reading

- `mailboxes()`, `synced_version(mailbox)` and `labels(mailbox)` read what is
  stored. The bridge gives the apps `first_sync_done(mailbox)` in place of
  the version, so a View can say it is still getting the Mailbox's mail.
- A `View` is one Label of one Mailbox. `row_count(view)` and
  `rows(view, offset, limit)` return the Threads in which any Message carries
  that Label. They are sorted by the newest `received_at` among the Messages
  carrying it, so an archived reply doesn't lift its Thread to the top of the
  Inbox.
- `thread_index(view, thread_id)` says where a Thread is among those rows,
  or that the View doesn't hold it, so an app can find its selection again
  after a change without reading every row.
- `thread_labels(mailbox, thread_id)` returns the Labels whose Views list the
  Thread, so an app can tell whether it is in the Inbox. A Message in Trash gives
  only Trash.
- Each `Row` describes the Thread's Messages in Trash in the Trash View, and the
  rest of them in any other: the newest Message's `received_at`,
  subject and snippet, everyone in `from`, `to` and `cc` of any Message (each
  address once, oldest Message first), the Message count, `unread` if any
  Message lacks the Read Flag, `starred` if any has the Starred one, and `has_attachments` if any
  has an attachment. `sorted_at` is the time the View sorts it by.
- `thread(mailbox, thread_id)` returns all the Thread's Messages, those in Trash
  included, oldest first.
- Both show the outbox's Actions as if the server had applied them.
- `listed_message(view, thread_id)` returns the newest Message that puts the Thread in
  the View, with the outbox laid over it, and `thread_of(mailbox, message_id)` the
  Thread that a Message is in now. The server moves a Message to another as it gains
  Junk or loses it, or when Threads merge, so with these an app can follow it.

Times sort as text. This works because the server sends every time in one
form, in UTC to the second.

### Speed

`cargo run --release --package posthouse-engine --example thread_list` measures
the Thread list at 100,000 Messages, with Actions waiting and without. It also times
what a key press waits for, when it marks a Thread and when it archives one. The
query that clears a Thread's old place in the Views, and the one that finds what
waits on it, say where SQLite starts. Left to itself, it starts from everything in
the Mailbox.

### Migrations

Migrations are numbered `.sql` files in
`crates/engine/src/store/migrations/`, run in order when the store opens.
`PRAGMA user_version` records how many have run. The store reads it and runs
the migrations inside one `BEGIN IMMEDIATE` transaction. So when two openers
make a new store at once, the second waits, then finds it made.

A store from an older engine is migrated, and keeps what it holds. When what a
Thread's row says changes in a way SQL can't work out, as it did for Trash, `migrate`
works those Threads out again from the store, in the same transaction, and nothing is
downloaded.

A store from a newer engine, at a `user_version` this one doesn't know, may hold work the
server hasn't got ([ADR 0027](adr/0027-keep-the-store-until-someone-says-otherwise.md)).
So `Store::open` fails with `Error::TooNew` and leaves the
database, its `-wal` and its `-shm` as they were. It reads the version first,
in SQLite's exclusive mode with no checkpoint on close, since opening the store
for writing and closing it again would already change those files. The app then
says it needs updating, and the newer engine opens the store with nothing lost.

A store that won't open for any other reason, such as a damaged file, a migration
that fails or a file that can't be read, is left as it was too, with any `-wal`
beside it ([ADR 0030](adr/0030-keep-a-store-that-wont-open-or-has-no-history.md)).
SQLite may only make a new `-shm`, which it works out from the `-wal`. The same
goes when the store opens and the rest of the engine doesn't, such as when
`bodies/` can't be made, or when a sign-in finds that the store is someone
else's. The migrations, reading whose store it is, recording who signed in and
making `bodies/` all happen before the migrations' transaction commits, and it is
rolled back if any of them fails. So an engine that knows only the older version can
still open the store. `Auth::kept_store` rolls back too, after it has read whose
store it is. It commits only when a store from before `last_me` turns out to be
this User's, and it makes `bodies/` before that. It looks at the store again as it
commits, since another copy of the app may have used it while the server answered.
If a newer engine has, the sign-in fails with `StoreTooNew`.

If `store.sqlite` is missing or empty and its `-wal` has changes in it, SQLite
would make a new database and delete the `-wal` without a word. So the store
doesn't open, and nothing is changed.

What an `Error` says is logged and reported, so it gives SQLite's code and never
SQLite's message, which can hold the store's path, or a value from the store.

The store isn't encrypted: it lives in the app's sandbox container, under
FileVault.

## The outbox

What a User does to mail is an Action. It joins the outbox, in the store, before
it shows, and stays there until the server's own state holds its effect (sync
spec, [section 9](specs/sync-protocol.md#9-actions)). The code is in
`crates/engine/src/store/outbox.rs`, and `sync/mailbox.rs` sends it.

- **Taking one.** `Engine::set_flag(mailbox, messages, flag, set)` queues a
  `change_flags` for the Messages that don't already show the Flag so, and returns
  those, for an undo. Two calls apply in order only if the second waits for the
  first.
- **When it was chosen.** A draft among the Messages [may be another by now](#drafts). So the app
  reads `outbox_position()` as the person chooses something, and gives that as `as_of` once the
  changes before it have been made.
- **Undoing one,** or making it again, is another Action. It gives the Messages as the first did,
  and as `as_of` the `at` that `set_flag`, `change_labels` or `trash_draft` returned for that.
- **Labels.** `Engine::change_labels(mailbox, changes)` queues a `change_labels` for
  the Messages that each `LabelChange` alters, all in one write. It returns what
  that did to them, with one `LabelChange` for each set of Labels that came and
  went. Making the opposite of those is an undo, and gives each Message exactly the
  Labels it had. A Message that was in Inbox and Archive both comes back to both,
  since archiving it only took Inbox off. An undo of several changes that touch the
  same Messages must also reverse their order. Archiving is the app's to ask for: it
  names the Messages in Inbox that aren't in Trash, by the Labels' roles. So is deleting,
  which adds Trash and takes nothing off, and moving out of Trash, which takes only that
  off. Marking a Message as Junk adds Junk and takes off the rest but Sent, and marking it
  as not Junk swaps Junk for Inbox. A Message left with no Label gains Inbox, whatever the
  app asked for, and what `change_labels` returns says so. The server does the same, by the
  same function (`change_labels_of` in `crates/protocol`).
- **Making, renaming and deleting Labels.** `create_label`, `rename_label` and `delete_label`
  queue an Action each. A rename lists those nested under the Label, as they are here with the
  outbox laid over them, and the names they are to have. The overlay and the server then rename
  just those, by the same function (`rename_labels` in `crates/protocol`), or nothing. They fail
  with `LabelRefused`, and queue nothing, if a name is taken or won't do, for a System label, if
  the Label has gone, or if the list wouldn't fit in a request. An ID that another has taken the place of means that one.
  `label_refusal(mailbox, name, renaming)` says so beforehand, as a name is typed. The
  `labels` table stays as the server's. `labels(mailbox)` lays these Actions over it, in
  `crates/engine/src/store/labels.rs`, and deleting a Label is laid over every Message that
  carries it.
- **A name another Device took** comes back as `label-name-taken`, and
  `label_name_was_taken` does what [the spec
  says](specs/sync-protocol.md#labels-made-on-two-devices). An Action that names a Label waits
  for the result of the one that makes it, so nothing is sent with an ID the server refused.
  The Label that takes the place of one made here is stored at version 0, so it is known before
  the next pull brings it. `came_after` in `labels` is the last position in the outbox when the
  Label came, or that of the Action that made it, so an Action after it was taken by someone who
  could see it.
- **Showing it.** `messages` is only ever the server's state. A write that
  changes the outbox works out the rows of the Threads under it again, and
  their places in the Views, with the outbox replayed over their Messages, so
  listing a View costs the same however many Actions wait. `thread()` replays
  it as it reads. `Shown::replay` is the one place that says what an Action
  does to a Message on the Device. It passes over a Message whose stored version is the one in
  the Action's result or later, in the same History: that copy has the change already, and may
  have later ones that the Action would undo.
- **Sending.** A Mailbox's sync sends its outbox first, in order, a batch at a time, then pulls
  changes. A [draft's save](#drafts) goes by itself. It pulls first if the store's copy isn't of the
  History the server is in, as before a first sync has ended or after a restore. An Action taken
  while the loop is idle wakes it. One taken while the loop waits after a failure doesn't cut that
  wait short. When the server can't take a batch (a `400` or a `500`), the Mailbox still pulls
  changes, so mail keeps arriving, and the batch is tried again on the next pass. When it answers
  for only the first of them, those results are kept and the rest go in the next batch.
- **Leaving.** An Action leaves once the store has synced the version in its
  result, in the same History, in the write that brings that version in.
- **A Resync** keeps the outbox.
- **After a restore,** the results from another History are forgotten in the write
  that records the new one, whether `/v1/me` or the start of a first sync brought it, and
  those Actions go again under the same IDs, in the order they were taken. Each
  batch names the History in `last_me`, and the server refuses one that names
  another, with `410 changes-expired`. So no later Action goes ahead of them: the
  refusal brings a Resync, which records the new History, and the outbox is sent
  again. A store with no `last_me` sends nothing until `/v1/me` has filled it in.
- **A System label the server made again,** under another ID, takes the place of the
  one with its role in the write that brings it in: on the Messages, and in the
  Actions that wait. A restore to before the migration that added Archive does this.
  `replaced_labels` keeps the old ID, so an undo or a redo from before that finds the
  new one.
- **A draft's save** is in [Drafts](#drafts), and sending one in [Sending](#sending).
- **A Label that is gone** is passed over, as on the server. A move already waiting
  when its Label goes shows as the server will leave it: out of where it was, and in the
  Inbox if it has nothing else.
- **Given up.** An Action the server rejects, one that has waited over 90 days, and one for a
  Mailbox the User can't open any more move to `dropped_actions`, and their effect goes. A draft's
  save that has waited so long isn't given up: it goes under a new ID. Nor is one rejected with
  `raw-not-uploaded`, which is uploaded and tried again. The observer hears `actions_dropped`. The
  app says which and why, then calls `forget_dropped_actions`. A store that becomes another User's
  forgets them.
- **An older engine** can't read an Action added since, so the store's version went up with
  `change_labels`, again with those that change a Label, again with `save_draft`, again with
  `delete_forever`, and again with `send`. An older app then says to update, and nothing waiting is
  lost.
- **Deleting the store** loses what hasn't been sent. `unsent_actions()` says how many, drafts with
  something typed since their last save included, so the app can warn before a sign-out. A
  `device-revoked` still deletes it ([ADR
  0027](adr/0027-keep-the-store-until-someone-says-otherwise.md)), and `signed_out` [says how many
  went](#signing-out).

`crates/engine/tests/outbox.rs` tests this against `FakeServer`, and `crates/e2e`
runs two Devices against the real server.

## Deleting for good

`delete_forever(mailbox, messages, writing)` queues a `delete_forever`, and returns the Messages it
deletes. The code is in `crates/engine/src/store/deleting.rs`. [The
spec](specs/sync-protocol.md#deleting-for-good) says what goes, and `is_to_be_deleted` in
`crates/protocol` decides it for the store and the server both.

- **The app gives what the person saw:** each Message, and the `raw` that a draft among them had, as
  the question was put. So there is no `as_of`. What was saved here since isn't what they agreed to
  lose, and neither is what a sync brought. The store passes over those, and says which went.
- **Showing it.** The Message's row stays, as the server's, until its deletion marker comes. The
  outbox laid over it says that it `is_deleted`, and then no Thread, View or read has it, no change
  finds it, and `body` and `part` answer `NotFound`. So a Message that the server keeps shows again
  by itself, as does one whose Action is given up. An undo of what was done to it before does
  nothing.
- **A window open on the draft** is told that it has gone: `draft_state` says that it is replaced
  and listed nowhere. Its text stays, and what is typed next is saved as a new draft. `writing`
  names the drafts with a window. Any other's row in `drafts` goes at once, unless something was
  typed since its last save. On another Device, and for one with a window, the row goes at the next
  launch, as for [any draft that has gone](#drafts).
- **A save waiting before it** isn't replaced by the next one, and isn't withdrawn, not even when
  the draft is emptied. Both go, in order. What is saved after the delete is a new draft, and can be
  withdrawn.
- **If the server kept that save as a copy,** the delete is for the copy. The copy isn't in Trash,
  though the draft was, and only what is in Trash can go. So if no move to Trash that waits is for
  the copy too, `draft_saved_as` puts one before the delete, in a place that was left for it as the
  delete was queued. What is saved after the delete stays behind both. It does that only for a copy:
  a draft that took the save stays if another Device has moved it out of Trash.
- **An emptied draft** is `delete_emptied_draft(mailbox, id)`, for one begun in a window that closes
  with nothing in it. It takes each save that hasn't been tried out of the outbox, back to one with a
  delete behind it, then moves what was last saved here to Trash and deletes it from there. If
  another Device's text is there instead, that stays. Either way what was typed is forgotten.
- **Its body** goes from `bodies/` [after the pass](#bodies) that brings the marker. One still on its
  way then goes as its download ends.

`crates/engine/tests/outbox.rs` and `drafts.rs` test it. The tests that do things at random delete
for good and empty drafts too, and check that the server destroyed no text but what a person saw as
they deleted it, or had typed in a draft that they emptied.

## Drafts

A person writes a draft in the app, and the engine keeps it. The code is in
`crates/engine/src/store/drafts.rs`, and `crates/mime/src/draft.rs` builds the raw message and reads
it back.

- **Writing.** `write_draft(mailbox, id, content)` keeps what has been typed, in the store, before
  it returns. The app does this within a second or so of a change, so little is lost if it is
  killed. It chooses `id` for a new draft, and calls it that from then on. That isn't the Message's
  ID, which [can change](specs/sync-protocol.md#drafts). A new draft with nothing in it isn't begun.
  It works even if the Mailbox has gone meanwhile.
- **Who it is from** is the Mailbox's primary Address, with the [name](sending-mail.md#the-name-in-from)
  the Mailbox has. Whenever the raw message is built, it has the name of then, if the draft is from
  one of the Mailbox's own Addresses (`Own::named`). A new name builds nothing by itself: a draft
  that is saved stays as it is until something in it changes or the person sends it. So a name never
  makes a conflict, nor a draft that another Device saved look changed. With no name, `From` stays as
  the draft has it, which is the address alone for a new one.
- **Saving.** `save_draft(mailbox, id)` builds the raw message and queues a `save_draft`, if
  anything has changed since the last one. The app calls it after a pause and as the window closes.
  Until the save is tried, the next one takes its place in the outbox, with the same ID and
  `base_raw`. A save is marked as tried in the write that begins its upload, so one that is on its
  way always gets there, even if the person goes on typing for longer than an upload takes. What is
  typed meanwhile is one more save, behind it. A save only ever takes the place of one of the same
  open draft: two windows can come to write one Message, when the server kept a save of the first as
  the draft the second has.
- **Sending a save** is in `crates/engine/src/sync/uploads.rs`. Each Mailbox saves one draft at a
  time, uploading its raw message and then sending its Action, beside the passes that send every
  other Action and fetch mail. So neither waits for the other, however slow the server is to take
  one. A save goes once whatever was done to the draft before it has been answered. The status stays
  `Syncing` until all are done.
- **A save that fails,** in its upload or as the server applies it, waits by itself, longer each
  time, and the status says why. If the server said when to come back, with `Retry-After`, or the
  store takes no writes, as on a full disk, every save waits. Neither a save that was under way nor
  a shorter wait asked of another ends that sooner. `sync_now()`, `network_changed()` and `woke()`
  end the waits.
- **What may pass a save that waits** is said in one place, `Held::stops` in `store/outbox.rs`. What
  is done to a Message keeps its order. Labels compete for names, so making, renaming and deleting
  them keeps its order too. Putting a Label on mail comes after the change that made, renamed or
  deleted it. Mail that loses its last Label goes to the Inbox, so deleting any Label keeps its
  order with every change of the Labels on mail. Everything else goes ahead, so deleting a draft
  that waits holds up no other delete.
- **How long an upload takes** doesn't matter, but [a piece of it](#uploading-a-large-draft) ends
  once a minute passes with none of it sent. Once the last of a piece is handed over, the answer has
  a minute, and up to one more for what the network may still be sending.
- **Quitting.** `finish_saves()` is for an app that is quitting: it gives the saves, and the drafts
  being sent, up to three seconds to go before `stop()`. It doesn't wait for those that wait after a
  failure.
- **Where its text is** is never noted, only worked out, by one question that everything else asks
  before it forgets a draft, saves it or says that it is safe. A draft with no `raw` has text to be
  saved, and is here alone, as when it is too large, was rejected or has lost its Mailbox. Otherwise
  it is on the server if the server's Message has that very `raw`, or the server has answered a save
  of it. It is on its way if a save waits. If none of these is so, another Device has replaced or
  deleted it since, which `draft_state` says too. A copy from before a restore says only that the
  next sync will tell, or that the text is here alone if the Mailbox has gone.
- **A change of Labels is for one text of a draft,** and [names
  it](specs/sync-protocol.md#changing-the-labels-of-a-draft). So nothing that is done to what one
  Mac or window has of a draft is done to what another has, in whatever order the server hears of
  them. The code is in `crates/engine/src/store/meant.rs`. From a list, the text is the one that
  showed `as_of` the choice, or what was saved here in its place since. If another Device's came
  between, nothing is queued. A draft that a sync has given another Device's text says in
  `raw_since` when that was.
- **Deleting one from its window** is `trash_draft`, which names the draft, not its Message. It
  queues the last save and the move to Trash, which is for the text of that save. If the server
  keeps that as another Message, the move is for that one. Where another Device, or another window's
  save, is known to have replaced what the draft was written from, `trash_draft` moves nothing.
  `is_replaced` in `draft_state` says so too, and the window then offers no Delete.
- **Deleting one too large to save** moves what it was written from, so its latest text would be
  lost. The app asks first, and gives `trash_draft` the text that the person agreed to lose, as
  `giving_up`. That is forgotten in the same write as the move, and only if the move is made. If the
  draft says anything else by then, as when it was opened again and typed into while the delete
  waited, nothing is done. Either way, text that nobody agreed to lose stays, and opens again.
- **One that shows nowhere,** such as a new one too large to save, can't be found again. The app
  asks before its window closes, and `discard_draft` then forgets it, as there is no Message for
  `trash_draft` to move. `stranded_drafts` names any left when the app was killed, whose draft was
  deleted elsewhere, or that a restore lost with its Mailbox, and the app opens their windows.
- **Showing it.** What the last save says is laid over the server's copy, as the rest of the outbox
  is. One the server has yet to hear of shows in a Thread with its own ID, under Drafts, and is
  Read. A [reply](#replies) shows in the Thread it answers instead. Every other Action works on it
  as on any Message.
- **Opening.** `open_draft(mailbox, message)` gives the draft and what to call it. What was written
  here is what opens, if it isn't saved yet or the server's copy is still that. Otherwise its raw
  message is read, downloaded first if need be, with its Bcc and its [files](#files). `draft_of`
  says which draft a Message is, so that the app can bring its window forward. A draft that holds
  more than plain text, files and [what it quotes](#what-is-quoted), such as other HTML, fails with
  `DraftNotPlain`, since a save would lose that. A file's type keeps its parameters, such as a
  charset. A draft with a type that couldn't be written back as it was fails too. One that is in
  Trash, or was deleted while it downloaded, fails with `NotFound`, and one that changed is read
  again.
- **Nothing is written over.** The engine never changes the text of an open draft. If another Device
  has saved it, the next save here comes back with `saved_as`, and `draft_saved_as` points the draft
  and whatever waits for it at the copy. A save already waiting is built again, with the copy's own
  `Message-ID` and the Mailbox's name of then.
- **What was done to a draft** follows the text it was for. A change of Labels that waits is for the
  raw message it names: it goes with the save of that, or of one written from it, to the copy. An
  undo or a redo of one is for the text that `drafts_meant` has, which follows each save made here.
- **A change of Flags** names no text, so it goes by where the outbox stood as it was chosen. If
  what the draft showed then was the save that came back with `saved_as`, or one written from it, it
  is for the copy. If it was chosen before that save, once the answer was here, or while another
  window's save was the last, it is for the Message it named. An answer takes a position of its own,
  so a choice is always before it or after it. An undo or a redo goes by when the first change was
  chosen.
- **What an undo needs** is kept apart from the outbox, since it can come long after the Action and
  the draft's window have gone. Only the last 1,000 are kept, since the engine can't tell which
  undos the app still holds. An undo from before those does nothing, as it could be for another
  Device's draft. `drafts_forgotten` says where that begins. `messages_now(mailbox, messages, at)`
  says which Messages a change is for, so that the app can show one that has yet to be made.
- **What isn't lost.** On `start()`, a draft typed and never saved is saved. The first `start()`
  also forgets those that have gone from Drafts with nothing typed since. A later one, as after a
  sign-out that failed, forgets none, since the app may have it open. A save waits however
  long the Mac is offline. If the server rejects one, or its Mailbox goes, the person is told, and
  the text stays in `drafts` to be saved again. A draft over 25 MB fails with `DraftTooLarge` and
  stays here.
- **After a restore of the server,** a draft written or opened here that it lost is saved again as
  the Resync ends, under the ID it had. If the server has it with an older text, both are kept. A
  Message's row says which History it came from. So as it is replaced or goes, in that same write,
  the store can tell a restore from another Device's save: if the History is the same, it was the
  other Device, and there is nothing to keep. When a whole Mailbox goes, each draft notes its
  Message's History first, so the same question has its answer should the Mailbox return.
- **A save written from what the restore lost,** waiting or still to come, gets a `base_raw` of
  `null` as the Resync ends, unless the store knew before the restore that the draft had gone. The
  server then makes the draft again under its ID, or says `deleted` if it knows that somebody
  deleted it. It can't know that of a draft that was both written and deleted after the backup, so
  that one comes back.
- **Two things are accepted** when a Mailbox goes from here, which only a restore or lost access
  does:
  - If a save has no answer when its Mailbox goes, as when that was lost or the save was still
    uploading, and more is typed after it, both texts can be there as two drafts once the Mailbox
    returns. The save is dropped with the Mailbox, and the store can't know whether the server
    applied it, or will. Nothing is lost.
  - The drafts of a Mailbox that never returns stay in the store. After a later restore they count
    as here alone, so the app opens their windows. Nothing takes a User's access to a Mailbox away
    yet. What does will have to say when these go.
- **Its raw message** is plain text in UTF-8, with HTML beside it only in a [reply](#replies) or a
  [forward](#forwarding), in ASCII lines that end in CRLF. They are at most 78 characters, but for
  an address or a quoted name that is longer. So no mail server on the way has a reason to change
  it, which would break its signature. A name or a subject that isn't plain is in encoded words,
  and a control character or a line break in one is a space, so nothing pasted can begin a header.
  Someone who isn't an address yet, such as `ann`, is kept in the header as a name with no address,
  and comes back as typed. So is an address with letters outside ASCII, which mail can't yet be
  sent to from here.
- **The same draft gives the same bytes.** Its `Date` is when it was last changed. Its `Message-ID`
  is made once, and again only when a save becomes another draft. Both are kept with it.
- **Recipients** are parted by commas, semicolons and line breaks. Only a quoted part holds any of
  those: one that opens where a recipient begins, and closes before an address, a separator or the
  end. Any other quote or bracket is a character like the rest, so it takes nobody with it. A name
  that isn't quoted can't hold someone else's address, as `Ann <ann@example.org> Bob
  <bob@example.org>` does with its comma forgotten. That is kept as typed, like `ann`, and the
  server refuses to send it.
- **Its bytes**, whether built or opened here, are in `draft_raws`, in the store, so they are there
  exactly when the save is. What its [files](#files) hold is beside the store. The files in
  `bodies/` are for what has been downloaded.

`crates/engine/tests/drafts.rs` tests this against `FakeServer`, and `crates/mime/tests/drafts.rs`
the raw message. Each has a test that does things at random and checks that nothing typed is lost.
Another does things to Labels, mail and drafts at random on two Macs, one whose saves are slow and
fail, and checks that both end the same. `POSTHOUSE_DRAFT_SEEDS=0..1000`,
`POSTHOUSE_ORDER_SEEDS=0..1000` and `POSTHOUSE_RECIPIENT_RUNS=1000000` run more of them.

## Replies

`begin_reply(mailbox, id, message, to, utc_offset)` begins a reply to a Message, to whoever sent it
or to everyone, with the original quoted under what is typed. The code is in
`crates/engine/src/store/replies.rs` and `crates/engine/src/quote.rs`, and
`crates/mime/src/reply.rs` lays the quote out in the message and reads it back. A reply is a draft
like any other, so all that holds for [drafts](#drafts), [files](#files) and [sending](#sending)
holds for it.

- **Beginning one.** The original is downloaded first if it isn't here, with the pictures its HTML
  shows. It fails with `NotFound` if the original is gone, in Trash, a draft or waiting to be sent,
  and with `Offline` if it can't be had. One in Junk can be replied to.
- **It is no draft yet.** What makes it a reply is a row in `replies`, by the ID that the app calls
  it, and nothing counts it as unsaved or shows it. The first change begins the draft: something
  typed, other recipients, a file, or sending it as it is. The row never changes, and `write_draft`
  knows nothing of it, so nothing that is typed can lose the quote.
- **When the row goes.** `forget_removed_files`, which the app calls as a window closes, forgets
  the row of a reply that is no draft. So does the next launch. Until then whatever is typed under
  that ID is still a reply, even after the draft was emptied, discarded or sent. The row of one
  that was sent after its window closed stays until the next launch.
- **Whom it goes to.** To `Reply-To`, or else `From`. A reply to everyone adds the original's To,
  and its Cc in Cc. One to a message from the Mailbox itself goes to its To, and for everyone its
  Cc too. The Mailbox's own Addresses are left out, in any case and with any `+` part, unless that
  leaves nobody. Nobody is named twice, and the original's Bcc is never used.
  `can_reply_to_everyone` says whether the two differ. Someone whose address a header can't hold is
  named as a [recipient that isn't finished](#drafts), so nothing goes until the person puts that
  right.
- **Its subject** is the original's after `Re: `, unless it begins with a prefix for a reply in any
  of the languages that [threading](receiving-mail.md#threading-keys) knows. Both have one subject
  key.
- **`In-Reply-To` and `References`** name the original and what it named. Of more than 100, or of
  more than 8 KB, those in the middle go, never the first or the last. An original with no
  Message-ID, or one of over 900 characters, gives neither, and the reply then starts a Thread of
  its own on the server.
- **What it answers** is kept too, for `answers` in the `send`. The Device that began the reply
  names that very Message, even once it has gone. For a reply opened from its raw message, as on
  another Device, it is the Message with the Message-ID in `In-Reply-To` that isn't a draft.
  Several can have one Message-ID. Then it is the one in the draft's own Thread, if just one is
  there. Otherwise, or until the Mailbox's first sync has ended, `answers` is `null`. It is never a
  guess, which could mark the wrong Message as Answered.
- **Where it shows.** In the Thread of what it answers, before the server has it too, unless that
  is in Junk, the subject has another key by now or the reply names nothing in its headers: the
  server then starts a Thread. `joins` in `outbox_drafts` says which Message that goes by. The
  server goes by the first save that reaches it, and a later one leaves the draft in the Thread it
  has. So of several saves that wait, the first says where all of them show.
- **On another Device** the raw message is read back. What is typed and the line above the quote
  must be the same in the text and in the HTML, and each must be just as this lays it out. If not,
  it fails with `DraftNotPlain`. The original's own text and HTML may differ, as many a message's
  do, and each is kept as it is.
- **Here again, after another Device saved it,** the Device that began it still knows the very
  Message it answers, if what it names and quotes is the same.

### Forwarding

`begin_forward(mailbox, id, message, utc_offset)` begins to forward a Message, with the original
quoted and its files attached. It is in the same code as a reply, and is a row of `replies` too,
with `is_forward` set. `crates/engine/src/answer.rs` works out what either begins with. All that is
said of replies holds, but for this:

- **It is to nobody** yet. Its subject is the original's after `Fwd: `, unless it begins with a
  prefix for a forward in any of the languages that [threading](receiving-mail.md#threading-keys)
  knows.
- **It answers nothing.** It has no `In-Reply-To` and no `References`, and `answers` is `null`. So
  it starts a Thread of its own, wherever it is opened or copied, and the original isn't marked as
  Answered.
- **Its files** are the original's attachments, in order, but for pictures that its text shows,
  which belong to the quote. Until the first change they are in `reply_files`. That change, which
  taking one out is too, puts them in `draft_files` under the same IDs, and from then on they are
  [files](#files) like any. As the window closes, `reply_files` lets go of them.
- **Their names and types** are as they were, a charset included. A message attached to the
  original goes as plain bytes, as any [file](#files) does, so its name is given the ending `.eml`.
- **Those that aren't here** are downloaded, one after another, each by itself and never the whole
  message. `beginnings()` says how far that has got, and the observer hears `downloads_changed`. It
  goes on after a lost connection as [an attachment's download](#attachments-of-a-message) does.
  Once some has come, that goes for the files yet to begin too. Nothing is attached until all of it
  has come, and the forward begins only with every file it should have.
- **No more than 300 files** come along, as with the quote's pictures, since each is one more to
  download and to keep. The rest are in `left_out` too, as `TooMany`.
- **Giving up** is `cancel_beginning(id)`, and `begin_forward` then fails with `Cancelled`. The
  download stops, unless the reader waits for it too. What came is kept for the next time. Both
  calls are for replies as well, which can wait for a picture.
- **What the quote doesn't show.** The original's HTML can name a part by `cid:` where a quote keeps
  nothing of it, such as in a `srcset`, or name something else than a picture. The server doesn't
  list that as an attachment. It comes along as a file, after those that are listed, and so does a
  picture that the quote had no room for. A forward says of each part that it has it, or that it
  doesn't.
- **What doesn't fit.** The quote counts first, then each file in order that there is still room
  for, with 64 KiB kept for the people and the text. The quote counts as the longest that it can be
  encoded, since one letter typed above it can change how all of it is. The others stay behind,
  aren't downloaded, and are named in `left_out`, each with why, for the app to say before it is
  sent. That is kept here with the forward, and nothing in the message says so. So a forward opened
  from its raw message, as on another Device, has nothing in `left_out`.

### What is quoted

- **The message** has what is typed, then a line such as "On 28 Dec 2026 at 10:04, Grace Hopper
  <grace@example.org> wrote:", then the original. It is there as text, with `> ` before each line
  of the original, and as HTML, with the original in a `<blockquote type="cite">`. The two are a
  `multipart/alternative`. That is in a `multipart/related` if the original shows pictures of its
  own, and in a `multipart/mixed` if files are attached. Nothing in it says what built it.
- **Of a forward** the line above the original is several: `---------- Forwarded message
  ----------`, then `From`, `Date`, `Subject`, `To` and `Cc`, but for what the original doesn't
  say. `Bcc` is never there, even of a message sent from here. A line of over 2,000 characters says
  how many more people there are, or ends in `…`. The original's text has nothing before its lines,
  and its HTML is in a plain `<div>`, since some mail apps fold a quote away.
- **Its HTML** is [sanitised](#the-sanitiser). Then `css-inline` puts what its stylesheets say on
  its elements, and the stylesheets, classes and IDs go. So none of its CSS is for anything that
  the person typed. The crate is built with neither of its features that load a stylesheet.
- **Of its stylesheets** only plain rules for a screen are used. One whose `media` is for
  something else, or asks how wide the screen is, isn't, nor is any at-rule, such as `@media`. A
  selector that looks at more than an element, what it is in and the one just before it, such as
  `a ~ b` or `:has()`, isn't either, nor is a value that uses `var()`.
- **Its text** is that of its plain-text part, or of its HTML if there is none. If a plain-text
  part follows an HTML one that has no text of its own, such as a mailing list's footer, both are
  in it. In the HTML that is made of a text, a tab is as many spaces as take it to the next stop.
- **Of its styles** only listed properties stay, which are those of text, colours, borders and
  layout. None that can move something out of the quote or paint outside it does, such as
  `position`, `transform`, a shadow or a margin below nought. The quote also cuts off what would
  show above it, in a mail app that knows `overflow-y: clip`.
- **Pictures.** Each that the HTML shows goes along once, under a new Content-ID, and no other part
  does. They aren't attachments, here or for whoever gets them. A remote picture keeps its address,
  `http:` too, for whoever gets the reply. Nothing here loads it. A `srcset` goes.
- **What the app shows** is sanitised again each time, as it may come from another Device. In that
  document a picture is `posthouse-part://<draft>/<number>`, with the ID that the app calls the
  draft, and `part()` serves it. The line above the quote isn't in it, but in `attribution`.
- **Where a picture is.** What it holds is in `attachments/`, as a [file's](#files) is, so a save
  writes none again, and it is read a piece at a time as it is uploaded.
- **One that is too large.** The quote counts towards the 25 MB. If it leaves less than 1 MB for
  the rest, its largest pictures stay behind, as many as it takes. No more than 300 go along at
  all. If it is too large with none, only its text is quoted, or as much of the start of that as
  fits, 4 MB at most. `is_shortened` in the quote says that anything was
  left out for that, for the app to tell the person before they send it. It is kept here with the
  reply. Nothing in the message says so, or whoever gets it could read that too. So it is false for
  a reply opened from its raw message, as on another Device.
- **Crafted ones.** Whatever the original says, it takes seconds and some hundreds of megabytes at
  most. `crates/engine/src/markup.rs` first runs the HTML parser with nothing that keeps the
  document, and counts what it does. One with more than about 10,000 elements in one another or
  600,000 in all, or that would take the parser long, is quoted as text. Then
  `crates/engine/src/stylesheets.rs` works out how much there is to match before it is done. If
  that is too much, the original is quoted without its stylesheets. What they say is written out
  only as far as a message has room.

`crates/mime/tests/replies.rs` tests the message, `crates/engine/src/quote.rs` hostile originals,
and `crates/engine/tests/replies.rs` the rest against `FakeServer`. For forwards those are
`crates/mime/tests/forwards.rs` and `crates/engine/tests/forwards.rs`. In a quarter of the runs of
the random tests of [drafts](#drafts) and [sending](#sending) every draft is a reply, and in a
quarter a forward. Wherever its text is found its quote and picture must be too.

## Files

A draft can have files attached. The code is in `crates/engine/src/store/files.rs`. All that holds
for a draft's text holds for its files: conflicts and copies, restores, deleting, sending, and a
Mailbox that goes.

- **Attaching.** `attach_file(mailbox, id, name, type, source)` copies what a file holds, from a
  path or from memory, and returns once that is on the disk and the draft has it. So the original
  can go and the app can be killed. The copy is made away from the thread that writes, so typing
  goes on meanwhile. A draft with only a file isn't empty.
- **Where they are.** What a file holds is in `attachments/`, beside the store, in a file named by
  its SHA-256. The store says which drafts and raw messages it is for. A copy on its way ends in
  `.part`, and is renamed inside the write that names it, once it has been flushed.
- **Why not in the store.** A draft is saved again and again as it is written, and its raw message
  changes each time. `cargo run --release --package posthouse-engine --example attachments` measures
  that with a file of 18 MB. With each raw message in the store, a save takes about 47 ms, and the
  store and its WAL grow to 72 MB. With the file beside it, a save takes about 22 ms, nearly all of
  it to work out the hash, and 30 of them add about 1 MB. That is on the thread that writes, so it
  is also how long another write may wait.
- **The raw message** is `multipart/mixed`: the text or the [reply](#replies) as ever, then each
  file in base64. `draft_raws` has only what is round the files, and `draft_raw_files` says which
  goes where. It is put together a piece at a time as it is uploaded, so it is never all in memory.
  It is put together from what was stored, and not built again, so an update of the app can't
  change bytes whose hash is already in an Action. One that another build laid out otherwise is
  kept whole. With no file the raw message is byte for byte what it was before there were any.
- **A file goes** once neither a draft nor a raw message names it. That is looked at after each
  write that lets go of any, on the thread that writes, so no file goes that another write is about
  to name. As the store opens, what a kill left goes too.
- **Taking one out** is `remove_file`, and `restore_file` puts it back in its place until
  `forget_removed_files`, which the app calls as the window closes. A launch forgets them too.
- **The limit** is 25 MB (26,214,400 bytes) for the whole raw message, text and headers included.
  Its length is worked out from the sizes of the files, without reading them, whenever the draft is
  written. `draft_state` gives it, with the size of the largest file that still fits, or none if the
  draft is too large. A file that doesn't fit isn't attached, and `FileRefused` says how large a one
  would, before any base64.
- **Its name** comes back as it was, in RFC 2231's form if it isn't plain, but for a slash, a
  backslash or a control character. A file that is itself a message goes as plain bytes, since mail
  allows no base64 round one.
- **One missing from the disk,** as by a fault there, holds up only its own draft.

### Uploading a large draft

- **In pieces.** A raw message goes in pieces of 1 MiB, each from the byte the server last said that
  it holds. After a lost connection or a restart the engine asks with `HEAD`, and goes on from
  there.
- **It never goes round and round.** Each piece must take the server further than it was. If one
  doesn't, as when the server has lost what it had, the upload fails and waits, longer each time.
  One that got further than the last try begins with a short wait again, so a poor link gets there.
- **What goes first.** Between two pieces, a save of 64 KiB or less goes ahead. Other Actions go
  beside it as ever.
- **Sending** a draft of more than 64 KiB takes the place of a save of it that is still being
  uploaded, or both would go whole. `tried` in `outbox_drafts` is 2 from just before the server is
  asked to apply a save, and nothing takes its place from then on.
- **A `413`** drops the save or the `send` as if the server had rejected it with `too-large`, since
  it would say so again.
- **Progress.** `uploads()` gives how many bytes the server holds of each raw message that takes
  more than one piece, one that waits after a failure included. The observer hears
  `uploads_changed`.
- **How often** a draft is saved is the app's to say. The apps' `DraftKeeper` [waits longer the
  larger the draft is](#how-an-app-drives-the-engine).

`crates/engine/tests/files.rs` tests this. In the random tests of [drafts](#drafts) and
[sending](#sending) each text has files of its own, and whatever is found with the text, on any Mac,
on the server or sent, must have just those.

## Sending

`send_draft(mailbox, id)` sends a draft. The code is in `crates/engine/src/store/sending.rs`. A
message goes out once or not at all, and until the server has taken it, its text is a draft here.

- **What is checked first.** It fails with `SendRefused`, and changes nothing, if nobody is named,
  if somebody isn't an address that mail can be sent to, if there are over 1,000 people, if it is
  too large, or if it is in Trash. For a bad address it says which field and what was typed there.
  `send_refusal(content)` says so of the people alone, before anything is asked or kept. What only
  the server knows, such as whether the Workspace may send, comes as a rejection.
- **A message that went already** isn't sent a second time without asking, on any Mac. The server
  says so of a save (`sent`) or of a `send` (`already-sent`), and the text is then a draft of its own,
  which the server would send. `send_draft` fails with `AlreadySent`, whatever has been typed since,
  and `send_draft_again(mailbox, id)` is for when the person says yes. What the app last said isn't
  enough: the person may have read a notice, or opened the draft from it, before the answer came.
- **Whether to ask** is `was_sent` in `drafts`, and nothing else. It is set in the write that keeps
  the answer, so this Mac asks before any sync, offline, and with a server that doesn't mark drafts.
  The server [marks the draft too](specs/sync-protocol.md#a-draft-whose-message-went-already). So a
  draft is opened with what its Message says, and each sync of the Message sets `was_sent` again
  (`take_mark`). An answer that comes after such a sync is older, and changes nothing
  (`note_sent_already`). The note outlasts a launch and a restore of the server.
- **The yes** is `may_repeat` in `drafts`, until a sync says that the server knows. `send_draft_again`
  always queues a save, though nothing was typed, and that takes the yes to the server. The save is
  told what `drafts` has only as it is sent (`say_marks`), so what was learnt while it waited counts:
  if another message has gone by then, the yes is no more. What is typed into the window after that
  is a new draft, which nobody asks about.
- **If this Mac had yet to hear** that the message went, nobody was asked. The `send` says so, in
  `may_repeat`, and the server refuses it with `repeat-not-agreed`. The text stays the draft it is,
  `was_sent` is set in the write that keeps that answer, and the notice says why it wasn't sent. From
  then on Send asks. What `may_repeat` says is what was so as the person pressed Send, and stays the
  same whichever draft the `send` goes to. A `send` queued by an engine from before this is taken for
  one that nobody was asked about, though that engine may have asked. So the person may be asked
  twice, and the message doesn't go twice without a question.
- **One write** queues the last save, if there is anything to save, and the `send` behind it. So if
  the app is killed, there is either an open draft with all its text or a `send` that waits.
- **It is dated when the person sends it.** A draft last changed over a minute before is saved again
  with that `Date`, though it says the same, or one from last week would arrive as last week's. It
  keeps its `Message-ID`.
- **It has the name that the Mailbox has when the person sends it.** One saved with another name, or
  with none, is saved again too, however new it is. A `send` that waits keeps the name it has.
- **It goes by itself,** as a save does and in the same turns (`sync/uploads.rs`), once whatever was
  done to the draft before it has been answered. Its raw message is offered again first, since a
  restore may have lost the upload.
- **The first try** is noted in the write just before the request that may reach the server, with
  the History. It is in the Action as `first_tried_in` from then on, and stays the same, whatever ID
  the Action has. Until then the server can't have it, however long the Mac has been offline. If the
  server refuses that very try with `410`, since it was restored, it has never had the message. So
  the note is taken back (`forget_first_try`), and the `send` is one that was never tried. The note
  stays if an earlier try got no answer, or if the app is killed before it is taken back.
- **Trying again** after an answer that was lost sends the same Action under the same ID. Only
  `raw-not-uploaded`, which says that the server did nothing, gives it a new one.

**What it shows.** The Message stays in Drafts, marked as waiting (`is_sending` on the row, and
`thread_and_sending`), until the server's answer is here. From that moment it is under Sent, before
any sync has brought it, so it is never in both or in neither. What was sent is laid over it, so it
shows here even if another Device has changed or deleted the draft meanwhile.

**What can be done to one that waits:**

- **Opening it** to write fails with `DraftSending`. It can be read.
- **Deleting it** calls the sending off, if it has never been tried, and moves the draft to Trash.
  Taking it out again doesn't send it. Once tried, it may have gone, so deleting does nothing until
  the answer is here, and then it is mail like any other.
- **Labels** can't be changed. The server would pass over a change meant for a draft that has since
  been sent.
- **Flags** can, since they are the same on a draft and on what is sent.
- **Sending it again** does nothing. A second window can show an older text of it. If that is sent
  too, with nothing typed, its save goes behind the first `send`, and the server answers `sent`. If
  both windows say the same and the server keeps the first one's save as a copy, the second is on
  that copy too from then on (`take_along`).
- **Typing in a window that is still open on it** begins another draft with what is typed. That is
  so for a second window on the same Message too. So nothing changes what goes out, and nothing
  typed is lost. The app closes the window, so this is only for what comes too late.

**The last save's result** says which draft the `send` is for:

- **With `saved_as` since another Device `changed` the draft,** the `send` goes to the copy. That is
  saved once more first, with a `Message-ID` of its own: if both drafts are sent, a mail server that
  gets both could otherwise drop one as a repeat.
- **With `saved_as` since the draft was `sent`,** the message has gone already, from another Device.
  The `send` is dropped (`SentElsewhere`), the copy stays a draft, and the person is told.
- **With `saved_as` since the draft was `deleted` for good,** whoever did that may not want it sent.
  So the `send` is dropped too (`DeletedElsewhere`), and the person can send the copy if they still
  mean to. The app says the same as after `draft-changed`. Only one that was tried before a restore
  goes on, since it may have gone already.
- **If the store knew that the draft had gone** as the person pressed Send, as when they had deleted
  it here with its window open, they mean to send it, so `deleted` doesn't stop it and the `send`
  goes to the copy. But the store can't tell whether another Device had sent the draft before it
  went, and only the server can. So the last save always goes first, under the ID the draft had, and
  `sent` still drops the `send`. `knew_gone` in `outbox_drafts` notes what the store knew. It is for
  that draft alone, not for the copy. The store knows nothing of a Mailbox that has yet to sync
  since it returned. And the note is cleared as a Resync into another History ends, since the
  restored server may have forgotten that the draft was sent. Then `deleted` stops the `send`, and
  the person is asked.
- **If the save is rejected,** the `send` is dropped with it, and the person is told once, of that.

**A `send` that is given up** always leaves a draft. Its row in `drafts` stays until the answer to
the `send` has synced, and `dropped_actions` names that row, so the app can open it. Sending that
draft again takes it off the list.

- After `already-sent` and `draft-changed`, the text is saved as a new draft with another
  `Message-ID`. The Flags set on it as it waited go with it.
- After any other rejection, one it doesn't know included, the draft is where it was. The same goes
  for one that has waited over 90 days.
- Another Device may have changed, sent or deleted the draft, as when the Mac was away for those 90
  days. So the text is then saved again as it is, under the ID it had. The server does nothing if it
  still has that text, in Drafts, in Trash or under Sent, and otherwise keeps it as a draft beside
  the other. This isn't needed after a rejection, since the server has just looked at the draft, but
  for a `send` first tried before a restore: then it doesn't look.
- If the Mailbox has gone, the text stays here, as for [any draft](#drafts). Should the Mailbox
  return, it is saved again under the ID it had, at the next launch if not before, though the server
  had it when the Mailbox went: another Device may have changed or deleted the draft since.
- If a later save of the text is answered with `sent`, the notice says that from then on, whatever
  it said before. The text is a draft of its own by then, so sending it asks first, on any Mac.
- However it was given up, a yes to sending a message twice holds, and no Mac asks about that draft
  again.
- One that has waited over 90 days is given up before anything else is sent, in the pass and in
  `sync/uploads.rs` alike, since the server need not know by then that it took it. An upload, a
  refresh of the tokens or a Mac that sleeps can come after that. So `act`, which posts every
  Action, has the age asked again right before each try of the request.

A draft gets another ID only once the server has said what became of the first, or when something is
typed after it was sent from here. A new one before that could send the message twice.

**After a restore of the server,** one that had been tried goes again with the `first_tried_in` it
had, and the server makes the sent Message with a Delivery that a person settles. The result can say
in `saved_as` that this is another Message than the draft. That is no conflict: no other draft is
made. One that had never been tried can't have gone. If the restore lost its draft, that is saved
again, and then it is sent. A save of it that was already waiting becomes one from nothing, as said
under [Drafts](#drafts), so it isn't taken for one of a draft that somebody deleted.

`crates/engine/tests/sending.rs` tests this against `FakeServer`, which counts what goes out. One
test has a `send` wait while other Devices change and delete its draft, the server is restored, the
Mac sleeps for months, and the network fails, at random. `POSTHOUSE_SEND_SEEDS=0..10000` runs more
of it. The random tests of drafts send too. They check that nothing goes out twice, without anyone
sending it or after another Device deleted it, and that whatever isn't sent is a draft that somebody
is told of.

## Sync

The sync client keeps the store up to date with the server, as the
[sync protocol](specs/sync-protocol.md) says. The code is in
`crates/engine/src/sync.rs`, `crates/engine/src/sync/`, `engine.rs`,
`auth.rs` and `log.rs`.

### Signing in

`Auth` signs in before there is an engine. It never keeps the tokens.

- `passkey_begin()` returns the WebAuthn options the system's passkey sheet
  needs. `Auth` remembers the challenge.
- `passkey_finish(assertion, device)` answers that challenge, and
  `sign_in_password(address, password, device)` signs in with a password.
  Each returns a token pair, which the app keeps in the Keychain.
- A wrong password or passkey fails with `SignedOut`.
- A sign-in refused for too many tries (`429`) fails with
  `TryLater { retry_at }`, from the server's `Retry-After`, or a minute from
  now without one.
- `Auth` keeps the challenge until the server accepts or refuses it, so a
  `passkey_finish` that got no answer can be tried again.
- `kept_store(data_dir, tokens)` says whose store an earlier sign-in left
  there. The app calls it before it keeps the tokens or opens an engine. It
  fetches `/v1/me` and names the User and the server's History, as `signed_in`,
  in each answer:
  - `Usable`: the store is this User's, or was empty or missing. A store with
    no Mailboxes is anyone's, unless it has text typed into a draft that may be
    nowhere else: it was never saved, or the server has been restored since it
    had it.
  - `SomeoneElses`: it is another User's, with its Mailboxes' primary
    addresses. There are none if only such text is left.
  - `Unreadable`: there is a store, but it can't be read, or doesn't say whose
    it is. A store that is locked is waited for first, for up to 5 seconds a
    step. It may read next time, so the app must not take it for anyone's.

  A store from before `last_me` is the User's only if `/v1/me` lists every
  Mailbox in it, and then the check records them as its User. Otherwise it is
  `Unreadable`.
- `sign_out(tokens)` signs out a Device that never opened an engine, such as
  when the person decides to keep someone else's store.

### Opening the engine

```rust
let engine = Engine::open(config, tokens, token_store, observer, logger)?;
engine.start();
```

- `EngineConfig` names the engine's data directory, the server's URL and
  the app's version.
- The store is `store.sqlite` in that directory. Bodies go in its
  `bodies/` folder (see [Bodies](#bodies)).
- A store from a newer engine fails with `StoreTooNew`. Nothing in the data
  directory changes.
- After a sign-in, `EngineConfig::signed_in` is the User and History
  `kept_store` named.
  `Engine::open` then checks the store again as it opens it, since it may have
  changed. One that can't be read, or has mail and isn't that User's, fails
  with `StoreNotConfirmed`, and nothing is deleted. At launch `signed_in` is
  `None`, because the tokens were kept with the store.
- Any store it does open after a sign-in, new ones included, is told that User
  and History before `open` returns. The app removes any older token pair first,
  and keeps the new one last. So the pair kept is always from the History the
  store names, even if the app quits part-way. A server restored before the first
  sync then answers `sign-in-again`, and the store is kept. Each Mailbox still
  keeps the History it was synced in, so a changed History still means a Resync.
- The engine runs on its own tokio runtime, shared by every engine and
  `Auth`.
- Its calls that wait, such as `sign_out()` and `stop()`, are `async`. They
  run on that runtime whatever calls them.
- Dropping the `Engine` stops its loop, which exits at its next check.
  Until then it calls the observer no more and deletes nothing.

Every request carries `Posthouse-App`, such as `mac 1.4.0 (212)`, made from
`AppVersion`. Requests go through the `Transport` trait.
`ReqwestTransport` sends them over HTTPS with rustls and the platform's
certificate verifier. It asks for answers compressed with gzip or zstd.

The server's URL must be `https`, so no password or token goes in clear.
`ReqwestTransport::new` refuses any other URL, except `http` to a loopback
host (`localhost`, `127.0.0.1` or `::1`), which the local stack and the
tests use.

### Tokens

- **Every new pair goes to `TokenStore::save` before the engine uses it.**
  The app must keep it before returning: the old refresh token stops
  working.
- **A save that fails returns `TokenSaveError`**, such as while the
  Keychain is locked. The engine still uses the new pair, because the
  server has already taken the old refresh token. It logs one warning with
  the error's reason, which must not hold the tokens, and offers the pair
  again before each request it sends, unless a save is already on its way,
  every 30 seconds while it runs, even after a restart, and once more when
  it has stopped. A refresh in the meantime replaces the unsaved
  pair, and the newer pair is the one saved. Saves happen one at a time,
  so an older pair never lands after a newer one. If the app quits before
  a save works, its next launch sends a used refresh token and the server
  revokes the Device. The Keychain class the apps use should keep saves
  from failing while the engine runs
  ([ADR 0023](adr/0023-tokens-in-the-keychain-after-first-unlock.md)).
- **A few minutes early.** Before each request, the engine refreshes if the
  access token expires within five minutes.
- **After a `401 unauthorized`**, it refreshes and retries the request once.
- **A refresh is never cut off,** whatever asked for it: it goes on as a task of its
  own when a download is cancelled or its caller dropped, and `stop()` waits for it. An answer that
  nobody took would leave the app with a token the server has let go of.
- **One refresh at a time.** A caller that finds a refresh on its way waits
  for it. If it got a new pair, the caller uses it. If it failed, such as
  with a `429`, the caller fails the same way and sends no refresh of its
  own. A caller whose token has already been
  replaced doesn't refresh again.
- **Clock skew.** The engine measures the time a pair has left once, when it
  arrives, and never counts more than an hour, the lifetime the server
  issues. If the expiry looks past or under five minutes away, or can't be
  read, the Device's clock is taken to be wrong, and the token gets an hour
  from its arrival.
  A token that really has expired gets a `401`, and the engine refreshes.
- **Each refresh names the History** in the last `/v1/me`, which the store
  keeps. A restored server then knows that it lost the token, and answers
  `sign-in-again` rather than `device-revoked`. A store that has never heard one,
  such as a new one at a launch, names none, and the server then answers
  `device-revoked` either way. The engine takes that as `sign-in-again`, and keeps
  the store
  ([ADR 0030](adr/0030-keep-a-store-that-wont-open-or-has-no-history.md)).
- A refresh that gets no answer leaves the pair as it was, so the next try
  sends the same refresh token, as the spec's retry rule expects.
- **A refresh times out after 15 seconds, not the usual 60, and with no
  answer it is sent again at once.** The server may have used the token
  even though its answer was lost, and it accepts that token again only
  for 60 seconds. A later retry would revoke the Device, so both tries must
  reach the server well inside that.

### The loop

- `start()` runs the loop and opens the [live connection](#live). The loop
  waits up to 2 seconds for the connection to open or fail. Then it fetches
  `/v1/me` once and syncs each Mailbox the store is behind on, all at once.
  Then it waits until something wakes it. It doesn't poll; the live
  connection wakes it.
- A Mailbox is behind when `/v1/me` gives it a version other than the
  store's synced version, when it has never had a first sync, or when anything
  waits in its outbox. It is also
  behind when `/v1/me` names a History other than the one it was synced in,
  which means a server restore: the changes call answers `410` and the Mailbox
  resyncs.
- A wake cuts a wait short only if it came after the pass that failed. The
  start's own wake can't cut a `Retry-After` short.
- `sync_now()` and `network_changed()` sync every Mailbox now, and reset
  the backoff.
- `woke()` says the Mac woke from sleep. A wait counts time on tokio's
  clock, which stops while the Mac sleeps, but the `retry_at` in the
  status is wall-clock time. So `woke()` checks the wall clock: a retry
  whose `retry_at` passed while asleep happens at once, and any other ends
  at its `retry_at`, never later than it would have. A wake that comes
  just before a wait begins is kept for it. The live connection's wait to
  reconnect and the hold on body downloads follow `woke()` the same way,
  and an open live socket must answer a ping (see [Live](#live)).
- `refresh_mailboxes()` fetches `/v1/me` again, then syncs every Mailbox.
- A Mailbox whose sync fails is synced again on the next pass, after the
  backoff.
- `stop()` cuts off every request that syncing has under way, and returns once the
  loop has ended. Only a refresh of the tokens is waited for, since losing its answer could
  sign the Device out. That is safe for Actions too: the server answers one sent again
  with its first result. A second
  `stop()` meanwhile waits too. A `start()` meanwhile starts a new loop once
  the old one has exited, so two loops never share the store.

### Mailboxes

- **Whose store it is.** Each `/v1/me` records its User and History. If the User
  isn't the store's, the engine writes nothing and signs out with
  `SignInAgain`, keeping the store.
- **`/v1/me`** runs at start, each time the live connection opens, on a
  `me` Nudge, on `refresh_mailboxes()`, and after a `404 not-found` for a
  Mailbox. Each Mailbox listed is kept. One gone from
  the list is removed from the store, and its Views are named in
  `views_changed`. A new one has no synced version, so it gets a first sync.
- **First sync.** The Labels and the version `V`, then the Messages page by
  page, then changes since `V`. `V` and its History are saved with the last
  page of Messages, in the same write. A first sync stopped part-way starts
  again from the start.
- **A first sync replaces what the store holds.** The server's copy of each
  Label and Message wins, whatever its version, since rows from a first
  sync that stopped, or from before a server restore, can't be trusted. The
  last page also removes every Message and Label the listing didn't return.
  Bodies no Message refers to any more are deleted once the pass ends.
- **Changes** since the synced version, page by page. The new version is
  saved with the last page, so a sync stopped part-way starts again from the
  old version.
- **Resync.** `410 changes-expired` runs a first sync again, and so does a
  synced version with no History, left by an older engine. If the changes
  that end it have expired too, it runs once more. If those expire as well,
  the status is `Failing` and the loop waits as for a `5xx`.
- Each Mailbox syncs on its own. One failing doesn't stop the others.

### Errors and backoff

The engine acts on each problem's `type`:

| Answer | What the loop does |
| --- | --- |
| No answer, `5xx` | Waits, doubling from 1 second to 5 minutes; status `Offline` |
| `429`, `503` | Waits for `Retry-After`, or as above; status `Offline` |
| `401 unauthorized` | Refreshes and retries once |
| `401 device-revoked` | Signs out and deletes the data directory, as below |
| `401 device-revoked`, when the refresh named no History | Signs out and keeps the data directory, as below |
| `401 sign-in-again`, or a refresh refused with no reason | Signs out and keeps the data directory, as below |
| `404 not-found` | Fetches `/v1/me`, and waits as above |
| `410 changes-expired` | Runs a Resync, at most twice in a row |
| `426` | Status `UpgradeRequired`; waits until woken |
| `429` on a sign-in | `Auth` fails with `TryLater { retry_at }` |
| `400`, an unreadable answer | Logs an error; status `Failing`; waits until woken |

The live connection tries more often than this while the server can't be reached: see
[Live](#live).

Each backoff wait is shortened by up to half at random, so Devices don't
retry in step. `Retry-After` is followed as given, up to a day. A longer
value counts as a day. When several Mailboxes fail in one pass, the loop
waits at least the longest `Retry-After` any of them got.

### What the app hears

The `Observer` hears:

- `views_changed(views)`: the Views a write changed. The store works them
  out from each Thread a write touched, the Views it was in before and after,
  so a Thread whose row changes is named in every View that shows it. A page
  that changes nothing names none.
- `status(status)`: `Idle`, `Syncing`, `Connecting`, `Offline { retry_at }`,
  `DraftsWaiting { retry_at }`, `UpgradeRequired` or `Failing { reason }`.
  `DraftsWaiting` is for when only the save of a draft fails: mail and every
  other change still sync, so it isn't `Offline`. The same status isn't told twice in a row.
- **`Idle` means that new mail would be heard of.** When all is synced but the
  [live connection](#live) has been down for 2 seconds, the status is `Connecting`, or `Offline` with
  the time of the next try once neither a try nor the last request has reached the server. Some
  networks block only WebSockets, so if no request has ended since the connection went down, the
  engine makes one, a `GET /v1/me` that it gives 5 seconds. While requests are answered, it stays
  `Connecting`.
  `Idle` comes back once the connection is open and the sync that follows has worked. Every other
  status is shown whatever the live connection does. A `Transport` with no live connection has
  `Idle` as soon as all is synced. The code is in `crates/engine/src/status.rs`.
- `uploads_changed()`: a [large upload](#uploading-a-large-draft) got further, or ended.
- `downloads_changed()`: the download of an [attachment](#attachments-of-a-message) began, got
  further or ended.
- `actions_dropped()`: the [outbox](#the-outbox) gave up an Action.
- `signed_out(reason)`, as below.

Calls fail with one `EngineError`: `Offline`, `SignedOut`,
`UpgradeRequired`, `NotFound`, `TryLater { retry_at }`, `StoreTooNew`,
`StoreNotConfirmed` or `Bug`. Those for drafts also fail as [Drafts](#drafts) and
[Sending](#sending) say, and those for attachments with `DiskFull` or `Cancelled`. Problems in the background loop only change the status.

### Signing out

`sign_out()` stops the loop, then sends `POST /v1/auth/sign-out`, so a
request already on its way can't come back `device-revoked`. Then, as on
`device-revoked`, the engine closes the store, deletes its data directory
and calls `signed_out`. The app deletes the tokens.

- With no answer, or a busy server (`429`, `5xx`), `sign_out()` fails with
  `Offline`, keeps everything and starts the loop again, so the person can
  try again.
- Any other answer, such as `426`, `404` or `400`, still signs out here:
  the server will never accept it from this app.
- `signed_out` is called only once the data directory is gone. If it won't
  delete, `sign_out()` fails with `Bug`, and the next call tries the delete
  again without asking the server. After a `device-revoked`, the status
  says `Failing` and the app calls `sign_out()` to try again.
- **`DeviceRevoked { lost }`** says how many unsent Actions went with the store. The
  engine counts them as it closes the store, before the delete. `lost` is `None`,
  for "some may have", if the count fails, or if an Action was still on its way
  into the outbox: the engine doesn't wait to see whether it got there. Neither
  stops the delete. If the directory won't delete, the next `sign_out()` gives the
  first try's count, since the store has closed. The count includes Actions that the
  server applied but whose answer never came, so it is the most that can be lost.
- **The count is on the disk before the delete begins,** unless it is 0, in
  `<data directory>.lost-changes`, beside the directory. `lost_changes.rs` owns the
  file, which holds a number, or `some`, and nothing about the mail. If it can't be
  written, the engine logs that and deletes all the same. A person's own
  `sign_out()` writes none. If the app quits before the delete ends, the next launch
  may count the same store again, or a new one with nothing in it. So the larger
  count stands, the two are never added, and `some` stays `some`. If that launch
  ends in `SignInAgain` with Actions still in the store, nothing was lost after all,
  and the file goes. The app forgets it once someone has signed in again, or at the
  first `Idle` of a launch that finds one, if it quit before it could.
- `stop()` waits for a delete that has begun, so quitting doesn't cut it short.
- Once the request is sent, it and what follows run as one task. If the
  app stops waiting on `sign_out()`, the sign-out still finishes: the data
  directory goes and `signed_out` is called, or with no answer the loop
  starts again.
- **On `sign-in-again`** the server was restored from a backup, and the store may
  hold work that exists nowhere else. A `device-revoked` to a refresh that named
  no History may mean the same, and is treated the same. The engine stops, closes
  the store and calls `signed_out(SignInAgain)`, and deletes nothing. From then on
  it never touches the directory and saves no token pair, not even one from a
  refresh still on its way, and even if the app still holds the engine, since the next
  sign-in may open a new engine there. `start()` does
  nothing, and `sign_out()` fails with `SignedOut`.
- If the person has already asked to sign out, a `sign-in-again` still deletes
  the data directory, unless the sign-out gets no answer. Then the
  `sign-in-again` takes effect after all: the data is kept, `signed_out` says
  `SignInAgain`, and `sign_out()` fails with `SignedOut`.
- Sign-out deletes the store's files even while the app holds a store
  handle, so the app must drop its handles on `signed_out`.

### Logs

The engine logs through `tracing`, to a subscriber of its own. Warnings and
errors go to the app's `Logger`, for Sentry. Other crates' events reach the
`Logger` only as warnings and errors, since their debug and trace events
can carry mail content or tokens: html5ever traces the HTML it parses. The
network, TLS and database crates are listed, so their detail reaches the
`Logger` at its level: reqwest, hyper, hyper_util, h2, rustls and rusqlite.
tungstenite's events never do, at any level: its handshake trace holds the
`Authorization` header. A `log` record passed on to `tracing` is matched by
its own target, and its line keeps only `log.target` of the fields the
bridge adds. Logs carry IDs, versions,
statuses and problem types only. They never carry mail content, addresses,
subjects or tokens: a problem's `detail` isn't logged, an answer the engine
can't read is reported by where it failed, and the token pair's `Debug`
hides its tokens.

### Testing

The tests in `crates/engine/tests/sync.rs` and `tests/snapshot.rs` run the engine against
`FakeServer`, in `tests/support/`, an in-memory server built on the protocol
types. They run on tokio's paused clock, with no jitter, so a wait of 30
seconds is exactly 30 seconds. `WallClock`, in `tests/support/`, gives the
engine a wall clock that follows tokio's, so a test can move it on as a
sleep does, or set it back; the sync, live and prefetch tests use it.
`Engine::open_with` takes these seams: the transport, the runtime, the
jitter, the wall clock and the log level.

## Bodies

A Message's body is its raw message, downloaded once and cached on the
device by content hash. The code is `crates/engine/src/bodies.rs` and
`crates/engine/src/store/bodies.rs`.

**Calling it.**

- `body(mailbox_id, message_id, allow_remote)` returns a `Body`: the sanitiser's `html`
  and `has_remote_content`. It downloads the raw message first if it isn't
  cached, parses it with `mime`, and sanitises its HTML part, or its text if
  it has no HTML.
- `part(mailbox_id, message_id, part)` returns a `Part`: one MIME part, such as `1.2`,
  decoded, with its `content_type` and `charset`. It is the engine's side of
  the web view's `posthouse-part:` scheme. It reads only the cached raw
  message of the Message named, so a URL can't reach another Message's
  parts or start a download. The app calls `body()` first, which caches it.
- Both fail with `NotFound` for an unknown Message or part. `part()` also
  fails with `NotFound` when the raw message isn't cached. `body()` fails
  with `Offline` when it isn't cached and the server can't be reached. A
  cached body needs no network.
- A download that gets `device-revoked` or `sign-in-again` signs out as the
  loop does, even while the loop is stopped or idle, and `signed_out` is
  called. The call fails with `SignedOut`.
- A Message is named by its Mailbox and its ID
  ([ADR 0012](adr/0012-mailbox-scoped-keys.md)). A Device chooses the ID of a
  draft, so two Mailboxes can hold the same one. Files are named by content, so
  those are shared.
- A [draft](#drafts) written here is read from the store, not a file.

**Large attachments.** Opening a Message whose attachments hold more than 1 MiB together downloads
it without what they hold, from `raw/{hash}/body` ([sync spec, section
7](specs/sync-protocol.md#7-bodies-and-uploads)), and so does prefetch. Its file ends in `.shown`,
and `is_whole` in `bodies` is 0. It can't be checked against the hash, so it goes on after a cut only
if the server gives the same `ETag`, which is in a `.tag` file beside the `.part` one. Opening such a
Message as a draft downloads the whole, which takes its place. So does showing it, if its text has a
picture that the server listed as an attachment, since ingest reads a `cid:` less loosely than the
sanitiser. Offline, the text shows without the picture. A server from before this answers `404`, and
then the whole is downloaded.

**`content_ids`.** `mime::body(raw)` gives the body and a map from each
part's Content-ID, in lower case without angle brackets, to its part
number. The engine passes that map to the sanitiser as `content_ids`, so
`cid:` images become `posthouse-part:` URLs that `part()` serves.

**Files.**

- Raw messages are files in `<data_dir>/bodies/`, each named by its
  SHA-256 in hex. The store's `bodies` table lists the hashes whose files
  are complete.
- A download writes `<hash>.part`, hashing as it writes, and renames it to
  `<hash>` only once the hash matches. Bytes that don't match are deleted,
  and `body()` fails with `Bug`; the next call downloads again. A cut-off
  download never looks complete.
- A download cut off keeps its `.part` file. The next one asks for the rest
  with `Range` and `If-Range`, and appends a `206`. A `200` starts the file
  again from the first byte.
- The file is flushed and synced before its rename, and a write that failed
  fails the download.
- Once the engine is dropped or signed out, a download touches no file: it
  creates, writes, renames and deletes nothing, and records nothing. A new
  engine may be using the same folder. A download holds the store only to
  record its file, so sign-out closes the store before deleting it.
- Two calls for the same hash share one download. It runs as its own task,
  so it finishes even if its callers stop waiting.
- A file the store lists but which is missing is downloaded again.
- Downloads may take 10 minutes, not the usual 60 seconds; a longer one is
  cut off and resumes.

**Prefetch.**

- After each pass in which every Mailbox synced, the engine queues the
  bodies not yet cached of Messages received in the last 30 days, in
  Mailboxes whose first sync has finished, newest first.
- It downloads them two at a time.
- `body()` jumps the queue: its download starts at once, without waiting
  for one of the two slots, and its Message leaves the queue.
- Prefetch pauses while the loop backs off, and goes on after the next
  pass that syncs every Mailbox. So does a download of its own that fails
  in a way the loop deals with, such as a revoked Device.
- A download of its own that gets a busy server waits for its
  `Retry-After`, even if a pass syncs every Mailbox sooner. One that gets
  no answer, or a busy server with no `Retry-After`, backs off as the loop
  does: from 1 second, doubling, up to 5 minutes. A success resets it.
  Prefetch then goes on by itself, and a cut-off download resumes with
  `Range`. Either way the body goes back at the front of the queue.
- A body the server doesn't have (`404`), or whose bytes don't match when
  downloaded from the start, isn't prefetched again until the engine is
  opened again. `body()` still tries.
- After any other failure, such as a `416` for a resume, a resume whose
  bytes don't match, or a full disk, the
  body is queued again on the next pass that syncs every Mailbox, and
  downloads from the start if its `.part` file was deleted.
- `stop()` empties the queue. Dropping the engine or signing out stops
  prefetch, and downloads on their way keep nothing.

**Deleting.** After each pass in which every Mailbox synced, files no
Message in the store refers to are deleted. That covers a Resync, a
Mailbox's removal and a deletion. Each such pass also deletes the `.part`
files no Message refers to, such as one cut off whose Message was then
deleted. The first such pass after opening checks every file in the folder,
for those a crash or an older store left. The `.part` file of a download on
its way is never deleted, and that of a Message still in the store is kept
to resume. A download that ends once no Message refers to it, whether it was
finished or cut off, keeps nothing: the write that would record the file
looks first, and deletes it there. So it is gone without another pass, and
`body()` answers `NotFound`. If the same raw message is wanted again by then,
it is downloaded again. Sign-out deletes the whole data directory.

**Testing.** `crates/engine/tests/bodies.rs` and `tests/body_files.rs` run
against `FakeServer`, which serves raw messages with `Range`, can serve
bytes that don't match, hold a download, cut one off, or go offline.

## Attachments of a Message

A Message's `attachments` say what each is called, its type and its size. What it holds is had by
itself. The code is `crates/engine/src/attachments.rs`, and `downloads.rs` for each download.

- **Getting one.** `copy_attachment(id, to)` copies what it holds to `to`, where there must be nothing
  yet. The `id` has the Message's `raw` as well as the part, since a draft's parts are numbered anew
  each time it is saved. If the Message has another by now, it fails with `NotFound`. So the app has a file of its own, and nothing done to that changes what
  the engine keeps. On the Mac's own disk the two share their space.
- **Where it comes from.** The raw message, if the whole of it is here, as that of a draft written
  here is, with its own files. Otherwise the part is downloaded from `raw/{hash}/parts/{part}`, and
  only then. Opening a Message never asks for one.
- **From a raw message** it is read a piece at a time (`crates/engine/src/whole.rs`), so what an
  attachment holds is never all in memory. `mime`'s `Skim` finds the part, keeping only the ends of
  each, and `SpanDecoder` decodes it. If what comes isn't as large as the server said, the part is
  laid out oddly, and only then is the whole message read at once.
- **What is kept** is in `downloads/`, in a file named by the raw message's hash and the part. Up to
  500 MB is kept. When there is more, what was used longest ago goes, partial files with the rest,
  and never one in use or on its way. A file's modification time says when it was used.
- **Deleting.** After each pass in which every Mailbox synced, each file goes whose raw message no
  Message refers to any more, as bodies do. So does what a download leaves, however it ended, for
  a Message deleted meanwhile. Sign-out deletes the whole data directory.
- **Going on.** A download is written to a `.part` file as it comes, never held in memory, and one
  that is cut off, even by a restart, goes on from there while the server gives the same `ETag`. One
  that has begun tries again by itself, 5 times in a row at the most with no more of it coming, each
  after a longer wait. A change of network, or the Mac waking, ends the wait. After 30 seconds with
  nothing coming, the connection counts as lost. One that gets no answer to begin with fails at once.
- **Sharing.** Everyone who asks for one while it downloads shares that download.
- **Cancelling.** `cancel_attachment` stops it, and whoever waits for it hears `Cancelled`. What
  came stays for the next time. If two Messages have the same raw message, the other's goes on.
- **Progress.** `attachment_downloads()` says how far each is, and whether it waits for the
  connection. The observer hears `downloads_changed` for each hundredth, or 64 KiB if that is more.
  `attachments_here(mailbox, message, raw)` says which can be had without the network.
- **Failing.** `Offline`, also when the server is busy; `NotFound` if the Message or the part has
  gone; `DiskFull`; `UpgradeRequired`; `SignedOut`; and `Bug` for anything else the server refuses.
- **Names.** Neither the logs nor any error says what an attachment is called or where it was copied.

`crates/engine/tests/attachments.rs` tests this against `FakeServer`.

## Live

While the loop runs, the engine keeps one WebSocket open to `/v1/live`, as
section 8 of the [sync protocol](specs/sync-protocol.md#8-nudges) says. Its
Nudges wake the loop. The code is in `crates/engine/src/sync/live.rs`.

- **Opening.** `start()` opens it beside the loop. It sends
  `Authorization: Bearer` with the current access token, and
  `Posthouse-App`.
- **Closing.** `stop()` and signing out send a Close, and wait up to 2
  seconds for it to go. When the server sends a Close, the engine sends
  its answer before it lets the socket go. Otherwise the engine sends only
  a ping after `woke()`, below.
- **Every open fetches `/v1/me`** and syncs each Mailbox that is behind, so a Nudge missed while it was closed doesn't
  matter. The first open after `start()` shares the start's `/v1/me`.
- **A `mailbox` Nudge** syncs that Mailbox only, if its version differs
  from the one the store has synced. At that version, it does nothing. For
  a Mailbox the store doesn't have, the loop fetches `/v1/me` first.
- **A `me` Nudge** fetches `/v1/me`, then syncs the Mailboxes that are
  behind.
- **A Nudge the engine can't read** is logged and ignored, since a later
  server may send new kinds.
- **Close `4001`**, or a `401` before the socket opens, refreshes the token
  through the one shared refresh, then reconnects at once. A `4001` on a socket
  that hasn't proved itself (below) backs off instead, as for other closes. If
  the Device was revoked, or must sign in again, the refresh fails, and the
  loop signs out once the live connection has closed, with no further request.
- **Close `1000`, `1001` or `1012`, or a lost connection**, reconnects after
  the backoff in [Errors and backoff](#errors-and-backoff): 1 second, then
  doubling. A `429` or `503` waits for its `Retry-After`.
- **While the server can't be reached**, with no answer or a `5xx` with no `Retry-After`, those waits
  double only up to 10 seconds for the first 10 minutes, then up to 1 minute. Nothing else says that
  the server is back, so this is how soon mail comes after an outage. The 10 minutes are by the wall
  clock, from when the connection was lost, or first couldn't open, until a socket proves itself
  (below). After any other failure, or a socket that didn't prove itself, the waits double up to 5
  minutes. Tries that are already 10 seconds or a minute apart don't count towards that doubling, nor
  do those that waited for a `Retry-After`.
- **A socket proves itself** when it hears a ping or a Nudge, or stays open
  for 30 seconds. Only that resets the backoff. A socket that opens and
  closes at once counts as a failed try, so it can't reconnect, and fetch
  `/v1/me`, in a tight loop.
- **75 seconds without hearing anything**, a ping included, reconnects. The
  server pings every 30 seconds, and reading the socket answers each ping.
- **After `woke()`, an open socket pings the server** and must get the
  pong within 10 seconds, or it reconnects. Those 75 seconds count time
  awake, so a socket the server dropped while the Mac slept would otherwise
  go unnoticed for that long. Only the pong to that ping counts, not a ping
  or Nudge the server sent before the sleep, nor the pong to an earlier
  wake's ping: each wake's ping carries its own number. A ping that can't
  be sent changes nothing, so a Close waiting to be read is still acted
  on. A socket that answers stays open.
- **`sync_now()` and `network_changed()`** cut short a wait to reconnect that
  is under way. They don't shorten a later wait, such as a `Retry-After`.
- **A stop never cuts a refresh short**, so a new pair always reaches the
  `TokenStore`.

`ReqwestTransport` opens it with `tokio-tungstenite`, through rustls with
aws-lc-rs and the platform's certificate verifier, as for requests. The URL
follows the server's URL as the URL parser reads it: `wss`, or `ws` to a
loopback host. A message may be at
most 64 KiB, and opening it may take 15 seconds. A `Transport` without a
live connection answers `Unavailable`, so its engine syncs only when asked.

### Testing

`tests/live.rs` drives the live connection through `FakeServer`, whose live
endpoint is off until a test calls `accept_live()`, so the other tests see
no live connection. A test can push Nudges, pings and close codes, break the
connection or drop it without a word, count the engine's pings, and see
when each socket opened and with which token. The tests
run on the paused clock, so 75 seconds of silence takes no time.

`crates/e2e` runs the engine against the real server, in-process on a
loopback port, with the local Postgres. It signs in with a password,
delivers a message through the ingest path, and waits for the Message to
reach the store through a Nudge.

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
| `allow_remote` | Whether remote images, stylesheets and fonts may load, for this open only. |
| `for_quote` | Whether it is to be sent on [in a reply](#what-is-quoted), and not shown. Then remote images keep their addresses as they are, and no `srcset` stays. |

**The document.** The sanitiser cleans the body as a fragment, then wraps it
in its own `<html>`, `<head>` and `<body>`. The first thing in `<head>` is a
CSP:

```
default-src 'none'; img-src posthouse-part: data:; style-src 'unsafe-inline'
```

With `allow_remote`, the CSP becomes:

```
default-src 'none'; img-src posthouse-part: data: https:; style-src 'unsafe-inline' https:; font-src https:
```

After the CSP come a tag that turns off DNS prefetching, a charset and a
`no-referrer` policy. The body's own `<html>`, `<head>`, `<meta>` and
`<title>` are removed, so a CSP of its own never comes first.

The source `<body>` tag's attributes go on the output `<body>`, so a
newsletter keeps its background. They are cleaned like any other
element's: `bgcolor`, `background` and `style` stay, and `onload` goes.

**What is kept.** The body is cleaned by `ammonia`, with its default
allow-list and what email layout needs: `<font>`, `<style>`, `<center>` and
the table attributes, `style`, `class` and `bgcolor` among them. Everything
else is removed, including:

- scripts, event handlers such as `onload`, and forms with all they hold;
- `<iframe>`, `<object>`, `<embed>`, `<base>`, `<meta>` and `<link>`,
  so a `<link rel=stylesheet>` never loads;
- `<title>`, `<noscript>`, `<textarea>` and `<select>`, with their text.

**Links.** A link keeps its target if it is `http:`, `https:`, `mailto:`,
`tel:` or a `#` within the body, such as `<a name="top">`. Any other target, such as `javascript:`,
`data:` or `cid:`, is removed and its text stays. Links get
`rel="noopener noreferrer"`. The app opens them in the browser.

**Images.** An image in `src`, `srcset` or `background` keeps a `http:` or
`https:` URL, a `data:image/` URL, or a `cid:` URL that is rewritten.
Anything else is removed, relative URLs among them, since they would
resolve against the app's own scheme. A URL starting `http:` or `//`
becomes `https:`, since the CSP only lets `https:` load.

When remote content is not allowed, `srcset` loses its remote candidates.
The web view then falls back to `src`, rather than pick an image that is
blocked. A `srcset` with nothing left is removed.

**`cid:` images.** `cid:logo@example.com` becomes
`posthouse-part://<message id>/<part>`, which the app's web view serves
through the engine. The Content-ID is matched after decoding `%` escapes,
and without angle brackets or case. A `cid:` with no part in `content_ids`
is removed.

The same goes for `url(cid:…)` in a `style` attribute or a `<style>`
element. One with no part becomes an empty `url()`. Nothing else in CSS is
rewritten. So a `posthouse-part:` URL can still come from the sender, and
the engine, when it serves one, should check it names the Message on show.

**Remote content.** The CSP blocks all remote content unless the open
allows it. When it is allowed, `https:` images, stylesheets and web fonts
load. A stylesheet can only come through `@import` in CSS, since `<link>`
is always removed. A `http:` URL in CSS is not rewritten, so it stays
blocked. Nor is a `//` URL in CSS, so it never loads.

The body has remote content when an image's `src`, `srcset` or
`background` is remote. It also has some when its CSS may ask for remote
content. That covers `style` attributes and `<style>` elements.

The CSS check is broad on purpose. It decodes CSS escapes first. Then any
`http:` or `https:` counts, and so does a `//` just after a `(` or a quote.
So it can say yes too often, for example for a `http:` URL that won't
load. It should never say no when the CSS does load something.

Links never count. Removed elements never count either.

**Stylesheets.** `<style>` elements are kept: much mail needs them. A
browser runs no script from CSS. Their `media` is kept too, so one for
printing isn't used on the screen. If it holds a character that no media
query needs, it becomes `not all`.

**Plain text.** A plain-text body is escaped, and kept in a
`white-space: pre-wrap` block, so its line breaks show. Its `http:` and
`https:` URLs and its email addresses become links, with the same `rel` as
in HTML. It gets the same document and CSP, and never has remote content.

## The Swift bridge

The apps reach the engine through `crates/bridge`, which holds every UniFFI
export. The engine itself has no UniFFI in it: its Rust API and tests stay
plain Rust. The bridge uses UniFFI's proc-macros, at a pinned version.

### What it exports

- `Auth` and `Engine`, as objects. `Engine` takes the engine's calls and its reads: `mailboxes()`,
  `labels(mailbox_id)`, `row_count(view)`, `rows(view, offset, limit)` and `thread(mailbox_id,
  thread_id)`, the Thread's Messages, with `unsent_actions()`, `dropped_actions()`, `draft_of()`,
  `draft_state()`, `outbox_position()` and `messages_now()`. The app reads through `Engine`, with no
  store object.
- `send_draft()`, `send_draft_again()` and `send_refusal()`, to [send a draft](#sending). `is_sending` on a row and on a
  Message says that it waits to be sent. A dropped `send` has `unsent`, with why it wasn't sent and
  the draft that has its text.
- `begin_reply()` and `can_reply_to_everyone()`, for [replies](#replies), and `begin_forward()`,
  for [forwarding](#forwarding). An `OpenDraft` has a `quote` if it is either. `beginnings()` and
  `cancel_beginning()` are for the wait before one begins, and `left_out` names the files that a
  forward was begun without, and why.
- `copy_attachment()`, `cancel_attachment()`, `attachment_downloads()` and `attachments_here()`, for
  the [attachments of a Message](#attachments-of-a-message). `has_attachments` on a row says that
  its Thread has any.
- `TokenStore`, `Observer` and `EngineLogger`, as traits the app implements.
  `TokenStore.save` throws a `TokenSaveError` when it can't keep a pair.
- Records for the token pair, Mailboxes, Labels (`MailLabel`), Views
  (`MailView`), rows, Messages, bodies and parts, and enums for the status,
  the sign-out reason and `EngineError`.
- Async calls, such as `body()` and `sign_out()`, are Swift `async`. UniFFI
  polls them from Swift, with no tokio runtime there, so each runs on the
  engine's runtime, as the engine's calls already do.

No exported name clashes with SwiftUI's, Foundation's or os's: a View is a
`MailView`, a Label a `MailLabel`, and the logger trait `EngineLogger`. A
Swift test file imports SwiftUI with the bindings to keep it so.

IDs cross as Foundation `UUID`s, through their strings, so a `MailView` the
app builds equals one `viewsChanged` reports, and no ID from Swift can fail
to parse. That includes the token pair's Device ID. Times cross as Swift
`Date`s, before 1970 too. A Message's `date` is `nil` only when its `Date`
header is missing or unreadable. The token pair's expiry times stay
strings: the app only keeps the pair and hands it back.

### Building it

`bin/build-bridge` compiles the bridge for macOS on Apple silicon
(`aarch64-apple-darwin`), generates the Swift bindings, and packs them into
`apple/Shared/PosthouseEngine.xcframework`. The generated Swift goes in
`apple/Shared/Sources/PosthouseEngine/`. Neither is committed, so run the
script before building `apple/Shared` or the app. `--debug` builds faster.
iOS and the simulator join in M4. `crates/bridge/uniffi.toml` names the
Swift module and maps IDs to `UUID`.

The bindings come from the bridge's own `uniffi-bindgen` binary, so its
version always matches the library's. `swift test` in `apple/Shared` runs
the Swift tests: one opens an engine and reads an empty View, one checks a
token pair prints neither token, and others check the token Keychain.

### How an app drives the engine

`PosthouseShared` wraps the bindings thinly and re-exports them, so an app
file needs only `import PosthouseShared`. `Engine.open` there takes
closures for the tokens and the logs, and returns the engine with its
`Observer` events as an `AsyncStream`. Its `TokenPair` prints only the
Device ID, never a token.

1. **Sign in.** Make an `Auth` with the server's URL and the app's version.
   Call `passkeyBegin()`, show the passkey sheet, then `passkeyFinish`, or
   call `signInPassword` with the Sign-in address. Call `TokenKeychain.delete`,
   so no older pair is left beside the store. Ask `keptStore` whose
   store is there. Unless it is `usable`, ask the person before deleting it.
2. **Open.** Call `Engine.open` with a data directory, the server's URL, the
   app's version, the `signedIn` that `keptStore` named and the token pair. It sends
   nothing yet. Then keep the pair with `TokenKeychain.save`. At launch, read
   the pair from there and name no User.
3. **Start.** Call `start()`. The engine syncs, and keeps the live
   connection open.
4. **Observe.** Read the event stream. Reload the Views in `viewsChanged`,
   show each `status`, and on `signedOut` call `TokenKeychain.delete` and
   show the sign-in screen. Save each pair `saveTokens` gets before
   returning, or throw if the Keychain refuses it: the engine offers the
   pair again. Report that error as an error too, not only as the engine's
   warning, so it reaches Sentry.
5. **Read.** Call `rowCount` and `rows` for the visible part of a View,
   `thread` for a Thread's Messages, and `body` and `part` for the reader.
   `copyAttachment` gives the app a file of its own for one attachment.
6. **Write.** Pick a new ID for a new draft, and for a reply or a forward call `beginReply` or
   `beginForward` with it, or call `openDraft` for one in Drafts. Call `writeDraft` as the person
   types, `attachFile` for each file, and `saveDraft` once they pause. `draftState` says how far it
   has got. `sendDraft` sends it, online or offline. Before quitting, call `finishSaves()`, then
   `stop()`. Every call that opens a Message or a draft names its Mailbox too, because two
   Mailboxes can hold the same ID.
7. **Sign out.** Call `signOut()`. The engine deletes its data and the
   stream hears `signedOut`. After `signedOut(.signInAgain)` the data is still
   there, so don't delete it.

```swift
let auth = try Auth(serverUrl: url, app: app)
let tokens = try await auth.signInPassword(
    signInAddress: address, password: password, device: device)
let keychain = TokenKeychain(accessGroup: group, serverURL: url)
try keychain.delete()
guard case .usable(let signedIn) = try await auth.keptStore(dataDir: dir, tokens: tokens)
else { return askAboutTheKeptMail() }

let (engine, events) = try Engine.open(
    config: EngineConfig(dataDir: dir, serverUrl: url, app: app, signedIn: signedIn),
    tokens: tokens,
    saveTokens: { pair in
        do { try keychain.save(pair) } catch { report(.error, "\(error)"); throw error }
    },
    log: { level, message in report(level, message) })
try keychain.save(tokens)
engine.start()
for await event in events {
    if case .viewsChanged(let views) = event { reload(views) }
}
```

Once a sign-in has ended, the sign-in screen says how many changes may not have
reached the server, and that any that didn't are lost. `Session` reads the count
from the [engine's file](#signing-out), through `lostChanges(dataDir:)`, whatever
reason `signedOut` gave: a launch with the tokens of a sign-in that had already
ended is told only to sign in again. It adds what the engine can't know:

- A change the person made that was refused because the sign-in had just ended
  makes the count unknown.
- If the server ended the sign-in while the person was signing out, it says nothing
  of a loss they had been warned of, and forgets it.
- Each launch says it again until someone signs in and the Keychain has kept their
  tokens. Only then is the count forgotten.

`SignInView` in `PosthouseShared` does step 1 for both apps: a passkey
first, then a Sign-in address and password. `Session` does the rest but
reading:

- **Launch.** `restore()` reads the pair and opens and starts the engine,
  or leaves the app signed out. With a pair, it first puts back a store that a
  delete moved aside from beside that pair, and didn't delete. With no pair, it
  puts nothing back, and any store there is kept for the next sign-in
  ([ADR 0027](adr/0027-keep-the-store-until-someone-says-otherwise.md)).
- **Sign-in.** `signIn(with:)` removes any older pair from the Keychain, puts back
  any store that a delete moved aside and didn't delete, asks `keptStore`, opens
  the engine for the User it names, keeps the new pair, then starts the engine. If
  the older pair won't go, the sign-in fails before the store is looked at. If the
  kept store is another User's, or can't be read, or stops reading before the engine opens,
  it sets `keptMail` and waits, with the pair in memory only. `SignInView` then
  asks, with Cancel as the button Return presses.
  `deleteKeptMailAndSignIn()` tries to open the store once more. If it opens for
  this User, the app uses it, and if a newer version has used it, the app says to
  update. If another copy of the app has moved it aside, it is put back and the
  sign-in fails, so that signing in again asks. None of these deletes anything.
  Otherwise it deletes that store and goes on. If the sign-in then fails, sign-in
  no longer says that the mail is kept. `cancelSignIn()` keeps the store,
  and signs the new Device out on the server.
  Signing in again checks the store again. If the server can't be reached to
  say who signed in, or the engine won't open for another reason, the sign-in
  fails. A sign-in never deletes a store without asking.
- **Open.** A store from a newer version is kept, with the token pair, and
  `state` is `needsUpdate`. `NeedsUpdateView` then says to update, and offers
  only to quit: there is no engine to sign out of.
- **A store that won't open at launch** is kept, with the token pair, and `state`
  is `mailWontOpen`. `MailWontOpenView` says so. `openMailAgain()` tries again with
  the same pair. `deleteMailAndSyncAgain()`, once the person has agreed, tries to
  open the store once more. If it opens, the app uses it, and if a newer version
  has used it, the app says to update. Neither deletes anything. Otherwise it
  deletes the data directory and opens a new store with the same pair. Both work
  away from the main actor, since a locked store is waited for and a large folder
  takes a while. The person can quit meanwhile. `mailRepair` says which is under
  way, `mailProblem` what went wrong last, and `lastFailedTry` when. The first
  failure is reported as an error, with no path in it, and a later one to open the
  same store as a warning. A delete that fails is an error, and so is a new store
  that won't open after one, and each time that a store won't go back. Once a
  delete has worked, that try and later ones put nothing back.
- **Deleting the data directory**, here or in a sign-in, waits for the launch's
  clean-up. It then renames the directory to end in `.deleting-` and an ID, which
  no other delete uses. The name also has the Device's ID when its tokens were
  beside the store, and `wal-` when the store was only a `-wal`. Then it deletes the
  store, then the rest. If the store won't go, everything is put back. If there is
  no directory to delete, and a store has been moved aside, it fails.
- **A renamed directory with a store in it** was never deleted, because the app
  quit first, or the store wouldn't go and nor would the directory go back. No
  launch deletes it. A sign-in puts back any, since the engine then opens it only
  for its own User. A launch or a try doesn't ask the server whose a store is, so
  it puts back only one named after its own Device. If it won't go back,
  `mailProblem` is `wontPutBack` or the sign-in fails, and no new store is made in
  its place. If there is another store in its place already, it is left where it
  is. If the folder can't be listed, that is reported as an error, and the app goes
  on, unless this run moved a store aside. With no store in it, it is only what a
  delete left, even if a `-wal` is left, and each launch tries to clear it.
- **Actions.** `actions` is a `MailActions`, which every change goes through. It
  makes them one at a time, in order, offers each one the person asked for to
  undo, and has VoiceOver say what it did. `move` archives a Thread, deletes it or
  one of its Messages, takes either out of Trash, or marks a Message as Junk or as not
  Junk. A command on a Thread is for one part of it, those in Trash, those in Junk or
  the rest, and `part` says which for a View. A move also puts one of the person's Labels
  on or takes it off, and `labelChoices` says which the part has. `makeLabel`,
  `renameLabel` and `deleteLabel` are for a Label itself. `canMove` says whether it can,
  and `isLeaving` whether a Thread is out of a View or about to be: a list still shows
  one that is being moved until it reloads. Both replay the moves asked for, undos
  included, over what the store holds. A Message that became Read by itself
  has nothing to undo. It takes none while signing out. Before quitting, stop the
  engine, then wait for its `finish()`. `droppedActions` are the
  changes given up, which `DroppedActionsView` explains.
- **Drafts.** A `DraftKeeper` for each open draft reads what has been typed, and calls `writeDraft`
  and `saveDraft` one at a time, in order. Its `finish()` does both at once, for a window that
  closes. It stays with the engine it began with, so its text never goes to the next sign-in.
  It saves four seconds after the last change, and a second later for each 250 KB of the message.
  `loss` compares what is on screen with what the engine has confirmed, and says what closing the
  window would lose. `isInTrash` makes the window read-only, once what was typed is saved.
- **Files.** `DraftKeeper` holds the draft's list of files. The app adds them with `attach`, which
  throws if one is refused, from work it gives to `add(by:)`. That work is done one piece at a time,
  in order, and closing, sending and quitting wait for all of it. `remove` and `restore` are for
  undo, and `forgetRemovedFiles` is for when the window has gone and nothing can be undone. Its
  `upload` is read again at each `uploadsChanged`.
- **Attachments of a Message.** `Reader.attachments` is a `MessageAttachments`, which says how each
  is getting on: here, not here, on its way or failed, and why. `get` downloads one if need be, and
  `cancel` stops that. `AttachmentName` says what one is called and what it opens as, whatever name
  and type its sender gave it.
- **Sending.** `DraftKeeper.send()` keeps what was last typed, then calls `sendDraft`. The window
  closes only once that has worked, so if it fails the text is still on screen. The keeper writes
  nothing after it, or closing the window would make the message a draft again. A bad address is
  named under its field. The Mac app asks once about an empty subject. If the engine says that the
  message [went already](#sending), it asks each time, and calls `sendDraftAgain` after a yes. It sends nothing while a word
  is still being composed, since that word isn't in the text yet.
- **A message that waits to be sent** says so in the list and the reader, and opens in the reader,
  not in a composer. Deleting it stops it, and if it is too late for that the app says so.
- **A message that wasn't sent** comes first in `DroppedActionsView`, with why, and with a button
  that opens the draft. The Mac app also asks for attention, since its window closed long before.
  One to [Suppressed addresses](sending-mail.md#suppressed-addresses) names the first three of them,
  or one if they are long.
  Its tooltip, which VoiceOver reads too, has up to 50. One past the Workspace's
  [daily limit](sending-mail.md#the-daily-limit) names the day and time from which it can be sent,
  by the Mac's own clock and time zone, and once that has come it says to send it now. If no day has
  room for it, it says to take people out instead. The bridge gives that time as
  `UnsentReason.dailyLimit(retryAt:)`. One from a Domain in review says that it can be sent once we
  have looked at the Domain, and one from a Domain that was refused says that the Domain can't send
  with Posthouse. Both are in Drafts, and both say to write to postmaster@posthouse.email from
  another account, since this one can't send. More than two notices, or two that together are too
  long for the smallest window, become one and a count. That says where to look for those it hides,
  and Sent first if any may have gone. Its tooltip has what they say.
- **Deleting for good** is `actions.deleteForever`, for Messages that `inTrash` gave as the question
  was put. `stillInTrash` says which are still so at the answer, and the engine has the last word:
  the app hears how many went, and says so if that isn't all. Each change that can be undone is a
  target of its own in the undo manager, so those for nothing but mail that has gone are taken out.
  The undo manager holds the target, so that a change is forgotten once it can't be undone. The app
  hears as each move or deletion settles, even one that changed nothing.
  `deleteEmptied` is for the window of a draft that was begun in it and closes empty.
- **Deleting an open draft** from the list or the reader goes by the draft, as from its window, and
  not by its Message: what was last typed is saved first. The other Messages of its Thread are moved
  as ever. If the list shows what another Device made of the draft, that alone is moved, and the
  window stays. So does a window whose draft another Device has replaced or deleted by the time that
  it would go to Trash.
- **Tokens.** It saves each refreshed pair, and reports a failed save as an
  error.
- **Sign-out.** The app asks about drafts whose text would be lost after it has counted what is
  unsent, and before it asks whether to sign out. The server can have ended the sign-in unheard, and
  then nothing is counted. `signOut()` asks the engine, once at a time. On `signedOut`
  it deletes the pair and returns to sign-in. After `signInAgain` the store
  stays, and sign-in says that the mail hasn't been deleted.
- **What it shows.** `state` is signed in, needing an update, unable to open the
  mail, or signed out, with one line when the Device was revoked or must sign in
  again, or the Keychain failed. `status` starts at `syncing` until the engine
  reports. The app reads through `engine`.
- **One sign-in per server.** The Keychain item and the engine's folder,
  `Application Support/Engine/<host>`, are named after the server's host,
  so a Debug build on the local server never shares a sign-in or mail
  with a Release build.

### The token Keychain

`TokenKeychain` in `PosthouseShared` keeps the token pair as one Keychain
item, as [ADR 0023](adr/0023-tokens-in-the-keychain-after-first-unlock.md)
decided:

- **Its class is `kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly`**, and
  on the Mac it is in the data protection keychain. It can be read once the
  device has been unlocked after a restart, while locked too, and it
  shouldn't travel to another device in a backup or a migration (#63
  checks).
- **It is in the keychain access group the app passes in**, team prefix
  included, so the iPhone's notification extension can read the access
  token. The app's `keychain-access-groups` entitlement must list it.
- **`save` updates the item in place**, with `SecItemUpdate`, and adds it
  with `SecItemAdd` only when there is none. It never deletes and adds
  again, which can fail with `errSecInteractionNotAllowed` while the device
  is locked.
- **`read` gives `nil` when there is no pair.** An item that isn't a pair,
  such as one an older build wrote differently, can never be used, so
  `read` removes it and gives `nil` too, and the app shows sign-in. Any
  other failure throws, so a Keychain that can't be read never looks like
  a Device with no tokens.
- **`delete` removes the item**, and with no item it does nothing.
- **A call that fails throws `TokenKeychainError`**, whose description
  names the call and the `OSStatus`, never a token. With this class a
  failure means something is misconfigured.

The tests replace the Security framework's four item calls with a fake. A
test binary has no entitlements, so the real data protection keychain
refuses it with `errSecMissingEntitlement`.
