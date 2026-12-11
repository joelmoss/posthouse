# Ansible

Ansible builds the production server from a blank Debian 13 install on
Hetzner Cloud. It runs from Joel's Mac with `bin/provision`. Code ships
separately, with `bin/deploy`. The plan behind it is in `docs/build-plan.md`,
under "Servers and running it".

This folder is public, so it holds no real names, addresses or secrets:

- The inventory and the private variables live in the private
  `posthouse-ops` repository. `inventory.example/` shows their shape.
- Secrets live in Google Secret Manager, in a project of its own
  ([ADR 0005](../../docs/adr/0005-secrets-and-private-config.md)).

## How SSH reaches the server

SSH comes in over Tailscale, a private network between Joel's Mac and the
servers. Hetzner's firewall keeps port 22 shut to the internet, so the
server's own address doesn't matter, and neither does where the Mac is.
[ADR 0024](../../docs/adr/0024-ssh-over-tailscale-with-port-22-shut.md)
records why.

A new server isn't on the tailnet yet, and a server can fall off it.
`bin/provision --public` is for those times. It opens port 22 to
`posthouse_admin_allowlist`, and reaches the server at
`posthouse_public_ipv4`. The run then joins the server to the tailnet, signs
in over the tailnet to prove that works, and only then shuts 22 again. If
that proof fails, 22 stays open to the allowlist and the run stops, so the
next `--public` run can carry on.

SSH records each server's host key under its inventory name
(`HostKeyAlias`), whichever address reaches it. The key is learned on the
first `--public` run and checked on every run after, over the tailnet too,
so another machine answering to the server's name is refused. A rebuilt
server has a new key: remove the old one first with
`ssh-keygen -R mx1.example.net` (its inventory name). Remove the old server
from the tailnet in Tailscale's admin console too: while it's there, a new
one with the same name joins as `mx1-1`, which Ansible won't find.

## What it sets up

`site.yml` runs these, in order:

1. **Opening SSH**, with `--public` only: `cloud_firewall` with port 22 open
   to the allowlist.
2. **Choosing who to sign in as.** A blank server only accepts root. The
   playbook tries the admin user, with sudo, first. It falls back to root
   only when the admin user is refused, so the same command builds a new
   server and updates one that is already built. Any other failure, such as
   a timeout or a changed host key, stops the run with ssh's own message.
   On a new server, the base role proves the admin user can sign in and use
   sudo before it turns root's sign-in off.
