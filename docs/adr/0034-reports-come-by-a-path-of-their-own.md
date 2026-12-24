# 0034. The outbound Postfix's reports come by a path of their own

Accepted, 2026-12-24.

When the outbound Postfix gives up on a message, its report goes to the server on
a listener that takes nothing else, whatever stage the sender's Domain is at. The
server ties it to its Delivery by the envelope ID (`ENVID`, RFC 3461) it gave
Postfix with the message, and by nothing else.

The sender must be told even while their Domain's mail still goes to their old
provider, where we would never see the report. A report will also suppress
addresses, so nobody outside may be able to write one. Every recipient sees the
Delivery's ID, in a header of the message, so the ID proves nothing. Only the way
a report came can.

Postfix picks the path by which of its own services wrote the message, not by
anything in it. The services that write reports use a `cleanup` service of their
own, whose header check gives all it takes a destination (`FILTER`), ahead of
every other rule about where mail goes.

## Considered options

- **Send reports to port 25 as other mail,** and know them by their contents or
  by the machine they come from. A recipient could copy the contents. Mail to our
  own Domains comes from that machine too, so it proves nothing either.
- **Route all mail with no sender on its envelope to the server.** The outbound
  Postfix's `transport_maps`, which sends mail to Receiving Domains to port 25,
  comes before any setting that goes by the sender. So it would work for some
  Domains and not others.
- **An envelope sender of our own for each message,** which reports would come
  back to. SPF would then pass for our domain and not the customer's.
- **Read what became of each message from Postfix's log.** Its log is filtered of
  addresses on purpose, and a line missed is a sender never told.
- **Find the Delivery's ID in the returned message's headers.** It is there, but so
  is whatever the message says, and the report would need parsing with care.

## Consequences

- A report proves that Postfix had the message, whichever handover it names. So it
  settles a Delivery that is waiting, handing over or uncertain, and that isn't sent
  again. One on record as failed stays so.
- The listener has no sign-in, so whoever can connect to it can write a report. In
  production, that is anything on the server.
- A report that another server sends later, after it took the message, comes to
  the Domain's MX as ordinary mail. It isn't in the message's Thread, and before
  the switch-over we never see it.
- The envelope ID goes on to other servers that take one. They have it already, in
  the message's header.
