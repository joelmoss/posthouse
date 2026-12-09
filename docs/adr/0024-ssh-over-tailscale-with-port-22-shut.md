# 0024. SSH over Tailscale, with port 22 shut

Accepted, 2026-12-07.

SSH reaches the servers only over Tailscale. Hetzner's Cloud Firewall keeps
port 22 shut to the internet and lets in only 25, 80, 443 and ICMP.
`bin/provision --public` opens 22 to the admin allowlist for one run: a new
server's first, before it has joined the tailnet, or the way back in when
Tailscale fails. That run shuts 22 again only after it has signed in over
the tailnet itself, so it can never shut Joel out.

## Why

- **The allowlist alone doesn't fit how Joel works.** His public address
  changes when he works from another network, or when his ISP hands out a
  new one. Each change would mean editing the allowlist and running
  Ansible before he could reach the server, and from a phone he couldn't
  do that at all.
- **Port 22 off the internet.** Open to everyone, SSH would still take only
  the admin user's key, but the servers hold other people's mail, so a
  serious sshd bug would be exposed to every scanner. Over Tailscale, sshd
  can't be reached from the internet at all, and the Mac's own address no
  longer matters.
- **The allowlist stays for what Tailscale can't do.** A new server isn't
  on the tailnet until Ansible has joined it, and a server can fall off it.
  The firewall is set through Hetzner's API from the Mac, so opening 22 to
  the allowlist works even while SSH is shut.

## Considered options

- **The allowlist alone:** no third party, but Joel gets shut out each time
  his address changes, and must run Ansible from the Mac to get back in.
- **Port 22 open to everyone, key only:** the simplest, but exposes sshd to
  the whole internet, and the logs fill with failed attempts.
- **WireGuard set up by hand:** no third party, but its keys, addresses and
  NAT traversal become ours to run.
- **Headscale (a self-hosted Tailscale coordination server):** removes the
  trust in Tailscale's company, but is one more server to run and secure.

## Consequences

- **A third party in the path.** Tailscale's coordination server decides
  which devices are on the tailnet, so in theory it could add one. It never
  sees the traffic, which WireGuard encrypts end to end. Tailnet Lock, which
  makes a new device need signing by a key Joel holds, closes the rest of
  that gap if it's ever wanted. Key-only SSH, with no root or password
  sign-in, stays behind Tailscale as the second layer.
- **Joining.** The `tailscale` role joins a server with a tagged,
  pre-approved, one-off auth key from Secret Manager
  ([ADR 0005](0005-secrets-and-private-config.md)), read only when the
  server isn't on the tailnet yet and passed to `tailscale up` on its
  input, so it never reaches the server's disk. A tagged device's key
  doesn't expire, so a server doesn't drop off the tailnet after 180 days.
  An auth key lasts at most 90 days, so a fresh one is made before building
  a server.
- **Names and host keys.** Ansible reaches a server by its full MagicDNS
  name, never a bare one the local network's DNS could answer. SSH records
  each server's host key under its inventory name, so the key learned on
  the first `--public` run is the one checked over the tailnet. A deleted
  server's key, and its device on the tailnet, must be removed before a
  server with the same name is built.
- **DNS and updates.** Tailscale is told not to change the server's DNS,
  which the mail edge's blocklist lookups rely on, and updates itself,
  since unattended-upgrades installs only Debian's security fixes.
- **When Tailscale is down.** `bin/provision --public` is the way back in.
  Hetzner's web console isn't, since the admin user has no password.
- **No port for Tailscale.** Tailscale's UDP port 41641 stays shut. The
  firewall lets replies to the server's own outgoing traffic back in, so
  Tailscale still connects directly: on the throwaway server, `tailscale
  ping` went direct over IPv6, not through a relay. A relayed connection
  would still work and still be encrypted, only slower.
