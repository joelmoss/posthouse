# 0005. Secrets in Google Secret Manager, private config in a private repo

Accepted, 2026-12-02.

Secrets (the master encryption key, token signing keys, database and storage
credentials, the DKIM key for posthouse.email, API tokens) live in Google
Secret Manager. Ansible reads them on Joel's Mac, with his own Google sign-in,
at deploy time, and installs each on the server as a root-only file that
systemd loads. Private config that isn't secret (spam thresholds, Rspamd rules
and block lists, abuse limits, the Ansible inventory and admin allowlist,
runbooks) lives in a private `posthouse-ops` repository.

## Considered options

- **Encrypted secrets in a private repo (SOPS and age):** no audit log, no
  managed keys, and the decryption key becomes the thing to protect.
- **The server fetching from Secret Manager while running:** a Hetzner server
  has no Google identity, so it would need a long-lived Google key on disk,
  and services couldn't start while Google was unreachable.
- **Private config in Secret Manager too:** one store instead of two, but
  rules that are edited and reviewed often lose their history of diffs.

## Consequences

- No cloud credential ever sits on a server, and every secret read is logged.
- Deploys run from Joel's Mac. A deploy from CI would need its own
  carefully-scoped Google identity, decided if that's ever wanted.
- **One exception, added 2026-12-09: pgBackRest's secrets.** The backups'
  passphrase and the backup bucket's key are in pgBackRest's settings file,
  which root and `postgres` can read. Postgres runs pgBackRest itself, to
  send each change log file, and Debian starts Postgres in a way that
  drops the credentials systemd would pass it. Whoever has the `postgres`
  user can already read the whole database, so the passphrase gives them
  nothing more, and the bucket's object lock stops the key deleting
  backups.
