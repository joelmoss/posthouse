# 0007. One change log per Mailbox

Accepted, 2026-12-02.

Each Mailbox has its own version counter and change log, and apps sync each
Mailbox a User can open separately ("changes since version N" per Mailbox).
Settings, Workspaces, Domains and Addresses are fetched with ordinary API
calls, not through the change log. A Mailbox is the unit people share, so a
per-Mailbox log lets a shared Mailbox sync to everyone with access, with
nothing fanned out per User.

## Considered options

- **One log per User:** every change to a shared Mailbox would have to be
  written once per User with access.
- **One log per Workspace:** every app would download changes to Mailboxes it
  can't open, only to throw them away.
