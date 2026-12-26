# 0036. Junk keeps no other Label but Sent

Accepted, 2026-12-26.

Marking a Message as Junk adds Junk and takes off Inbox, Archive and every Label a person
made. Sent stays, since it says that the Mailbox sent the Message, which is still so. Marking
it as not Junk takes Junk off and adds Inbox.

Mail that arrives as Junk has no other Label, and marking it by hand should leave it the same.
Spam then shows in Junk alone, not in the View it was marked in.

Taking it out of Junk by hand doesn't bring back the Labels a person had added. An undo does,
until the app quits.

## Considered options

- **Keep the other Labels, and show mail in Junk only there,** as Trash does
  ([ADR 0035](0035-deleting-adds-trash-and-keeps-the-other-labels.md)). It would go back where
  it was. But every reader of a Mailbox would need a second rule for its Views, and mail taken
  out of Junk goes to the Inbox, not back.
- **Take off only Inbox and Archive.** Nothing would be lost, but spam marked in a Label's View
  would stay there.

## Consequences

- The app names Inbox and Archive among the Labels to take off whether it shows them or not, so
  mail that another Device has archived since goes to Junk alone. If that archive reaches the
  server second, the Message is in Junk and Archive both.
- A sent Message marked as Junk shows in Sent and Junk both.
