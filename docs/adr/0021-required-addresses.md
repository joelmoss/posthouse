# 0021. `postmaster@` and `abuse@` are Required addresses

Accepted, 2026-12-04.

When a Domain becomes Verified, it gets two real Addresses: `postmaster@`
and `abuse@`. They deliver into the Mailbox of the Domain's oldest Address.
At sign-up, that Address is the person's Sign-in address. If the Domain has
no Address, they deliver into the Workspace's oldest Mailbox. A Workspace can
move them to any of its Mailboxes, but can't delete them. They go only when
their Domain goes.

If the Domain already has an Address with one of these names, that Address
becomes the Required address. It keeps its Mailbox, and no second Address is
made.

RFC 5321, section 4.5.1, says a server that takes mail for a domain must
accept mail to its postmaster. RFC 2142 asks for `abuse@` as well, and other
providers send their complaint reports there. These reports are about the
Workspace's own domain, so the Workspace is the one to read and act on them.
Making them real Addresses reuses the Address lookup and delivery that
already exist, so the socketmap and ingest need no special case.

## Considered options

- **A lookup rule.** The socketmap and ingest would treat `postmaster@` at a
  Verified Domain as known, and pick a Mailbox when the mail arrives. Every
  path that resolves an Address would need the same exception. The Workspace
  also couldn't see where the mail goes, or change it.
- **User roles.** A "postmaster" or "abuse" role on a User, given to the
  first User by default. Mail is delivered to Mailboxes, not Users, and a
  User can open several Mailboxes, so a role still wouldn't say where the
  mail lands. A shared Mailbox couldn't hold the job either. Roles in a
  Workspace are a separate decision, and mail delivery should not depend
  on them.
- **An inbox kept by Posthouse's staff.** Staff would read mail sent to a
  customer's domain, and they can't fix the customer's DNS anyway.
  Posthouse's own `postmaster@posthouse.email` and `abuse@posthouse.email`
  stay with staff.

## Consequences

- Other role names, such as `hostmaster@` and `webmaster@`, still get
  `550 5.1.1` unless a Workspace creates them.
- A Required address is never made a Mailbox's Primary address
  automatically. Otherwise it acts like any Address, so a Workspace can send
  from it once sending exists, for example to answer an abuse report.
- Required addresses are listed with the Workspace's Addresses, marked as
  required, and never count towards an Address limit or price.
- Deleting a Mailbox that holds a Required address is refused until the
  Required addresses are moved. Moving them automatically would send abuse
  reports somewhere no one chose.
