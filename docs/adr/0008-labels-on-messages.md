# 0008. Labels on Messages, no folders

Accepted, 2026-12-02.

Mail is organised with labels only, never folders. Every Mailbox has the
system labels Inbox, Sent, Drafts, Junk and Trash, and folders from imported
providers become labels. Labels are set on individual Messages; a Thread shows
the labels of all its Messages. This keeps actions exact (one spam reply goes
to Junk, not the whole conversation) and lets the conflict rules merge label
changes per Message. How archiving works is deliberately left to the Mac
app's design.

## Considered options

- **Folders, as in IMAP:** a message lives in exactly one place, which can't
  express mail that belongs under two labels.
- **Labels on whole Threads:** simpler to show, but loses per-message
  precision for Junk, Trash and labels on one reply.
