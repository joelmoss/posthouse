# Reading the audit trail

The audit trail records who created, changed or removed a Workspace's people
and setup, every sign-in and sign-out (build plan, step 5), and what an operator
did to a Review, a Delivery or a job. It is read on the admin pages. The table is made in
`migrations/0004_audit.sql`.

## The admin page

Open `https://<the server's tailnet name>:8443/audit` from a device signed in
to Tailscale as someone allowed in
([ADR 0029](adr/0029-admin-pages-behind-tailscale-serve.md)). With `bin/dev
serve` running, `bin/dev admin` serves the same pages at
http://localhost:8091.

Entries are newest first, 50 to a page, and all times are in UTC. Every filter
is optional, and an entry must pass all of them:

| Filter | What it finds |
| --- | --- |
| Workspace | Entries about the Workspace with this name or ID. |
| Person | Entries about the User with this sign-in address or ID, and those they made. |
| Table | Entries about rows of one table. A failed sign-in is about none. |
| From, Until | Entries from the first time, up to but not including the second. |

A Workspace or User since deleted is still found, by the name or address the
trail holds.

The trail never covers mail, and the page makes sure of it. It shows the
values of the columns listed in `crates/server/src/admin/audit.rs`, which were
checked to hold no subject, content or recipient of a message. Any other
column, and the row ID of any other table, shows as "not shown". Add a new
audited table or column to that list once it has been checked.

