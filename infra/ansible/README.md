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

By hand, `ssh posthouse` reaches the production server, once this is in
`~/.ssh/config` on the Mac, with the names from `posthouse-ops`.
`bin/operator` needs it too:

```
Host posthouse
  HostName mx1.<posthouse_tailnet_domain>
  User <posthouse_admin_user>
  HostKeyAlias mx1.posthousemail.net
```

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
   - A 2 GB swap file, and the system log capped at 1 GB and 30 days. Its
     lines hold people's addresses and IPs (Postfix's, Rspamd's, sshd's),
     so a line is gone 30 days on, or 31 at most, since journald deletes a
     day's file at a time.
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
   It also serves the admin pages on the tailnet, at
   `https://mx1.<posthouse_tailnet_domain>:8443`, with `tailscale serve`
   ([ADR 0029](../../docs/adr/0029-admin-pages-behind-tailscale-serve.md)).
   The tailnet must have HTTPS certificates turned on, on the DNS page of
   Tailscale's admin console, and its access rules must let the people allowed
   reach the server on port 8443.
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
     kept 14 days, then hidden in the bucket for 15 more before they go
     ([deleted mail](../../docs/deleted-mail.md)). The first run creates the
     stanza, pgBackRest's name for one database's backups, and takes the
     first full backup. Every run ends with `pgbackrest check`, which proves
     this cluster's change log reaches the bucket.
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
     settings, the two [daily limits](../../docs/sending-mail.md#the-daily-limit),
     `POSTHOUSE_RP_ID` (the website's name) and
     `POSTHOUSE_ORIGIN`, the admin pages' three `POSTHOUSE_ADMIN_*`
     settings, and `SENTRY_DSN` only once its secret exists. A
     change to the file restarts the server if it's running.
   - The server serves the admin pages on `/run/posthouse/admin.sock`, in a
     folder only its own user and root can reach into, so tailscaled can
     reach it and Caddy can't. The Tailscale logins allowed in are
     `posthouse_admin_page_logins`, with no default.
   - The daily limits are `posthouse_initial_daily_limit`, for a Workspace's first
     14 days of sending, and `posthouse_daily_limit`, for after them. Both are
     numbers of recipients, with no default, and the real ones are only in
     `posthouse-ops`. To change one, change it there and run `bin/provision`.
   - The website's name is `posthouse_site_name`, with no default:
     `posthouse.email` on the real server only, and a throwaway server's
     own host name, such as `t7.test.posthousemail.net`, whose A and AAAA
     records are added by hand in Cloudflare before its run and removed
     after it. `bin/dns` leaves names under `test.posthousemail.net`
     alone, so a throwaway's name must be one of them. The mail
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
7. **`edge`**: the mail edge, Postfix and Rspamd, on top of the shared base
   in `edge/` at the top of this repository (`edge/README.md`). There are two
   Postfix instances, one for mail coming in and one for mail going out. The
   inbound one has no submission ports, and sends nothing, not even a bounce.
   - Unbound, from Debian, is the server's resolver, for Rspamd and the
     server alike: Spamhaus refuses queries through public resolvers
     (`docs/domain-checks.md`). It listens on `127.0.0.1` only, and its query
     logs are off. It asks the internet's nameservers itself, never the
     resolvers DHCP names, which Debian's Unbound otherwise forwards to on an
     image with resolvconf, as Hetzner's is. `/etc/resolv.conf` names it
     alone, and a change to it restarts the server if it's running.
   - Rspamd 4.x comes from Rspamd's own apt repository, whose signing key is
     pinned by its checksum, and unattended-upgrades installs its updates.
     `edge/rspamd/local.d/` goes in `/etc/rspamd/local.d/`. Its Spamhaus
     rules ask Spamhaus's DQS, with the `dqs-key` secret in the zones' names,
     in place of the free public lists, which are for non-commercial use. The
     key is in `/etc/rspamd/local.d/rbl.conf`, which only root and Rspamd's
     user can read. GTUBE is refused during SMTP, Rspamd's own action for it.
     There is no Redis in M1. Rspamd logs to the journal only
     (`edge/rspamd/local.d/logging.inc`), never `/var/log/rspamd/`: a line
     for each message with Postfix's queue ID, the sending server's address,
     the envelope sender and recipients, and the verdict with its symbols'
     names and scores, as `journalctl -u rspamd` shows. Nothing from the
     message's content: not its Message-ID, header recipients, or symbols'
     details. The role removes the log files Rspamd writes before its
     settings are in place, and refuses an overlay holding `logging.inc`.
   - `rspamadm configtest` must pass before Rspamd restarts, so an overlay
     that won't parse leaves the running Rspamd on its old settings. It
     checks only the syntax: a misspelt setting, or a word where a number
     belongs, passes it.
   - Rspamd's controller listens only on `/run/rspamd/controller.sock`, which
     only root and Rspamd's user can use, with no web interface, so the
     server can't reach it. As root: `rspamc -h /run/rspamd/controller.sock
     stat`. No worker that listens on a port reads a file a client names.
   - The private overlay is posthouse-ops' `rspamd/` folder, which
     `bin/provision` passes as `posthouse_rspamd_overlay`. Its files go in
     `/etc/rspamd/override.d/`, and a file taken out of it is removed there.
     In M1 it holds only `actions.conf`, the action thresholds. The role
     refuses to run without it, so a server never takes mail on Rspamd's
     public defaults.
   - Postfix comes from Debian. Its `main.cf` is `edge/postfix/main.cf` with
     production's settings applied as `postconf -e` would
     (`roles/edge/vars/main.yml`): mail's name, TLS, and the socketmap and
     LMTP addresses. `master.cf` is `edge/postfix/master.cf` as it is. Its
     logs stay as Postfix writes them, in the journal: senders, recipients
     and the sending server's address, never subjects or bodies.
   - Mail's name is `posthouse_mail_name`, which defaults to the server's
     own host name: `mx1.posthousemail.net` on the real server, and a
     throwaway's own name on a throwaway. No other server may use
     `mx1.posthousemail.net` as mail's name. When it differs from the website's name, Caddy serves it too,
     only to get its certificate, and redirects it to the website.
   - STARTTLS is offered, not required, with Caddy's certificate for mail's
     name and Postfix's default TLS versions. `posthouse-postfix-tls.path`
     watches Caddy's certificate, and when Caddy renews it, copies it with
     its key into `/etc/postfix/tls/mail.pem`, which only root can read, and
     reloads Postfix. `posthouse-postfix-tls.timer` does the same every
     hour, in case the path unit missed it.
   - The outbound Postfix (`docs/sending-mail.md`) is a service of its own,
     `posthouse-postfix-outbound`, with its settings in `/etc/postfix-outbound`
     and its queue in `/var/spool/postfix-outbound`. The two share only Debian's
     package: either can stop or restart without the other. Its settings are
     `edge/postfix-outbound/` with production's on top. It listens on
     `127.0.0.1:2526` only, greets other servers with mail's name, and has a
     name of its own, `out.` before mail's (`edge_outbound_name`).
   - Its log goes through `log-filter`, the service's main process, to the
     journal, under the same cap and time limit as the rest. If the filter dies,
     systemd kills Postfix with it, and starts both again. After 5 starts in a
     minute it stays stopped. Mail waits in its queue meanwhile.
   - Debian's package restarts only the inbound one when it is upgraded, so apt
     runs `posthouse-postfix-outbound-upgraded` after every install, which
     restarts the outbound one if its files were replaced. Debian's own
     `postfix@outbound` service is masked, since it wouldn't filter the log.
   - Nothing here turns sending on: an operator's command does
     (`docs/sending-mail.md`, "Turning sending on").
8. **`monitoring`**: the watch script (`docs/build-plan.md`, "Monitoring").
   - `posthouse-watch.timer` runs `/usr/local/sbin/posthouse-watch` every 5
     minutes, on the clock. While every limit holds, it checks in to Sentry's
     cron monitor `posthouse-watch`, sending the monitor's settings with each
     check-in (every 5 minutes, a 1-minute margin, an alert after one miss)
     and the server's name as its environment, so a throwaway is tracked
     apart from the real server.
   - Its limits, each a role variable: no more than 50 messages in the
     inbound Postfix's queue, and in the outbound one's; the disk no more than 80% full; the last full backup under 26
     hours old and the change log's copy under 15 minutes behind, where
     backups are on; the job queue's heartbeat under 7 minutes old and the
     clean-up's under 2 hours; no failed unit, and each Postfix, Rspamd, Unbound,
     Caddy, the server, Postgres, the certificate copy and, where backups
     are on, the backup timer all running. A limit it can't read, Postgres
     included, counts as broken.
   - When a limit is broken, it skips the check-in and sends Sentry an error
     naming the limit, its value and its threshold, one Sentry issue per
     limit, and per unit for the unit limits: when it starts, then once a
     day while it lasts. A pending reboot
     is a warning, once a day. Nothing it sends holds an address, an IP or
     anything from a message.
   - It does nothing until the server's first deploy. A throwaway server
     sets `monitoring_check_ins: false` in its inventory entry, and then
     sends only events, so a deleted one leaves the monitor nothing to miss.
   - Sentry's DSN is the `sentry-dsn` secret, the server's own, which the
     script reads as root from its root-only file. The role refuses to run
     without it, so no server runs unwatched. Sentry's uptime monitor, its
     alert rules and UptimeRobot's port 25 check are set up by hand
     (posthouse-ops' runbook).
9. **Shutting SSH**: the admin user signs in over the tailnet, then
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
cloud credential ever reaches a server. It reads as `posthouse_secrets_account`,
whichever account `gcloud` has active. Secret Manager's audit log records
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
repository (or set `POSTHOUSE_OPS` to its path), with its `rspamd/` overlay.

```sh
gcloud auth login <posthouse_secrets_account> --no-activate   # when the sign-in has run out
bin/provision --public   # a new server, or one that has fallen off the tailnet
bin/provision --check --diff
bin/provision
```

`--check` previews changes to a server that is already built. On a blank
server it stops early, since most steps depend on earlier ones having really
run, so build a new server without it. For the same reason, it can't
preview a run that adds a role the server doesn't have yet, such as the
edge role on a server built before it: it stops at the first service whose
package it only pretended to install.

`bin/provision` installs the pinned Ansible (`requirements.txt`), then runs
`site.yml`. Any `ansible-playbook` options are passed through. The collections
the roles use come in the `ansible` package from PyPI, never from Ansible
Galaxy, so they are the versions that package was released with.

These secrets must be in Secret Manager. posthouse-ops' wizards store
them: `bin/setup`, `bin/backup-bucket` and `bin/server-secrets`.

| Secret | What it is |
| --- | --- |
| `hcloud-token` | A Hetzner Cloud API token for the server's project, with read and write access. |
| `pgbackrest-passphrase` | The passphrase that encrypts the backups. Also keep a copy outside Google: without it, the backups can't be read. |
| `backup-bucket-key-id` | The ID of an S3 key from the backup bucket's own Hetzner project. |
| `backup-bucket-key-secret` | That key's secret. |
| `dqs-key` | Spamhaus's DQS key, for checking sign-ups against its domain blocklist, and Rspamd's blocklist lookups. Letters and digits only. |
| `master-key` | The master key, `1:` and 32 random bytes in base64, that DKIM and Workspace keys are encrypted under. Made once by `bin/server-secrets`; also keep a copy outside Google. |
| `cloudflare-token` | A Cloudflare token that can only edit DNS records in `posthousemail.net`, where DKIM keys are published. |
| `mail-bucket-key-id`, `mail-bucket-key-secret` | The real server's S3 key, from the main Hetzner project, for the mail bucket. |
| `test-mail-bucket-key-id`, `test-mail-bucket-key-secret` | Throwaway servers' S3 key, from a Hetzner project for tests, for the test mail bucket. |
| `sentry-dsn` | Sentry's DSN, for the `posthouse-server` project. The server uses it if it exists; the monitoring role refuses to run without it. |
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

**The exception is `20261225093235_archive_label`**, which gives every Mailbox
an Archive label. No build from before it can read that Label, and there is no
way back once it has run. Nobody used production when it was written, so a bad
deploy is fixed with a newer build, not with `--rollback`.

If the deploy that runs it fails its `/health` check, or systemd can't restart
the server, the previous build is still put back on its own. That leaves the old
build on the migrated database. `/health` answers, and mail is still received and
stored, but a first sync, and any sync that has yet to pass the new Label, gets a
`500`. Those apps get no new mail until a newer build is deployed. No mail is
lost.

`bin/deploy` warns of this itself. After any failure from the migrations on, it
asks the build left running to `migrate`, which refuses a database holding a
migration it doesn't have. So it can also warn about a migration that build
would have worked with. A `--rollback` by hand isn't checked.

**A build that needs a new setting** needs `bin/provision` first. `bin/deploy` looks for the setting
before it builds, and again before it copies anything, and stops if it is missing. The builds that
hold unfinished uploads ([ADR 0039](../../docs/adr/0039-unfinished-uploads-on-the-servers-disk.md))
need `POSTHOUSE_UPLOADS_FOLDER`, and the `CacheDirectory` in the service that makes the folder. The
builds that limit what a Workspace can send in a day need `POSTHOUSE_INITIAL_DAILY_LIMIT` and
`POSTHOUSE_DAILY_LIMIT`.

An older build runs with them all, and uses none, so `--rollback` works. One from before the daily
limits neither limits nor counts what is sent. A newer build counts that day's as it starts. As for
uploads, what the newer build held stays in the folder, encrypted, until a newer build runs again and
clears what is a day old. An older build keeps no part of an upload, so until then an app that sends
in parts can't send a message larger than one part.

## Checking it

```sh
infra/ansible/test/run
```

This runs `ansible-lint` and the plugins' tests. It then applies
`site.yml`'s roles twice to a Debian 13 container running systemd, with the
backups in a folder instead of a bucket, a website name and a mail name
under `.localhost`, which Caddy certifies itself, and a stand-in Rspamd
overlay (`test/rspamd-overlay/`). The second run
must change nothing, nor must a `--check` run after it. `test/verify.yml`
then checks SSH, sudo, the log cap and time limit, the update settings,
Tailscale's settings, an installed secret, and Postgres:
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

`test/verify-edge.yml` then checks the mail edge:
- Unbound alone on port 53, on `127.0.0.1`, with its query logs off, no
  forwarders, and the server's only resolver;
- Rspamd's, Unbound's and Postfix's package files unchanged;
- Rspamd's Spamhaus rules asking DQS with the key, and never the public
  lists, the key's file, the overlay's thresholds, the controller on its
  socket only, GTUBE refused, and its scan logged to the journal, with
  nothing from its content, and no log file of Rspamd's own;
- Caddy redirecting mail's name to the website;
- Postfix's settings, with nothing set twice, port 25 its only service,
  and STARTTLS with Caddy's certificate; then a certificate written over
  Caddy's in place, as a renewal writes it, and a new one, forced by
  removing Caddy's and restarting it, each offered with no reload by hand.

The outbound Postfix is then taken off the server and added back, after a preview,
which must leave the inbound one running. Settings that don't check out must stop
the run and leave the outbound one running too. `test/verify-outbound.yml` then
checks it:
- its two names, its listener on loopback alone, and that each instance stops
  and restarts without the other;
- mail to a stand-in for another provider (`test/stand-in-provider`), inside the
  container, which records how it was greeted, over what, and refuses some of it.
  Its names end in `.test`, so none of it can leave the container;
- that nothing from a message or a reply reaches the journal, and its service
  can't reach the journal past the filter;
- its next start after someone has tried `postfix start` by hand;
- its queue after a restart, Postfix stopping when the filter dies or won't
  start, and its restart when the package is installed again.

It also checks that the edge role refuses to run without the Rspamd
overlay, or with one holding `logging.inc`, and that it removes log files Rspamd wrote before its settings were
in place, as on Hetzner's image.

Next, `bin/deploy` ships stand-in builds (`test/stand-in-server`) to the
container, whose `/health`, through Caddy, names the build and the role
it signs in to Postgres as. It checks that a first build which fails
stops the server and is removed; that a deploy migrates as `posthouse_admin` and serves
as `posthouse`; that `--rollback` switches to the previous build; and that
a build which fails `/health` is switched back on its own and dropped. A failed
deploy must warn only if the build left running doesn't know the database's
migrations, wherever it failed.

Then `test/verify-monitoring.yml` runs the watch script against a stand-in
for Sentry (`test/stand-in-sentry`), which records what it is sent. With
every limit holding, it checks in alone, with the monitor's settings and the
environment. With each limit broken in turn, it skips the check-in and sends
one error naming the limit, doesn't send it again on the next run, and
checks in again once the limit is mended; a pending reboot sends one warning
and still checks in. It breaks a heartbeat, a unit and the reboot for real,
and the queue, the disk and the backup limits by lowering them in a copy of
the script.

Last, the container restarts, and both Postfix instances must be running, with
the message left in the outbound queue still there.

CI runs the same script.

A container can't test swap, the hostname, time sync, the Cloud Firewall,
joining the tailnet, serving the admin pages on it, the switch from root to the admin user, the backup
bucket and its object lock, Let's Encrypt's certificate, a real build of
the server, mail from outside, Spamhaus's answers, or Sentry's and
UptimeRobot's alerts. To check
those, build a throwaway server from blank (posthouse-ops' runbook has the
steps) and confirm:

- `bin/provision --public` builds it, and then a plain `bin/provision`
  reaches it over the tailnet and reports `changed=0`.
- Port 22 doesn't answer on the server's public address, from anywhere.
- Over the tailnet, `ssh root@mx1` and a password sign-in are both refused.
- After the first `bin/deploy`, the admin pages open at
  `https://<tailnet name>:8443` from a device signed in to Tailscale as
  someone in `posthouse_admin_page_logins`. They are refused with a 403 from
  someone not on the list, and from the server itself, a tagged device, with
  `curl -i --resolve <tailnet name>:8443:<its Tailscale IP> https://<tailnet name>:8443/audit`.
  `tailscale ip -4` on the server prints that IP. `--resolve` is needed since
  Tailscale leaves the server's DNS alone, so the server can't look up its own
  tailnet name. With `-H 'Tailscale-User-Login: <a login on the list>'` added,
  the server's own `curl` is still refused.
- Port 8443 doesn't answer on the server's public address, and
  `https://<its name>/audit` is a 404. On the server,
  `sudo -u caddy curl -i --unix-socket /run/posthouse/admin.sock http://localhost/audit`
  can't connect, and `tailscale funnel status` shows the port is for the
  tailnet only.
- The pages come back by themselves after `systemctl restart tailscaled`,
  `systemctl restart posthouse-server` and a reboot, and don't answer while
  tailscaled is stopped (stop it with `systemd-run --on-active=60 systemctl
  start tailscaled` set first, since SSH goes over it too).
- `swapon --show` lists the 2 GB swap file, `journalctl --disk-usage` stays
  under 1 GB, and `unattended-upgrade --dry-run --debug` lists only
  `Debian-Security`'s origins, the PostgreSQL project's, Caddy's and Rspamd's.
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
- Mail from outside to a test Address on a Verified Domain is delivered,
  and to an unknown Address, or GTUBE, is refused during SMTP; Postfix
  offers STARTTLS with the certificate for mail's name, and picks up a
  renewed one by itself; Rspamd's Spamhaus lookups and the server's go
  through Unbound and answer; Rspamd's controller doesn't answer on
  `localhost:11334`; and `/etc/resolv.conf` still names only `127.0.0.1`
  after a reboot (posthouse-ops' runbook, step 9).

### Checking the outbound Postfix on production

It is tried on the real server, before anyone uses it. Nothing here sends mail,
and sending stays off. First, on the Mac, preview it. If the server was last set up before the
outbound Postfix, only these should change:

- the outbound Postfix and the watch script;
- the server's environment file, whose contents aren't shown since it holds secrets, and its
  service, both for
  [unfinished uploads](../../docs/adr/0039-unfinished-uploads-on-the-servers-disk.md).
  They restart the server, so the site and the apps lose it: for a moment as a rule, and for up to
  6 minutes if a job is under way. Mail that comes in meanwhile is tried again, by Postfix or by
  whoever sent it.

```sh
bin/provision --check --diff
```

Then set it up:

```sh
bin/provision
```

Run it again. It must end with `changed=0`:

```sh
bin/provision
```

The rest is on the server, over SSH, but for the one check that says otherwise.
Both instances run, and start at boot. It must say `active` twice, then `enabled`
twice:

```sh
systemctl is-active postfix posthouse-postfix-outbound
systemctl is-enabled postfix posthouse-postfix-outbound
```

It listens on loopback only. There must be one line, with `127.0.0.1:2526`:

```sh
sudo ss -Hltnp 'sport = :2526'
```

On the Mac, it can't be reached from outside. This must time out or be refused:

```sh
nc -vz -G 5 mx1.posthousemail.net 2526
```

The names. The first line is its own, and must differ from the third, the inbound
one's. The second is the one it greets with, and must be the same as the last, the
reverse DNS of the IP it sends from:

```sh
sudo postconf -c /etc/postfix-outbound -h myhostname smtp_helo_name
sudo postconf -h myhostname
dig +short -x "$(ip -4 route get 1.1.1.1 | grep -oP 'src \K\S+')"
```

Its log is there, and holds no address. The count must be `0`:

```sh
sudo journalctl -u posthouse-postfix-outbound -n 20 --no-pager
sudo journalctl -u posthouse-postfix-outbound -o cat --no-pager | grep -c @
```

Its queue is empty, and sending has never been turned on. The second must print
`0`:

```sh
sudo postqueue -c /etc/postfix-outbound -p
sudo -u postgres psql -d posthouse -Atc 'SELECT count(*) FROM sending_histories'
```

The watch script tells Sentry when it stops, and the inbound one carries on. An
issue, "unit not running: posthouse-postfix-outbound.service", must appear, and an
email with it. `systemctl` must say `active`. Sentry's cron monitor may alert too,
if this runs as a check-in is due:

```sh
sudo systemctl stop posthouse-postfix-outbound
systemctl is-active postfix
sudo systemctl start posthouse-watch
sudo systemctl start posthouse-postfix-outbound
```

A security update leaves it running, on the new build. The package's install waits
for its restart. The two process numbers must differ, `active` must come twice, and
the last line must be `/usr/lib/postfix/sbin/master`, with no `(deleted)` after it:

```sh
systemctl show --property=MainPID posthouse-postfix-outbound
sudo apt-get install --reinstall --yes postfix
systemctl show --property=MainPID posthouse-postfix-outbound
systemctl is-active postfix posthouse-postfix-outbound
sudo sh -c 'readlink /proc/$(tr -d " " </var/spool/postfix-outbound/pid/master.pid)/exe'
```

A reboot does too. Do it at a quiet moment:

```sh
sudo systemctl reboot
```

Once it is back, it must say `active` twice, and list no failed unit:

```sh
systemctl is-active postfix posthouse-postfix-outbound
systemctl --failed
```
