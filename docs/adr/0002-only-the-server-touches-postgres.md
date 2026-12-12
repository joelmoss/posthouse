# 0002. Only the server touches Postgres

Accepted, 2026-12-02.

## Context

Every change to a Mailbox must bump its version and land in the change log,
or the apps never sync it. Some writes also have side effects: sending a code,
checking DNS, nudging connected apps. The website writes Workspaces, Domains and
Addresses too, so it could either share the database or go through the server.

## Decision

The server binary is the only thing that reads or writes Postgres. It also
serves the website at posthouse.email: the marketing pages and the Workspace
pages (sign-up, domains, the DNS checker, later billing) are one site, with
templates and assets in `web/`.

One exception, added 2026-12-12 for monitoring (#101): the watch script on
the server reads, and never writes, the `heartbeats` table and Postgres's own
views, as the `postgres` user on the same machine. It must keep working when
the server's build is broken, which is when it matters most, so it can't ask
the server.

## Consequences

- The change log, side effects and the passkey format live in one codebase.
- One binary to deploy and monitor.
- Website and apps share one domain, so the same passkey works in both.
- Web pages are written in Rust, which takes more hand-work for forms and
  templates than a dedicated web framework. If that ever needs to change, a
  separate website calls the server's API; it never shares the database.