Allowing or pausing a Workspace's sending is a change to `workspaces`: the actor
gives the reason, and `sending_allowed`, `sending_first_allowed_at` and
`sending_paused_at` say what changed and when. Setting its
[daily limit](sending-mail.md#the-daily-limit) is one too, and shows as
`daily_limit`. Turning the server's sending on adds a row to
`sending_histories`: the actor gives the reason, `history_id` says for which
History, and `turned_on_at` when. Of a Delivery, only `state` and
`handovers` are shown, since the rest of its row holds who the message is from and to.

Changing [the name of a Mailbox](sending-mail.md#the-name-in-from) is a change to `mailboxes`: the
actor is the User who did it, on the website, and `name` is what it was and is. It is the sender's
own name, so it is shown. Saving the same name again has no entry.

Deciding a [Review](domain-checks.md#deciding-one) is a change to `domain_reviews`: the actor says who
decided it and why, and `state` and `decided_at` say what they decided and when. The Deliveries that
fail when a Domain is decided against have no entries of their own.

A [Suppressed address](sending-mail.md#suppressed-addresses) is a row of `suppressed_addresses`. An
entry says for which Workspace one was added or cleared, and when. The actor is `ingest` when a
report added it, and gives the reason when an operator cleared it. Whose address it is shows only as
`"[secret]"` in the trail, as a secret column does, and as "not shown" on the page, since a message
was to them.

## What an entry holds

`audit_entries` has one row per change or event:

| Column | What |
| --- | --- |
| `at` | When. |
| `actor` | Who acted, in one of the forms below. |
| `workspace_id`, `user_id` | The Workspace and User it is about, where it is about one. |
| `table_name`, `row_id` | The row changed. For a sign-in or sign-out, the Device (`devices`) or Website session (`web_sessions`). |
| `action` | `create`, `update` or `delete` for a row; `sign_in`, `sign_in_failed` or `sign_out` for an event. |
| `before`, `after` | The changed columns, before and after. A secret column shows only as `"[secret]"`: `users.password_hash`, `passkeys.credential`, `dkim_keys.private_key`, `workspace_keys.key` and `suppressed_addresses.address`. A test in `tests/audit.rs` fails if any of them reaches an entry as anything else, or if a column of an audited table that sounds secret is on neither its list of secret columns nor its list of those that aren't. |
| `ip`, `user_agent` | Where the request came from, when a request made it. |

`row_id` is the row's primary key. The two tables keyed by two columns join
them with a comma, in the key's order: `workspace_members` as
`<workspace id>,<user id>`, and `mailbox_access` as `<mailbox id>,<user id>`.

Routine work changes `deliveries` and `jobs` constantly, so neither has a
trigger. The code records an operator's own action on one instead, in the same
transaction ([ADR 0028](adr/0028-operators-actions-audited-by-code.md)). When
[an uncertain Delivery is settled](sending-mail.md#uncertain-deliveries), on the admin pages or by a
command, `table_name` is `deliveries`, `row_id` the Delivery's ID, and `before` and `after` hold only
its state and, as `handovers`, which handover was in doubt. That number doesn't change, but a
Delivery can be settled at several. Entries from before the admin pages did this have only the state.
No other change to a Delivery is recorded.

The actor is one of:

| Actor | Who |
| --- | --- |
| `user:<user id> device:<device id>` | A User, through an app |
| `user:<user id> web-session:<session id>` | A User, through the website |
| `sign-up: <ip>` | Someone signing up |
| `sign-in: <ip>` | Someone signing in who isn't known yet: every failed sign-in |
| `job: <kind> <id>` | A background job |
| `ingest: <queue id>` | The ingest worker, delivering the message Postfix queued under that ID; plain `ingest` when the ID couldn't be read. It writes only a Workspace's first key, and an address that a report [suppresses](sending-mail.md#suppressed-addresses): mail itself isn't audited |
| `clean-up` | The hourly clean-up |
| `migration` | A migration that changes rows |
| `operator: <reason>` | A fix made by hand, or an [operator command](sending-mail.md#operator-commands) |
| `operator: <login>: <reason>` | A change made on the admin pages, by the person with this Tailscale login |

A sign-out is recorded whenever a Device or Website session ends: when it is
signed out, revoked because a used refresh token came back, removed by the
clean-up once it expired, or deleted with its User when a sign-up replaces
them or the clean-up removes an unverified one.

Running a dead job again, on the admin pages, is recorded as an `update` of
the `jobs` table. The entry names the job that is now due: the dead one, or the
one waiting with its key ([the job queue](job-queue.md#the-admin-page)). It
holds the job's kind, and its old and new time (`run_at`). For the dead one it
also holds its failed tries (`attempts`) and when it died (`dead_at`), before
and after. The `jobs` table has no audit
trigger, so the server's code writes this entry
([ADR 0028](adr/0028-operators-actions-audited-by-code.md)). No other change to
that table is recorded.

A failed sign-in is recorded only against a real User: a wrong password for
their sign-in address, or a passkey of theirs that didn't verify. An attempt
the rate limiter refuses is not recorded: it is turned away before any
password or passkey is checked, so it says nothing about a User.

Entries are kept in month partitions in the `audit` schema, which the hourly
clean-up adds three months ahead and drops once every entry in them is over
12 months old, so entries are kept between 12 and 13 months. Only
`posthouse_audit_prune` can drop them; the server's role, `posthouse_server`,
can only add and read entries.

## Fixing by hand

Reading needs no actor. Any fix that writes to an audited table does:

```sql
BEGIN;
SET LOCAL posthouse.actor = 'operator: <the reason for this fix>';
-- the fix
COMMIT;
```

## Queries

For questions the admin page has no filter for.

### The history of one row

For example, a Domain's stage changes, or an Address that went missing:

```sql
SELECT at, actor, action, before, after
FROM audit_entries
WHERE table_name = 'domains' AND row_id = '<domain id>'
ORDER BY at;
```

### What one Device or Website session did

```sql
SELECT at, workspace_id, table_name, action, after
FROM audit_entries
WHERE actor LIKE '%:<device or web session id>'
ORDER BY at DESC;
```

### What a sign-up replaced, or the clean-up removed

```sql
SELECT at, actor, table_name, row_id, before
FROM audit_entries
WHERE (actor LIKE 'sign-up%' OR actor = 'clean-up')
  AND action = 'delete'
ORDER BY at DESC
LIMIT 100;
```
