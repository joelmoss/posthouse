# 0014. Verified is the floor

Accepted, 2026-12-03.

A Domain's Ownership record is needed only once. When a check finds it, the
Domain becomes Verified, and from then on the record can be removed without
changing anything. The daily recheck can move a Domain back from Receiving or
Sending-ready, but never below Verified. A proven Domain only goes back to
Unverified by hand.

Going back to Unverified would undo too much. The name would stop being
unique, so another Workspace could prove it and take it over. Mail would stop
being accepted for it. And after 14 days the clean-up for unproven sign-ups
would delete the Workspace with its Mailboxes and mail. A DNS edit by
someone tidying up old records shouldn't be able to set any of that off.

## Considered options

- **Keep requiring the record, and go back to Unverified when it is gone,**
  as Google Workspace does. That catches a domain that has changed owner, but
  a deleted TXT record, which is easy to remove by mistake, would put the
  Workspace's mail at risk.
- **Keep requiring the record, but only warn when it is gone.** This adds a
  state that changes nothing, and a warning about a record they don't need
  would only confuse people.

## Consequences

- When a domain changes owner, we don't notice it automatically. The new
  owner can't prove it on Posthouse while the old Workspace holds it, so the
  dispute is settled by hand. If its records stop pointing at us, the Domain
  still drops back to Verified: it can't send, and no mail reaches it once MX
  points elsewhere, though its Workspace keeps the name.
- The 14-day clean-up only ever removes Workspaces that never proved a
  Domain, so it can never delete mail.
