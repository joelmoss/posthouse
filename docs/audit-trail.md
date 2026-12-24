# Reading the audit trail

The audit trail records who created, changed or removed a Workspace's people
and setup, every sign-in and sign-out (build plan, step 5), and what an operator
did to a Delivery or a job. Until the
admin pages arrive in M2, it is read with SQL on the server. The table is
made in `migrations/0004_audit.sql`.

## What an entry holds

`audit_entries` has one row per change or event:

| Column | What |
| --- | --- |
| `at` | When. |
| `actor` | Who acted, in one of the forms below. |
| `workspace_id`, `user_id` | The Workspace and User it is about, where it is about one. |
| `table_name`, `row_id` | The row changed. For a sign-in or sign-out, the Device (`devices`) or Website session (`web_sessions`). |
| `action` | `create`, `update` or `delete` for a row; `sign_in`, `sign_in_failed` or `sign_out` for an event. |
| `before`, `after` | The changed columns, before and after. A secret column shows only as `"[secret]"`: `users.password_hash`, `passkeys.credential` and `dkim_keys.private_key`. A test in `tests/audit.rs` fails if any of them reaches an entry as anything else, or if a column of an audited table that sounds secret is on neither its list of secret columns nor its list of those that aren't. |
| `ip`, `user_agent` | Where the request came from, when a request made it. |

`row_id` is the row's primary key. The two tables keyed by two columns join
them with a comma, in the key's order: `workspace_members` as
`<workspace id>,<user id>`, and `mailbox_access` as `<mailbox id>,<user id>`.

Routine work changes `deliveries` and `jobs` constantly, so neither has a
trigger. The code records an operator's own action on one instead, in the same
transaction ([ADR 0028](adr/0028-operators-actions-audited-by-code.md)). When
Joel settles an uncertain Delivery, `table_name` is `deliveries`, `row_id` the
Delivery's ID, and `before` and `after` hold only its state. No other change to
a Delivery is recorded.

The actor is one of:

| Actor | Who |
| --- | --- |
| `user:<user id> device:<device id>` | A User, through an app |
| `user:<user id> web-session:<session id>` | A User, through the website |
| `sign-up: <ip>` | Someone signing up |
| `sign-in: <ip>` | Someone signing in who isn't known yet: every failed sign-in |
| `job: <kind> <id>` | A background job |
| `ingest: <queue id>` | The ingest worker, delivering the message Postfix queued under that ID; plain `ingest` when the ID couldn't be read. It writes only a Workspace's first key: mail itself isn't audited |
| `clean-up` | The hourly clean-up |
| `migration` | A migration that changes rows |
| `operator: <reason>` | A fix made by hand, or an [operator command](sending-mail.md#operator-commands) |

A sign-out is recorded whenever a Device or Website session ends: when it is
signed out, revoked because a used refresh token came back, removed by the
clean-up once it expired, or deleted with its User when a sign-up replaces
them or the clean-up removes an unverified one.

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

### One Workspace's trail, newest first

```sql
SELECT at, actor, table_name, action, before, after, ip
FROM audit_entries
WHERE workspace_id = '<workspace id>'
ORDER BY at DESC
LIMIT 100;
```

### One User's sign-ins, failed ones included

```sql
SELECT at, action, ip, user_agent
FROM audit_entries
WHERE user_id = '<user id>'
  AND action IN ('sign_in', 'sign_in_failed', 'sign_out')
ORDER BY at DESC;
```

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