3. **`base`**:
   - One admin user (`posthouse_admin_user`) with its SSH keys and
     passwordless sudo. Root can't sign in, nobody can sign in with a
     password, and SSH accepts only the admin user.
   - A 2 GB swap file, and the system log capped at 1 GB.
   - `unattended-upgrades`, which installs security updates every day and
     never reboots. When an update needs a reboot, Joel does it at a quiet
     moment.
   - The hostname (the inventory's host name), UTC, and time sync. cloud-init
     is told to leave the hostname alone.
4. **`tailscale`**: Tailscale from its own apt repository. A server not on
   the tailnet yet joins it with the auth key from Secret Manager, which is
   read only then, and passed to `tailscale up` on its input, never through
   a file on the server. Its tailnet name is the first
   part of its host name (`mx1`), and Ansible reaches it by its full MagicDNS
   name, `mx1.<posthouse_tailnet_domain>`, never a bare name the local
   network's DNS could answer. Tailscale is told not to change the server's
   DNS, which the mail edge's blocklist lookups rely on, and to update
   itself, since unattended-upgrades installs only Debian's security fixes.
5. **`database`**: Postgres 18 and its backups.
   - Postgres comes from the PostgreSQL project's apt repository. Its
     cluster is created once, with the builtin C.UTF-8 locale, as on the
     local stack. The role never creates a cluster over an existing one,
     nor over one a restore brought back.
   - Postgres listens only on its local socket, and no role has a password:
     every role signs in by peer, so Postgres checks the Linux user.
     `pg_ident.conf` lets the server's user (`posthouse_service_user`) sign
     in as `posthouse`, a member of `posthouse_server`, and as
     `posthouse_audit_prune`, since one process opens both connections. The
     admin user may sign in as `posthouse_admin`, which owns the database
     and runs the migrations. No user may sign in as any other role.
   - The server reaches Postgres through its socket, by these addresses,
     which the backend role sets:
     `DATABASE_URL=postgres:///posthouse?host=/var/run/postgresql&user=posthouse`
     and
     `POSTHOUSE_AUDIT_DATABASE_URL=postgres:///posthouse?host=/var/run/postgresql&user=posthouse_audit_prune`.
   - pgBackRest sends the change log to the backup bucket as each file
     fills, and within a minute of any change, and takes a full backup
     every night at 02:30 UTC (`posthouse-backup.timer`). Backups are encrypted, and
     kept 14 days. The first run creates the stanza, pgBackRest's name for
     one database's backups, and takes the first full backup. Every run
     ends with `pgbackrest check`, which proves this cluster's change log
     reaches the bucket.
   - Its passphrase and the bucket's key are in
     `/etc/pgbackrest/pgbackrest.conf`, which only root and `postgres` can
     read: the one exception to root-only secrets
     ([ADR 0005](../../docs/adr/0005-secrets-and-private-config.md)). Run
     pgBackRest as postgres:
     `sudo -u postgres pgbackrest --stanza=posthouse info`.
   - Each server's inventory must set `database_backup`: `true` for the
     real server, `false` for a restore drill's, which reads the backups but
     adds nothing to them, and has no nightly backup. It has no default, so
     a drill can't add to the real backups by being left out. A server
     built to replace a lost one fails the run's `pgbackrest check` until
     its database is restored. posthouse-ops' runbook has the restore steps.
   - unattended-upgrades also installs the PostgreSQL project's updates,
     since its minor releases carry security fixes. Postgres restarts for a
     few seconds when one installs. The major version, 18, is in the
     package's name, so it never changes this way.
6. **`backend`**: `posthouse-server` under systemd, behind Caddy.
   - The `posthouse-server` service runs `serve` as `posthouse_service_user`,
     the Linux user the database role creates and lets sign in to
     Postgres. Ansible installs and enables it, but never ships or starts
     the server: a new server's service first starts with its first
     `bin/deploy`, which puts each build at `posthouse_server_binary`.
   - Its settings and secrets are in `/etc/posthouse/server.env`, which
     only root can read, and which systemd reads before the server starts:
     the two database addresses above, Spamhaus's DQS key, the master key,
     the Cloudflare token and zone, the mail bucket's five `POSTHOUSE_S3_*`
     settings, `POSTHOUSE_RP_ID` (the website's name) and
     `POSTHOUSE_ORIGIN`, and `SENTRY_DSN` only once its secret exists. A
     change to the file restarts the server if it's running.
   - The website's name is `posthouse_site_name`, with no default:
     `posthouse.email` on the real server only, and a throwaway server's
     own host name, such as `test4.posthousemail.net`, whose A and AAAA
     records are added by hand in Cloudflare before its run. The mail
     bucket's key is named by `posthouse_mail_key_id_secret` and
     `posthouse_mail_key_secret_secret`, also with no default. The role
     refuses `posthouse.email` and the real bucket's key
     (`mail-bucket-key-id` and `mail-bucket-key-secret`) on any server but
     `mx1.posthousemail.net`, so a throwaway holds no key that reaches real
     mail.
   - Caddy comes from its own apt repository, whose signing key is pinned
     by its checksum, and unattended-upgrades installs its updates. It gets
     a Let's Encrypt certificate for the website's name, with no account
     email, and proxies the website and API to the server on
     `127.0.0.1:8080`, setting `X-Forwarded-For`, which the server trusts
     only from loopback. Its settings are in `/etc/caddy/posthouse.caddyfile`,
     not the package's own `/etc/caddy/Caddyfile`, since unattended-upgrades
     skips a package whose own files were changed. Caddy's admin API is on a
     socket only its own user can use, not on `localhost:2019`, where the
     server could reach it.
7. **Shutting SSH**: the admin user signs in over the tailnet, then
   `cloud_firewall` sets the firewall with 22 shut. It lets in 25, 80 and 443
   from anywhere, and ICMP so ping and path MTU discovery work. All other
   incoming traffic is dropped, and outgoing traffic is open. The firewall
   is set through Hetzner's API from the Mac.

**`secret_file`** installs one secret from Secret Manager on the server as a
file only root can read, in `/etc/posthouse/secrets/`, under its own name,
for a systemd service that loads it with `LoadCredential=`.
`posthouse-server` reads its settings from its environment instead, so the
backend role writes them to one root-only file. A role uses `secret_file`
like this:

```yaml
- name: Install the master key
  ansible.builtin.include_role:
    name: secret_file
  vars:
    secret_file_name: posthouse-master-key
```

The **`posthouse_secret`** lookup (`plugins/lookup/`) does the reading. It
runs `gcloud secrets versions access` with Joel's own `gcloud` sign-in, so no
cloud credential ever reaches a server. Secret Manager's audit log records
each read. An optional secret takes a default, given only when Secret
Manager says the secret doesn't exist:
`lookup('posthouse_secret', 'sentry-dsn', default='')`. Store each secret
without a trailing newline:

```sh
printf %s "$value" | gcloud secrets create NAME --data-file=- --project=PROJECT
```

## Running it

You need `uv`, the Google Cloud CLI, Tailscale on the Mac, signed in to the
same tailnet with MagicDNS on, and `posthouse-ops` cloned beside this
repository (or set `POSTHOUSE_OPS` to its path).

```sh
gcloud auth login        # when the sign-in has run out
bin/provision --public   # a new server, or one that has fallen off the tailnet
bin/provision --check --diff
bin/provision
```

`--check` previews changes to a server that is already built. On a blank
server it stops early, since most steps depend on earlier ones having really
run, so build a new server without it.

`bin/provision` installs the pinned Ansible (`requirements.txt`) and its
collections (`requirements.yml`), then runs `site.yml`. Any
`ansible-playbook` options are passed through.

These secrets must be in Secret Manager. posthouse-ops' wizards store
them: `bin/setup`, `bin/backup-bucket` and `bin/server-secrets`.

| Secret | What it is |
| --- | --- |
| `hcloud-token` | A Hetzner Cloud API token for the server's project, with read and write access. |
| `pgbackrest-passphrase` | The passphrase that encrypts the backups. Also keep a copy outside Google: without it, the backups can't be read. |
| `backup-bucket-key-id` | The ID of an S3 key from the backup bucket's own Hetzner project. |
| `backup-bucket-key-secret` | That key's secret. |
| `dqs-key` | Spamhaus's DQS key, for checking sign-ups against its domain blocklist. |
| `master-key` | The master key, `1:` and 32 random bytes in base64, that DKIM and Workspace keys are encrypted under. Made once by `bin/server-secrets`; also keep a copy outside Google. |
| `cloudflare-token` | A Cloudflare token that can only edit DNS records in `posthousemail.net`, where DKIM keys are published. |
| `mail-bucket-key-id`, `mail-bucket-key-secret` | The real server's S3 key, from the main Hetzner project, for the mail bucket. |
| `test-mail-bucket-key-id`, `test-mail-bucket-key-secret` | Throwaway servers' S3 key, from a Hetzner project for tests, for the test mail bucket. |
| `sentry-dsn` | Optional: Sentry's DSN, used once it exists. |
| `tailscale-auth-key` | A Tailscale auth key, tagged and pre-approved, for joining a new server. A tagged device's key doesn't expire. The auth key itself lasts at most 90 days, so make a fresh one before building a server. |

## Deploying

```sh
bin/deploy             # build, ship, migrate, restart, check /health
bin/deploy --rollback  # switch to the previous build, and back again
```

`bin/deploy` builds `posthouse-server` for x86 Linux on the Mac with
`cargo zigbuild` (`cargo install --locked cargo-zigbuild` and
`brew install zig`, once), adding the Rust target if it's missing. Then,
through `deploy.yml`, it reaches the one server in posthouse-ops'
inventory over the tailnet, as the admin user, as `bin/provision` does,
and:

1. copies the build beside the running one, as `posthouse-server.new`;
2. runs its `migrate` as the admin user, so Postgres signs it in as
   `posthouse_admin`, the role that owns the database. If that fails,
   nothing is switched;
3. makes the running build `posthouse-server.previous`, switches to the
   new one, and restarts the service. If systemd can't restart it, the
   previous build is put back;
4. checks `https://<website name>/health` from the Mac for 30 seconds.
   `/health` answers only once the server has signed in to Postgres as
   `posthouse`.

If `/health` doesn't answer, it switches back to the previous build on its
own, drops the failed one, and stops, saying so. A first deploy has no
previous build, so the server is stopped and the failed build removed
instead. `bin/deploy --rollback`
makes the switch by hand, and a second one switches forward again.
Migrations only go forward, and each build must work with the migrations
of the one after it, so switching builds never touches the database.

## Checking it

```sh
infra/ansible/test/run
```

This runs `ansible-lint` and the lookup's tests. It then applies the base,
Tailscale, database and backend roles twice to a Debian 13 container
running systemd, with the backups in a folder instead of a bucket, and a
website name under `.localhost`, which Caddy certifies itself. The second run
must change nothing, nor must a `--check` run after it. `test/verify.yml`
then checks SSH, sudo, the log cap, the update settings, Tailscale's
settings, an installed secret, and Postgres:
- its locale, its socket-only setting, and that no role has a password;
- that each Linux user can sign in as its own roles and no others;
- the migrations, run as the admin role, and the server's role using the
  tables but unable to delete audit entries;
- `pgbackrest check`, a full backup, the archived change log and the
  nightly timer;
- the server's root-only environment file, without `SENTRY_DSN` while its
  secret is missing, and its service, enabled but not started;
- Caddy running from its own settings file, its package's files unchanged,
  and no admin API on `localhost:2019`.

Last, `bin/deploy` ships stand-in builds (`test/stand-in-server`) to the
container, whose `/health`, through Caddy, names the build and the role
it signs in to Postgres as. It checks that a first build which fails
stops the server and is removed; that a deploy migrates as `posthouse_admin` and serves
as `posthouse`; that `--rollback` switches to the previous build; and that
a build which fails `/health` is switched back on its own and dropped.

CI runs the same script.

A container can't test swap, the hostname, time sync, the Cloud Firewall,
joining the tailnet, the switch from root to the admin user, the backup
bucket and its object lock, Let's Encrypt's certificate, or a real build of
the server. To check
those, build a throwaway server from blank (posthouse-ops' runbook has the
steps) and confirm:

- `bin/provision --public` builds it, and then a plain `bin/provision`
  reaches it over the tailnet and reports `changed=0`.
- Port 22 doesn't answer on the server's public address, from anywhere.
- Over the tailnet, `ssh root@mx1` and a password sign-in are both refused.
- `swapon --show` lists the 2 GB swap file, `journalctl --disk-usage` stays
  under 1 GB, and `unattended-upgrade --dry-run --debug` lists only
  `Debian-Security`'s origins, the PostgreSQL project's and Caddy's.
- The secrets project's audit log (Logs Explorer, `protoPayload.methodName`
  ending `AccessSecretVersion`) shows the run's read of `hcloud-token`.
- `sudo -u postgres pgbackrest --stanza=posthouse check` passes, the first
  full backup is in the bucket, and the change log reaches it within
  minutes.
- Deleting a backup's object version with the bucket's key fails while it
  is locked.
- Restoring into a second throwaway server, as the runbook describes, brings
  the database back to within a few minutes of the first.
- `bin/deploy` ships a real build, and `https://<its name>/health` answers
  with a Let's Encrypt certificate; `bin/deploy --rollback` brings back the
  previous build; and a build that fails `/health` is switched back on its
  own (posthouse-ops' runbook, step 8).
- The server's environment file names the test mail bucket and its key,
  never the real ones.
