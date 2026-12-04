# 0019. No `+` in Addresses; `+anything` goes to the base Address

Accepted, 2026-12-04.

An Address can't contain a `+`. Mail to `joel+anything@example.com` is
delivered to the Mailbox of `joel@example.com`, and the message is kept as
it was sent. The recipient addresses, with their `+` part, are recorded on
the Message, so a reply can later go out from the right Address.

People expect sub-addresses to work as they do at Gmail and Fastmail. With
no `+` in Addresses, where a `+` address goes never depends on which other
Addresses exist.

## Considered options

- **Allow `+` in Addresses, and drop the `+` part only when no exact
  Address exists.** That works, but `joel+news@` would change Mailbox the
  day someone created it as an Address.
- **No sub-addressing.** Mail to `joel+news@` would be refused, which
  surprises people who use it elsewhere.

## Consequences

- Undoing this later is costly: by then people will have handed out `+`
  addresses that would stop reaching them.
- The separator is fixed as `+`. Other providers' separators, such as `-`,
  are not supported.
