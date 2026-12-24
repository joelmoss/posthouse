# 0030. Keep a store that won't open, or that has no History

Accepted, 2026-12-24. It supersedes two parts of
[ADR 0027](0027-keep-the-store-until-someone-says-otherwise.md):

- **Its last case:** that at launch, a store from this engine or an older one that
  won't open is deleted and synced again.
- **Its rule for a revoked Device:** that `device-revoked` always deletes the
  store. It now does so only when the store has recorded a History.

The rest of ADR 0027 stands.

## A store that won't open at launch

It is kept, whatever the reason, and so are the tokens. The cause may pass, and
the store may hold Actions and drafts that exist nowhere else.

- Its files stay as they were, even if the store opens and the rest of the engine
  then doesn't. An older engine's store isn't migrated until everything that can
  fail has worked, so that engine can still open it.
- The app says that it can't open the mail, and offers to try again, to delete it
  and sync again, or to quit.
- Deleting it says what would be lost, and asks first. The app then tries to open
  the store once more, and deletes it only if it still won't open. A store that a
  newer engine turns out to have used is kept, and the app says to update.
- A store the person was told is kept is never deleted at a later launch. A delete
  moves the store aside first. If the store then won't delete, or the app quits
  before it does, the app puts it back, then or at a later launch or sign-in.
- A store that was moved aside may be someone else's. A launch puts back only one
  that was beside its own tokens. A sign-in puts back any, and the engine then
  opens it only for its own User.
- A store whose database has gone, and whose changes are still in SQLite's `-wal`
  file, is a store that won't open. SQLite would delete those changes.

## A Device told `device-revoked` whose store has no History

It keeps its mail, and asks the person to sign in again.

A refresh names the History that the store last recorded, so the server can tell a
token that was revoked from one that a restore lost. When a refresh names none, the
server answers `device-revoked` for both. The engine can't tell them apart
either, and guessing wrong could lose drafts.

## Considered options

- **Delete the store on every `device-revoked`:** a lost or stolen Mac never keeps
  its mail once it has been told. But a restore would also delete the work of a
  Device that nobody revoked.
- **Have the server answer `sign-in-again` when no History is named:** the engine
  would need no rule of its own. But that answer means that the server was
  restored, which it can't know here.

## Consequences

- A lost or stolen Mac whose store has no History keeps its mail after someone
  signs it out from the website. It can fetch nothing more, and its tokens are
  deleted. This is rare: only a store from before this work, or one just begun
  afresh, that hasn't reached the server since.
- A store that never opens again stays on the Mac until the person agrees to
  delete it.
- If the app quits after the person agreed to a delete and before the store went,
  the mail is back at the next launch or sign-in, and they are asked again.
- A store moved aside stays there for as long as another store is in its place, or
  nobody signs in. Nothing in the app shows it.
