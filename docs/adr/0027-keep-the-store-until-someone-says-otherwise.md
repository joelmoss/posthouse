# 0027. Keep the store until someone says otherwise

Accepted, 2026-12-24. It supersedes two consequences of earlier records: in
[ADR 0022](0022-rusqlite-in-the-engine.md), that a store at an unknown
`user_version` is wiped, and in
[ADR 0023](0023-tokens-in-the-keychain-after-first-unlock.md), that a launch
with a data directory but no tokens removes the data. The rest of both stands.

Until M2, the store only copied what the server holds, so deleting it lost
nothing. From M2 it also holds Actions and drafts that exist nowhere else. So
the engine and the apps delete a store only when someone has said so:

- **The person signs out.** The app has told them that the mail kept on the
  device goes.
- **The Device was revoked in the current History.** The server answers
  `device-revoked` when someone signed the Device out from the website, when its
  refresh token expired after 90 days unused, and when a refresh token came back
  a second time, which means it was copied.
- **The person agrees to delete it.** A sign-in that finds a store it can't open
  for that User, or a launch whose store won't open, says what would be lost, and
  asks first.

In every other case the store is kept, and nobody else sees what is in it:

- **A newer engine's store**, at a `user_version` this engine doesn't know. Its
  files stay as they were, the tokens stay too, and the app says to update.
- **A `sign-in-again` after a restore.** The server no longer knows the tokens,
  but nobody revoked them. The app deletes the tokens and keeps the store for the
  next sign-in. So a store with no tokens beside it is now expected, and a launch
  that finds one shows sign-in and removes nothing.
- **A store whose owner can't be confirmed**, because it can't be read or
  doesn't say whose it is. It opens for nobody until it can be confirmed.
- **A store that won't open at launch**, whatever the reason. Its files stay as
  they were, and so do the tokens. The app says so, and offers to try again.
- **A store with no History.** The server can't say whether its tokens were
  revoked or lost, so the engine asks the person to sign in again.

## Considered options

- **Keep deleting, and sync again:** simple, and the server still has the mail.
  But Actions and drafts that haven't reached the server would be lost without a
  word.
- **Never delete, even on a revoke:** nothing is ever lost, but revoking a lost or
  stolen Device from the website would leave the mail on it.

## Consequences

- To tell a revoked token from one a restore lost, the server compares Histories.
  So a store records its User and the server's History at sign-in, before the app
  keeps the tokens.
- A token from before a restore, beside a store that names the History after it,
  would look revoked. So a sign-in removes any older tokens before anything else,
  and fails if they won't go.
- Mail can stay on a device where nobody is signed in, until the same User signs
  in again or someone agrees to delete it. The store isn't encrypted beyond what
  the device does for every file.
- A restored or migrated device can have a store and no tokens. The data directory
  is still to be kept out of backups, as ADR 0023 says. If one arrives all the
  same, it is treated like any other kept store.
