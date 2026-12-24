# 0029. Admin pages on a Unix socket, behind `tailscale serve`

Accepted, 2026-12-22.

The server serves the admin pages on a Unix socket, `/run/posthouse/admin.sock`,
and on no port. `tailscale serve` answers on the tailnet, on port 8443 with a
certificate of its own, and passes each request to the socket. It says who the
request is from in the `Tailscale-User-Login` header.

The server believes that header only because of who can connect. It takes
connections from root, which tailscaled runs as, and from its own Linux user,
and closes any other before reading a byte. A request is then refused unless
it names exactly one login, and that login is on the list in
`POSTHOUSE_ADMIN_LOGINS`. The list is private config
([ADR 0005](0005-secrets-and-private-config.md)). With no admin settings at
all the pages are off, and with only some of them the server won't start.

## Why it fails closed

- **A header forged by a browser.** Serve removes any `Tailscale-User-*`
  header it is sent before it adds its own.
- **A header forged by another process on the server, or through Caddy.** Caddy,
  Postfix and Rspamd run as other users, so they can't connect. The socket's
  folder shuts them out, and the server checks the user of each connection
  itself in case the folder's rights are ever wrong. Root, and the server's own
  user, could already change the database directly.
- **A tagged device, which has no user.** Serve sends no login, so it is
  refused. That includes the server itself.
- **Funnel, Tailscale's way to put a port on the internet, turned on by
  mistake.** Its requests carry no login either. Ansible turns it off again
  for this port.
- **tailscaled down.** Nothing else can connect, so the pages don't answer.
- **Listening on the wrong address.** A Unix socket has no address on any
  network, so no wrong setting can put the pages on the internet.

## Considered options

- **Serve in front of a port on loopback:** the common setup, but any process
  on the server could connect and send the header itself. Tailscale's own docs
  warn of it.
- **Listening on the tailnet address, and asking tailscaled who each address
  is (`whois`):** there is no header to forge, and a request that came through
  Caddy or the public address would find nobody. But the server would have to
  listen on an address that exists only once tailscaled is up, so a reboot
  could leave the pages, or the whole server, down. A wrong address would
  put the listener on the internet, with only the lookup to refuse it. The
  pages would be plain HTTP unless the server also fetched certificates, and
  the server would depend on tailscaled's local API.
- **The website's own sign-in, with a list of staff:** a stolen session or a
  bug in the website would then open every Workspace's audit trail.

## Consequences

- **Changes from other sites.** A post must come from the pages' own address
  (`POSTHOUSE_ADMIN_ORIGIN`), by the same check the website uses. Being on the
  tailnet is not enough, since Joel's browser is on it whichever site asks.
  The pages can't be shown in another site's frame.
- **Who made a change.** The actor is `operator: <login>: <reason>`.
- **HTTPS certificates must be on for the tailnet.** Tailscale gets them from
  Let's Encrypt, so the server's tailnet name appears in the public logs of
  certificates. The name is no secret, and reaches nothing from outside.
- **Tailscale 1.104.4 or later.** Earlier versions had a security hole in
  serving Unix sockets (TS-2026-016). It needed someone who could change
  serve's settings or the socket's folder, which here only root and the
  server's own user can. Ansible checks the version all the same.
- **Trust in Tailscale's company grows a little** from
  [ADR 0024](0024-ssh-over-tailscale-with-port-22-shut.md): it says who is
  asking, as well as which devices are on the tailnet. SSH still needs a key.
- **On a Mac,** `bin/dev admin` stands in for Tailscale.
