# 0025. Archive is a System label, which replaces Inbox

Accepted, 2026-12-22.

[ADR 0008](0008-labels-on-messages.md) left archiving open. Archiving a Thread
takes Inbox off the Messages that carry it and adds Archive, a sixth System
label. Archived mail then has a View of its own in the sidebar, like every
other Label's. Archiving is an ordinary Label change, so it works offline and
merges with other Devices' changes under the rules Labels already have.

## Considered options

- **Only remove Inbox, and add an All Mail list:** no new Label, but a View is
  one Label of one Mailbox, so the engine would need a second kind of list.
  Without that list, archived mail with no other Label would show nowhere, and
  search doesn't arrive until M5. Nothing would show archived mail alone.

## Consequences

- A Thread with an archived Message that gets a new reply shows in both Inbox
  and Archive, since a Thread shows the Labels of all its Messages.
- Import has to give Archive to mail that its old provider kept outside the
  inbox and any folder, or it would show nowhere.
