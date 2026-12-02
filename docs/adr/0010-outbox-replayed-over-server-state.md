# 0010. Devices replay the outbox over the server's state

Accepted, 2026-12-02.

A device keeps two things apart: its copy of the Mailbox as the server last
described it, and the outbox of Actions the server hasn't accepted yet. What
the app shows is the server's state with the outbox's Actions applied on top.
When new changes arrive, the device updates its copy of the server state and
replays the remaining Actions over it. When the server rejects an Action, the
device drops it from the outbox and its effect disappears at the next replay.

This is decided in M1, before Actions exist, so the engine's store and the
sync protocol take this shape from the start.

## Considered options

- **Change the local copy directly and undo on rejection:** each Action needs
  a hand-written undo, and undoing one Action that later Actions built on
  leaves the device in a state neither it nor the server intended.

## Consequences

- Every Action must be replayable on the device: applying it to a state is a
  pure function of that state and the Action.
- An Action's effect stays visible until the server's result for it has
  arrived and the changes it caused have been pulled.
