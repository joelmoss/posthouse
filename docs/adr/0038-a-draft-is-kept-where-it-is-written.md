# 0038. A draft is kept where it is written until the server has it, and is never dropped

Accepted, 2026-12-26.

What a person types into a draft goes in the engine's store at once, apart from the outbox. After a
pause, or as its window closes, the engine builds the raw message and queues a `save_draft`. The two
are kept apart because they are for different things: the first is for the app being killed, and the
second for the server.

A `save_draft` differs from every other Action in what happens when it can't be applied. The others
are dropped, and the person is told. Dropping a save would lose text. So one that has waited over 90
days goes under a new ID, one the server rejects leaves its text in the store to be saved again, and
one whose draft is gone becomes a new draft. The server can apply a save twice with no harm, since
the draft's content hash says that it has it.

A draft in Trash stays there when a save arrives. A save of one deleted for good makes a new draft,
because the protocol can't tell a save made before the deletion from one made after.

The app offers Labels, Star, Read and Delete for a draft, as for any Message. It doesn't offer Junk,
which would take it out of Drafts, nor Archive, which is for mail in the Inbox. Deleting one puts it
in Trash, and it can't be edited there until it is moved out.

Whatever changes a draft's Labels names the text it is for, by its content hash, and the server
passes over a draft that has another. Deleting is the case that matters: a person deletes the text
they see, and another Device may have saved a newer one a moment before. The Device can't know that,
however it orders what it sends, so only the server can decide.

## Considered options

- **Only the outbox:** one place to look, but every few letters would build and hash a message, and
  the outbox would hold text that may never be meant for the server.
- **Files beside the store,** as downloaded messages are: right for attachments, but a file and the
  row that names it can't be written at once. The bytes of a plain-text draft are in the store until
  attachments come (POST-79).
- **Ask when a draft has changed on another Device.** It stops the person as they write. Keeping
  both loses nothing, as the protocol already decided.

- **Reject a change meant for another text.** The person would be told of a failure when nothing
  they had was lost, and the other Messages in the same change would have to be sent again.

## Consequences

- Signing out counts drafts that the server hasn't got among the changes that would be lost.
- A draft that a restore of the server lost is brought back by a Device that has it, even if it had
  been deleted for good after the backup. That is on purpose: the Device can't tell the two apart,
  and a draft that comes back can be deleted again, while lost text can't be had back.
- Each save leaves a raw message behind on the server, until the clean-up job of POST-77.
