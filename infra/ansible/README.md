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

## What it sets up

`site.yml` runs these, in order:

1. **`cloud_firewall`**: Hetzner's Cloud Firewall, set through Hetzner's API
   from the Mac. It lets in 25, 80 and 443 from anywhere, and ICMP so ping
   and path MTU discovery work. It lets in 22 only from
   `posthouse_admin_allowlist`. All other incoming traffic is dropped, and
   outgoing traffic is open.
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

**`secret_file`** installs one secret from Secret Manager on the server as a
file only root can read, in `/etc/posthouse/secrets/`, under its own name.
A systemd service loads the file with `LoadCredential=`. The roles that come
next use it like this:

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
each read. Store each secret without a trailing newline:

```sh
printf %s "$value" | gcloud secrets create NAME --data-file=- --project=PROJECT
```

## Running it

You need `uv`, the Google Cloud CLI, and `posthouse-ops` cloned beside this
repository (or set `POSTHOUSE_OPS` to its path).

```sh
gcloud auth login        # when the sign-in has run out
bin/provision --check --diff
bin/provision
```

`--check` previews changes to a server that is already built. On a blank
server it stops early, since most steps depend on earlier ones having really
run, so build a new server without it.

`bin/provision` installs the pinned Ansible (`requirements.txt`) and its
collections (`requirements.yml`), then runs `site.yml`. Any
`ansible-playbook` options are passed through.

These secrets must be in Secret Manager:

| Secret | What it is |
| --- | --- |
| `hcloud-token` | A Hetzner Cloud API token for the server's project, with read and write access. |

## Checking it

```sh
infra/ansible/test/run
```

This runs `ansible-lint` and the lookup's tests. It then applies the base
role twice to a Debian 13 container running systemd. The second run must
change nothing, and `test/verify.yml` then checks SSH, sudo, the log cap,
the update settings and an installed secret. CI runs the same script.

A container can't test swap, the hostname, time sync, the Cloud Firewall or
the switch from root to the admin user. To check those, build a throwaway
server from blank (posthouse-ops' runbook has the steps) and confirm:

- `bin/provision` builds it, and a second `bin/provision` reports
  `changed=0`.
- `ssh root@HOST` and a password sign-in are both refused. From an address
  outside the allowlist, port 22 doesn't answer at all.
- `swapon --show` lists the 2 GB swap file, `journalctl --disk-usage` stays
  under 1 GB, and `unattended-upgrade --dry-run --debug` lists only
  `Debian-Security` origins.
- The secrets project's audit log (Logs Explorer, `protoPayload.methodName`
  ending `AccessSecretVersion`) shows the run's read of `hcloud-token`.
