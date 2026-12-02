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

## Consequences

- The change log, side effects and the passkey format live in one codebase.
- One binary to deploy and monitor.
- Website and apps share one domain, so the same passkey works in both.
- Web pages are written in Rust, which takes more hand-work for forms and
  templates than a dedicated web framework. If that ever needs to change, a
  separate website calls the server's API; it never shares the database.
