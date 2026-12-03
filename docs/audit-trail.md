# Reading the audit trail

The audit trail records who created, changed or removed a Workspace's people
and setup, and every sign-in and sign-out (build plan, step 5). Until the
admin pages arrive in M2, it is read with SQL on the server. These are the
queries most likely to be needed. They assume the table and columns step 5
plans: `audit_entries` with `at`, `actor`, `workspace_id`, `user_id`,
`table_name`, `row_id`, `action`, `before`, `after`, `ip` and `user_agent`.
Correct them here if the built table differs.

Reading needs no actor. Any fix that writes to an audited table does:

```sql
BEGIN;
SET LOCAL posthouse.actor = 'operator: <the reason for this fix>';
-- the fix
COMMIT;
```

## One Workspace's trail, newest first

```sql
SELECT at, actor, table_name, action, before, after, ip
FROM audit_entries
WHERE workspace_id = '<workspace id>'
ORDER BY at DESC
LIMIT 100;
```

## One User's sign-ins, failed ones included

```sql
SELECT at, action, ip, user_agent
FROM audit_entries
WHERE user_id = '<user id>'
  AND action IN ('sign_in', 'sign_in_failed', 'sign_out')
ORDER BY at DESC;
```

## The history of one row

For example, a Domain's stage changes, or an Address that went missing:

```sql
SELECT at, actor, action, before, after
FROM audit_entries
WHERE table_name = 'domains' AND row_id = '<domain id>'
ORDER BY at;
```

## What one Device or Website session did

```sql
SELECT at, workspace_id, table_name, action, after
FROM audit_entries
WHERE actor LIKE '%<device or web session id>%'
ORDER BY at DESC;
```

## What a sign-up replaced, or the clean-up removed

```sql
SELECT at, actor, table_name, row_id, before
FROM audit_entries
WHERE (actor LIKE 'sign-up%' OR actor = 'clean-up')
  AND action = 'delete'
ORDER BY at DESC
LIMIT 100;
```
