# DNS

The DNS records for `posthouse.email` and `posthousemail.net` are in `dnsconfig.js`, applied to
Cloudflare with [DNSControl](https://docs.dnscontrol.org/). The decisions are in
`docs/build-plan.md`, under "HTTPS and DNS".

- **The file owns both zones.** An apply removes any record that isn't in it, except:
  - under `*.dkim.posthousemail.net`, where the server publishes customers' DKIM keys;
  - throwaway servers' names, `*.test.posthousemail.net`, which are added by hand for a run and
    removed after it;
  - the MX records of `posthousemail.net` itself and `cf2024-1._domainkey` there, which are
    Cloudflare's own (below).

  A preview still lists those of the first two that it keeps, so one left behind is seen. Any other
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
- **That file also turns on `posthouse.email`'s mail records,** once it has the entry that
  [adding the Domain](#posthouseemails-own-mail) prints. Without the entry the zone has none, so
  taking it out again would delete them all.
- **`postmaster@` and `abuse@posthousemail.net` are forwarded by Cloudflare's Email Routing** to an
  address of Joel's at another provider, so what other mail providers tell us about our sending
  server comes even when that server is down. The two rules and where they forward to are only in
  Cloudflare, under Compute, Email Service, Email Routing. Its catch-all rule stays off.
  Joel signs in to that Cloudflare account, the one that serves both zones.
  Cloudflare made its MX and DKIM records and locks them. DNSControl can't see a locked record, so
  they aren't in `dnsconfig.js`, and an apply leaves them. The SPF record is in it.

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
- a `gcloud` sign-in, as `posthouse_secrets_account` in its settings, that can read `cloudflare-dns-token` from Secret Manager:
  a Cloudflare token with DNS edit and zone read on both zones, used only
  from the Mac. The server's own `cloudflare-token` can edit only
  `posthousemail.net`'s DNS.

`bin/dns` writes DNSControl's credentials to a temporary file that reads the
token from the environment, so no file holds it.

## `posthouse.email`'s own mail

Our own mail is on Posthouse, in a Workspace of its own (build plan, "Sending setup", step 5).
Sign-up refuses our own domains, so an operator command makes it, for a User who is here already.
They keep their Sign-in address and their other Workspaces, and read both Mailboxes with one
sign-in.

**No account that Posthouse runs on may depend on a `posthouse.email` address:** not DNS or the
domain registrar, hosting, secrets, error alerts or code, neither to sign in, nor to recover the
account, nor to be told of a problem. If the server is down, so is that address, and those accounts
are what bring it back. Each uses an address at another provider.

### Setting it up

Do these in order. The server must already run a version that has `add-own-domain`, and the Mac app
must be one that shows two Mailboxes.

1. **Add the Domain,** from the Mac. The second address is the one Joel signs in with now, and what
   follows it is [the name that people see](../../docs/sending-mail.md#the-name-in-from) on mail from
   the new Mailbox, in quotes if it has a space:

   ```sh
   bin/operator add-own-domain joel@posthouse.email <Sign-in address> "Joel Moss" "our own mail"
   ```

   It says the Address is added, and with which name, and prints an entry that starts
   `"posthouse.email": {`. If the name is wrong, change it on the website's home page. The Mac app
   shows the new, empty Mailbox by itself, and the website's home page lists `posthouse.email` as
   Unverified. **There are now 14 days to get it Verified.** After that the clean-up deletes this
   Workspace, but not the User or their other Workspaces. If that happens, start again from here:
   the new Domain has another ID and token.
2. **Put the entry in `dns/addresses.json`** in `posthouse-ops`, inside the braces, with a comma
   between it and what is there. If it has been lost, run the command again: it changes nothing, and
   prints the entry with the Domain's stage. Commit the file.
3. **See what would change,** with `bin/dns`. It lists 7 new records for `posthouse.email`, and
   nothing else for either zone: TXT at `_posthouse`, `_dmarc` and the domain itself, CNAMEs at
   `ph1._domainkey` and `ph2._domainkey`, and two MX records.
4. **Publish them,** with `bin/dns --apply`, and `y`. It says each was created.
5. **Open the Domain on the website,** from the home page. Opening it checks the records, and it
   becomes Verified. Leave the page open: within a minute or two the DKIM keys are published and it
   becomes Receiving, with every record found. With the page shut, the hourly Check does the same.
   If it stays Unverified with its Ownership record found, the page says it is waiting for the
   blocklist.
6. **Send it a message** from another provider, to `joel@posthouse.email`, then one to
   `postmaster@posthouse.email`. Both arrive in the new Mailbox. `postmaster@` and `abuse@` were
   made when the Domain became Verified.
7. **Stop here until the server can send.** Allowing a Workspace isn't enough. Without both of these
   the server accepts a message, the app shows it under Sent, and its Delivery waits:
   - the outbound Postfix is
     [set up and checked](../ansible/README.md#checking-the-outbound-postfix-on-production);
   - sending is [turned on](../../docs/sending-mail.md#turning-sending-on) for the whole server.
     After a restore of the database, first
     [settle what was waiting](../../docs/sending-mail.md#after-a-restore), or somebody may get
     a second copy.
8. **Let it send.** It can't until then, whatever the User's other Workspace may do:

   ```sh
   bin/operator allow-sending posthouse.email "our own mail"
   ```

   It says the Workspace may send. Send a message from the new Mailbox to another provider, and look
   at its headers there: SPF, DKIM and DMARC all say `pass`.

DMARC reports then come to `postmaster@posthouse.email`, about one a day from each large provider.

**Why the records go in all at once.** Customers move their MX last, so that mail keeps arriving at
their old provider. `posthouse.email` has none. Until the Domain is Verified the server refuses its
mail, but it does already: with no MX record, senders try the website's address, which is the same
server. The two DKIM CNAMEs point at nothing until the keys are published, which matters only to
mail we send, and none goes before then.

## Checks

CI runs `dnscontrol check` with the test addresses, at the version in
`dnscontrol-version`, when a push to main changes `infra/dns/`, `bin/dns`
or the workflow. It has no token, so it can't see the live zones: a record
changed by hand in Cloudflare shows only in `bin/dns`'s preview.

To move to a new DNSControl version, change `dnscontrol-version` and
`DNSCONTROL_SHA256` in `.github/workflows/dns.yml` together, from the
release's `checksums.txt`.
