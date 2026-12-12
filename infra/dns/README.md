# DNS

Every DNS record for `posthouse.email` and `posthousemail.net` is in
`dnsconfig.js`, applied to Cloudflare with
[DNSControl](https://docs.dnscontrol.org/). The decisions are in
`docs/build-plan.md`, under "HTTPS and DNS".

- **The file owns both zones.** An apply removes any record that isn't in
  it, except under `*.dkim.posthousemail.net`, where the server publishes
  customers' DKIM keys, and throwaway servers' names,
  `*.test.posthousemail.net`, which are added by hand for a run and
  removed after it. A preview still lists those it keeps, so one left
  behind is seen. Any other
  record added by hand in Cloudflare shows up in the preview, to be deleted.
- **Every record is unproxied**: Cloudflare serves it as it is, not through
  its proxy, which is its default.
- **CAA allows only Let's Encrypt, which Caddy uses.** But while a zone has
  Cloudflare's Universal SSL on, Cloudflare adds CAA entries for its own
  certificate authorities to every answer, and DNSControl can't see or
  remove them. Universal SSL is off for `posthousemail.net`, which is for
  mail and never proxied, so its answer holds only Let's Encrypt. It stays
  on for `posthouse.email`, so its website could be proxied later, and its
  answer lists Cloudflare's authorities too.
- **The server's IP addresses aren't in this repository.** `dnsconfig.js`
  reads them from a JSON file, `{"ipv4": "...", "ipv6": "..."}`, whose path
  `bin/dns` passes in: `dns/addresses.json` in `posthouse-ops`.
  `test-addresses.json` holds documentation addresses, for CI.

## Running it

```sh
bin/dns          # show what would change, changing nothing
bin/dns --apply  # show what would change, ask, then change it
```

`bin/dns` runs on Joel's Mac. It needs:

- Homebrew's DNSControl (`brew install dnscontrol`), at least the version in
  `dnscontrol-version`;
- `posthouse-ops` beside this repository, as for `bin/provision`, or
  `POSTHOUSE_OPS` set to its checkout;
- a `gcloud` sign-in that can read `cloudflare-dns-token` from Secret Manager:
  a Cloudflare token with DNS edit and zone read on both zones, used only
  from the Mac. The server's own `cloudflare-token` can edit only
  `posthousemail.net`'s DNS.

`bin/dns` writes DNSControl's credentials to a temporary file that reads the
token from the environment, so no file holds it.

## Checks

CI runs `dnscontrol check` with the test addresses, at the version in
`dnscontrol-version`, when a pull request or a push to main changes
`infra/dns/`, `bin/dns` or the workflow. It has no token, so it can't see
the live zones: a record changed by hand in Cloudflare shows only in
`bin/dns`'s preview.

To move to a new DNSControl version, change `dnscontrol-version` and
`DNSCONTROL_SHA256` in `.github/workflows/dns.yml` together, from the
release's `checksums.txt`.
