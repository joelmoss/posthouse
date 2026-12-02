# 0004. The local stack

Accepted, 2026-12-02.

## Context

Everything is built and tested locally before it reaches a server, so one
command must start Postgres, Postfix, Rspamd and object storage on a Mac.

## Decision

- `bin/dev up` starts the stack with Docker Compose (`infra/local/compose.yml`);
  `bin/dev smoke` proves each part works end to end. CI runs both on every push.
- Postfix and Rspamd use the same base config as production, from `edge/`.
  Local settings are a small overlay in `infra/local/`, mirroring the
  production overlay: hostname, container addresses, and a stand-in for the
  ingest worker that drops accepted mail into one Maildir.
- SeaweedFS stands in for Hetzner Object Storage. MinIO, the usual choice, is
  archived and no longer maintained.
- Postgres listens on port 55432 locally, to avoid clashing with a Postgres
  already installed on the Mac.

## Consequences

- A change to the mail edge config is exercised locally and in CI before it
  reaches a server.
- SeaweedFS is not Hetzner Object Storage; anything beyond basic S3 calls is
  checked against Hetzner before it's relied on.
