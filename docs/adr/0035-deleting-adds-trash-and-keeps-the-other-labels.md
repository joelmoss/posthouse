# 0035. Deleting adds Trash, and keeps the other Labels

Accepted, 2026-12-26. It supersedes one part of
[ADR 0008](0008-labels-on-messages.md): that a Thread shows the Labels of all its
Messages. It shows Trash for those in Trash, and the Labels of the rest. The rest of
ADR 0008 stands.

Deleting a Message adds the Trash System label and takes nothing off. Taking it out of
Trash removes only that. So it goes back where it was, Labels a person added included,
on any Device and however long after, with nothing else to remember.

A Message can be left with no Label but Trash, as when the one it had was deleted
meanwhile. Taking it out of Trash also adds Inbox, or it would be in no View. A Message
[brought back from a backup](../deleted-mail.md) goes there for the same reason.

A Message in Trash counts only towards the Trash View. Its other Labels say where it
would go back to, not where it shows. The engine therefore works out two rows for a
Thread: one from its Messages in Trash, for the Trash View, and one from the rest, for
every other.

## Considered options

- **Replace the other Labels with Trash,** as archiving replaces Inbox. A View would
  need no rule of its own. But the Labels taken off would have to be kept somewhere for
  the way back, and an undo is only on the Device that deleted, until it quits.
- **A Flag that says a Message is deleted.** Trash would then be a View that is not a
  Label's, which the engine has no other of.

## Consequences

- The server needs no change: a delete is a `change_labels`.
- Every reader of a Mailbox must know the rule. An app from before it still shows
  deleted mail in its other Views, and marks it as it marks the rest.
- A Label can be on mail that its View doesn't list.
