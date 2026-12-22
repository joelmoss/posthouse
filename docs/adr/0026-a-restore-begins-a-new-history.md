# 0026. A restore begins a new history

Accepted, 2026-12-22.

A database restored from a backup goes back to an earlier version of each
Mailbox, then uses the same version numbers again for other changes. A Device
that synced the lost changes can't tell from numbers alone. So every version
belongs to a history, named by a random ID the server gives out and the Device
sends back with its version. A Device in another history does a Resync.

The server finds out by itself. Postgres begins a new timeline at the end of
every recovery, so the `histories` table maps each timeline to its ID, and a
timeline with no row gets a new one. Nobody has to remember a step during a
restore, when steps are easiest to miss.

## Considered options

- **Compare version numbers only:** what we did first. It works only until the
  restored Mailbox catches up with the Device, and then goes wrong in silence.
- **Use the timeline number as the history:** two restores of one backup can
  both take the same number, if the first one's history file was never
  archived. The ID is random, so they still differ.
- **Change an ID by hand in the restore runbook:** simpler code, but a missed
  step brings the silent fault back.

## Consequences

- Promoting a standby also begins a new timeline, so every Device resyncs after
  a failover. Changes the standby hadn't received are lost, so it is right to.
- Moving to a new cluster, as a dump and reload or a major upgrade does, begins
  a new history too. The Resync is not needed then, but does no harm.
- Changing a database's rows by hand to undo mistakes begins no new history.
  Such a fix must go forward, with new versions, like any other write.
