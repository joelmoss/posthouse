# 0028. An operator's action on a Delivery or a job is audited by code

Accepted, 2026-12-24. Supplements [ADR 0015](0015-audit-by-trigger.md).

The server's code may write the audit entry for an operator's own action on a
row of two tables that have no audit trigger:

- **A Delivery:** settling an uncertain one.
- **A job:** running a dead one again, or bringing its waiting retry forward.

The entry is written in the same transaction as the change, so neither is kept
without the other. It names the operator and their reason as the actor, and
holds nothing from mail: no address, subject or content.

Deliveries and jobs change constantly in routine work. A job is a new row, an
update for each failure, and a deletion. A Delivery changes state each time it
is tried. A trigger would record every one of those changes, and bury the few
that a person made. So `deliveries` and `jobs` stay on the list of exempt
tables, with that as the reason.

Every other row change is still recorded as ADR 0015 says, by trigger. This is
no way round it for another table: one that should be audited gets the trigger.

## Considered options

- **The trigger on both tables:** nothing could be missed, but the trail would
  be mostly routine work, and entries are kept for 12 months.
- **The trigger, writing only when the actor is an operator:** the trail would
  hold the right entries. But allowing a Workspace to send also changes every
  waiting Delivery and its job as that operator, so one action would write an
  entry for each. A trigger also refuses a write with no actor, and the workers
  and the clean-up would have to name one for changes nobody wants recorded.
- **No entry at all:** nobody could tell later who sent a message again, or
  why.

## Consequences

- **A missed call leaves no trace.** This is the fault ADR 0015 avoids, and
  here nothing but a test finds it. Each such action needs a test that its
  entry is written.
- **A change made by hand in `psql` to either table is not recorded,** and
  needs no actor.
