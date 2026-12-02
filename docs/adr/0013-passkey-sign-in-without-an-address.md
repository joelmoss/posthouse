# 0013. Passkey sign-in without an address first

Accepted, 2026-12-02.

A passkey sign-in asks for nothing first: the phone or Mac offers whichever
posthouse.email passkey it holds, and the server finds the User from the
answer. With webauthn-rs this needs two of its optional features:
`conditional-ui`, for sign-in without a known User, and
`danger-allow-state-serialisation`, so the state between the two requests can
be kept in Postgres and survive a restart. The danger the second name warns
of is state that a browser or app could change; ours never leaves the server's
database, which only the server touches (ADR 0002).

## Considered options

- **Ask for the recovery address first,** then challenge that User's passkeys:
  needs neither feature, but adds a step to every sign-in and changes the sync
  spec.
- **Keep the state in the server's memory:** no `danger-` feature, but a
  restart or a second server breaks sign-ins half-way.

## Consequences

- Only discoverable passkeys can sign in this way. Those in iCloud Keychain,
  Google Password Manager and password managers always are; a hardware key
  short of storage may save one that isn't. Registration checks what the
  browser reports (`credProps`) and refuses a passkey that isn't
  discoverable, saying why, rather than accepting one that can never sign in.
