# 0023. Tokens in the Keychain after first unlock, on this Device only

Accepted, 2026-12-05.

The apps keep the token pair in the Keychain with
`kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly`; on the Mac, in the data
protection keychain. The engine doesn't hold off refreshing while the
Keychain can't be written, on the condition that a test on locked devices
shows saves work (#63).

## Why

A refresh rotates the pair: the server takes the old refresh token, and if
it ever comes back the server revokes the Device. So a new pair the app
couldn't save, followed by the app being killed, ends in a revoke (#57, #59).

- **After first unlock.** The engine's database uses the "until first
  unlock" file protection class (`docs/architecture.md`, "iPhone app").
  Before the first unlock after a restart the engine can't open its store,
  so it can't sync or refresh. After it, the Keychain item is available
  too, even while the device is locked. With "when unlocked", every save
  during background sync would fail.
- **This Device only.** A refresh token belongs to one Device. A restored
  backup that carried it to a new phone, while the old one still ran,
  would have both refresh with the same token and revoke the Device for
  both. A restored or migrated device has no tokens, and signs in as a new
  Device.
- **No hold-off, for now.** With this class the Keychain should be
  writable whenever the engine runs, so holding off refreshes would only
  add a way for sync to stall. #57's retries cover a save that still fails.
  Apple documents reads while locked, but not writes, and a forum thread
  from Apple's engineers shows a delete-then-add failing with
  `errSecInteractionNotAllowed` while locked. So the app saves in place,
  and #63 tests saves on a locked iPhone and Mac early in M4. If they fail,
  the hold-off question is reopened with that evidence.

## Considered options

- **"When unlocked":** a little more protection at rest, but background
  sync couldn't save a refreshed pair while the phone is locked.
- **Items that travel in backups:** a restored phone could carry on, but
  two devices with one refresh token revoke each other.
- **Hold off refreshing while the Keychain can't be written:** closes the
  window entirely, but stalls sync once the hour-long access token runs
  out, for a window this class should already close.

## Consequences

- **Saving (#62):** the app saves with `SecItemUpdate`, falling back to
  `SecItemAdd` only for the first save, and never deletes and adds again.
  The item sits in a keychain access group the notification extension can
  read. A failed save is reported as an error, so it reaches Sentry: with
  this class it means something is misconfigured.
- **Backups (#64):** the engine's data directory is excluded from backups,
  since a restored copy has no tokens to sync it, and backups would hold
  copies of mail. At launch, an app that finds a data directory but no
  tokens calls `Engine::remove_data` and shows sign-in.
- **Notification extension (#65):** it reads the access token and never
  refreshes, since a refresh beside the app's would revoke the Device. With
  an expired or unreadable token, before the first unlock included, it
  shows a plain "New mail" alert. TestFlight measures how often, and that
  decides whether it needs more.
