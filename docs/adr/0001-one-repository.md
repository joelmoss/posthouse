# 0001. One repository

Accepted, 2026-12-02.

## Context

Posthouse is a mail service with its own servers and native apps. The apps
and the server share a Rust engine and a sync protocol, so a protocol change
touches the server, the engine and the apps at once.

## Decision

Everything lives in one repository:

| Path | What |
| --- | --- |
| `crates/protocol` | Sync and API types shared by the engine and the server. No I/O. |
| `crates/mime` | Parse and build email, threading, HTML sanitising. No I/O. |
| `crates/engine` | The on-device core, exported to the apps through UniFFI |
| `crates/server` | One binary: the API, the website, and the ingest, delivery and scheduler workers |
| `migrations/` | Postgres migrations, owned by the server |
| `web/` | The website's templates and assets, served by the server |
| `apple/` | The xcodegen project, the `Shared` Swift package, the Mac app, later the iPhone app |
| `edge/` | Postfix and Rspamd config, DNS records as code |
| `infra/` | Deployment and monitoring; `infra/local` is the local stack |
| `docs/` | The architecture, the build plan, decision records (`adr/`) and specs (`specs/`) |

Later platforms get their own top-level folder beside `apple/`.

## Consequences

- One commit can change the protocol and every side of it, and the checks see
  the whole change.
- macOS builds are slow, so the Apple workflow only runs when `apple/` or the
  crates the apps build on change.
