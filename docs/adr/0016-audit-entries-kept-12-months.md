# 0016. Audit entries are kept 12 months, past a deletion

Accepted, 2026-12-03.

Audit entries are kept for 12 months and then deleted. When a User or
Workspace is deleted, the entries about them stay until their 12 months are
up, even though everything else of theirs is deleted at once. The privacy
policy will say so.

An audit trail matters most after something has gone: a removed Address, a
sign-up that replaced another, a Workspace the clean-up deleted. Removing the
entries with the data would destroy the record exactly when it is needed.
Keeping security records for a limited time is a recognised reason to hold
personal data, but holding them indefinitely is not, so the trail has an end
date.

## Considered options

- **Delete the entries with the User or Workspace.** This is the simplest
  privacy story, but nothing is left to explain a deletion, including one
  made by someone who shouldn't have.
- **Keep them for good.** Every question could be answered, but we would
  keep personal data (addresses, IPs, user agents) with no end date, against
  the promise that people can delete their data.
- **A shorter period, such as 90 days.** Less to hold, but abuse and
  account-takeover questions often arrive months later.

## Consequences

- The server's database role can only add and read entries. Old entries are
  removed by dropping month partitions through a separate role that owns the
  audit table and does nothing else, so the server itself can't erase its
  own trail.
- A deleted User's addresses, IPs and user agents stay readable to us for up
  to 12 months after deletion.
