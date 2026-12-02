# 0009. Changes return each object's latest state

Accepted, 2026-12-02.

A Mailbox's "change log" is a version stamp, not a history. Every Message and
Label records the Mailbox version at which it last changed, and deletions leave
a marker with the version of the deletion. "Changes since N" returns every
object whose version is above N, whole and in its current state, plus the
deletion markers above N. A Message changed five times while a device was away
reaches it once.

Nothing on a device needs the history: Actions from several devices are merged
on the server as they arrive ([ADR 0007](0007-a-change-log-per-mailbox.md)), so
a device only ever needs to know what is true now.

## Considered options

- **A log of operations** ("label X added to Message Y"), replayed in order by
  each device: more to store, slower for a device that has been away, and
  every operation type becomes part of the protocol for good.

## Consequences

- Catching up costs at most one record per changed object, however many times
  it changed.
- Deletion markers are the only history kept, and only for a limited time; a
  device further behind than that refetches the Mailbox's metadata in full.
