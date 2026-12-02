# 0012. Objects in a Mailbox are keyed by Mailbox and ID

Accepted, 2026-12-02.

Messages, Threads and Labels have the primary key `(mailbox_id, id)`, not
`id` alone, and deletion markers `(mailbox_id, kind, id)`; Workspaces, Users,
Domains, Addresses, Mailboxes and Devices keep a plain `id`. A Device may choose the ID of a Label
or draft it creates, so with a global key a Device could send an ID it had
seen in another Mailbox, and the collision would tell it that the ID exists
elsewhere. Keyed by Mailbox, IDs in one Mailbox can't touch another's.

## Consequences

- Every foreign key to an object in a Mailbox carries `mailbox_id`, so a
  Message can only refer to Labels and a Thread in its own Mailbox.
- Every query on these tables names the Mailbox, which the indexes lead with
  anyway.
