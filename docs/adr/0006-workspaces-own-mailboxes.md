# 0006. Workspaces own Domains and Mailboxes; Users join them

Accepted, 2026-12-02.

A Workspace owns Domains, Mailboxes and the bill. Users exist outside
Workspaces and can join several. Mailboxes belong to the Workspace, not to a
person: Users are given access to them, and a Mailbox stays with the Workspace
when a User leaves. Each Mailbox has a primary Address whose Domain is its
home; an Address delivers into exactly one Mailbox in its own Workspace.

The whole model is built into the database and sync protocol from M1, even
though M1 allows only one Workspace, Domain and Mailbox. Families and small
teams are expected early, and splitting a "one person owns everything" table
later would mean changing the protocol under live data.

## Considered options

- **One person, one account:** simplest, but shared Mailboxes, several Users
  per domain and one sign-in for home and work would each need a redesign.
- **Mailboxes owned by a Domain:** simple, but stops a business with two
  domains (`acme.com`, `acme.co.uk`) from feeding one Support Mailbox.
- **Mailboxes owned by a User:** matches a family's expectations but not a
  business's, which keeps a leaver's mail. Moving a Mailbox to another
  Workspace can be added later as a deliberate action.

"Account" is avoided as a term: it already means an email account at any
provider.
