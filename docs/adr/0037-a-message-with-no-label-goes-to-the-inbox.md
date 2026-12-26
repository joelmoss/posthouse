# 0037. A Message with no Label goes to the Inbox

Accepted, 2026-12-26. It supersedes one part of
[ADR 0035](0035-deleting-adds-trash-and-keeps-the-other-labels.md): that whoever takes a Message
out of Trash adds Inbox if it has no other Label. The server does that now. The rest of ADR 0035
stands.

A View is one Label of one Mailbox, so a Message with no Label shows nowhere. Whenever a
change would leave a Message with none, the server puts it in the Inbox. That covers taking the last
one off, deleting the Label that was its only one, and taking it out of Trash or Junk when
nothing else is left. A Message whose only Label is Trash stays there, and goes to the Inbox when it
comes out.

The server decides, by what the Message carries when the change arrives. Two Devices can each
take off what the other left, and neither knows. The engine applies the same rule as it lays
the outbox over what it holds, through the one function in `crates/protocol`, so a Device shows
the outcome before it syncs.

The rule is written in four places, and a change to it is made in each: `change_labels_of` in
`crates/protocol`, for one Message; `delete_label` in the server's `actions.rs` and `apply_deleted`
in the engine's `store/writes.rs`, in SQL, since a Label can be on very many; and `FakeEngine` in
the apps' tests.

## Considered options

- **Let the app add Inbox,** as it did for mail leaving Trash. It sees only its own copy, so mail
  could still be lost between two Devices.
- **Refuse to take the last Label off.** An Action taken offline would be rejected later, long
  after the person had moved on.
- **An All Mail View** for whatever has no Label. ADR 0025 decided against a second kind of
  list, and mail that is only there is easy to overlook.

## Consequences

- Taking Inbox off a Message that has nothing else does nothing.
- A `change_labels` whose Labels to add have all been deleted no longer leaves the rest
  undone. It takes off what it names, and the Inbox catches what is left with nothing.
- An undo of one that sent a Message to the Inbox takes it out again, since the engine says
  that it was added.
- An app from before this shows such a Message nowhere until it syncs.
