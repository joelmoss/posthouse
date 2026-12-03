-- The audit trail: who created, changed or removed a Workspace's people and
-- setup, and every sign-in and sign-out (docs/build-plan.md, step 5).
--
-- A trigger on each audited table writes the entries, so migrations and fixes
-- made by hand are caught too (docs/adr/0015). Every transaction that writes
-- to an audited table names who is acting first:
--
--     SET LOCAL posthouse.actor = 'operator: <the reason for this fix>';
--
-- and the trigger refuses the write if it doesn't. A migration that changes
-- rows in an audited table sets 'migration'.
--
-- Entries are kept 12 months, past the deletion of what they are about
-- (docs/adr/0016), so nothing here refers to the tables it describes.

-- Roles belong to the whole Postgres server, not one database, and test
-- databases are migrated side by side, so each is made only if missing.
--
-- posthouse_audit_prune owns the audit table and is used only to add and drop
-- its month partitions. posthouse_server is the role the server signs in as,
-- or is a member of, and may only add and read entries. Production gives
-- them a login (docs/build-plan.md, step 10).
DO $$
DECLARE
    role_name text;
BEGIN
    FOREACH role_name IN ARRAY ARRAY['posthouse_audit_prune', 'posthouse_server'] LOOP
        BEGIN
            EXECUTE format('CREATE ROLE %I NOLOGIN', role_name);
        EXCEPTION WHEN duplicate_object OR unique_violation THEN
            NULL;
        END;
    END LOOP;
END
$$;

CREATE TABLE audit_entries (
    id           uuid        NOT NULL DEFAULT uuidv7(),
    at           timestamptz NOT NULL DEFAULT now(),
    -- Who acted, in one of these forms:
    --   user:<id> device:<id>        a User, through an app on a Device
    --   user:<id> web-session:<id>   a User, through the website
    --   sign-up: <ip>                someone signing up
    --   sign-in: <ip>                someone signing in, not yet known
    --   job: <kind> <id>             a background job
    --   clean-up                     the hourly clean-up
    --   migration                    a migration
    --   operator: <reason>           a fix made by hand
    actor        text        NOT NULL CHECK (actor ~ (
                     '^(user:[0-9a-f-]{36} (device|web-session):[0-9a-f-]{36}'
                     '|sign-(up|in): [0-9a-fA-F.:]+'
                     '|job: [a-z_-]+ \S+'
                     '|clean-up|migration'
                     '|operator: \S.*)$')),
    -- The Workspace and User the entry is about, where it is about one.
    workspace_id uuid,
    user_id      uuid,
    -- The row changed: its primary key, with the columns of a two-column key
    -- joined by a comma, in the key's order.
    table_name   text,
    row_id       text,
    action       text        NOT NULL
                             CHECK (action IN ('create', 'update', 'delete',
                                               'sign_in', 'sign_in_failed', 'sign_out')),
    -- For a change, the changed columns before and after it. A secret column
    -- shows as "[secret]", so an entry says it changed but never what to.
    before       jsonb,
    after        jsonb,
    -- When a request made it.
    ip           inet,
    user_agent   text,
    PRIMARY KEY (id, at)
) PARTITION BY RANGE (at);

CREATE INDEX audit_entries_workspace ON audit_entries (workspace_id, at);
CREATE INDEX audit_entries_user ON audit_entries (user_id, at);
CREATE INDEX audit_entries_row ON audit_entries (table_name, row_id, at);

-- Only the prune role may drop partitions, so the server can't erase its own
-- trail. The partitions live in their own schema, which that role owns.
CREATE SCHEMA audit AUTHORIZATION posthouse_audit_prune;
ALTER TABLE audit_entries OWNER TO posthouse_audit_prune;
REVOKE ALL ON audit_entries FROM PUBLIC;
GRANT SELECT, INSERT ON audit_entries TO posthouse_server;

-- Makes sure there is a partition for the month of `day` and the three after
-- it. Partitions are UTC months, so `day` is a UTC date: current_date follows
-- the session's time zone, and near midnight on the 1st could name the wrong
-- month. A write with no partition for its month would fail, so the clean-up
-- runs this every hour.
CREATE FUNCTION audit_add_months(day date) RETURNS void
    LANGUAGE plpgsql AS $$
DECLARE
    month date := date_trunc('month', day);
BEGIN
    FOR i IN 0..3 LOOP
        EXECUTE format(
            'CREATE TABLE IF NOT EXISTS audit.%I PARTITION OF audit_entries
             FOR VALUES FROM (%L) TO (%L)',
            'entries_' || to_char(month, 'YYYY_MM'),
            month::timestamp AT TIME ZONE 'UTC',
            (month + interval '1 month')::timestamp AT TIME ZONE 'UTC');
        month := month + interval '1 month';
    END LOOP;
END
$$;

-- Drops the partitions whose every entry is more than 12 months older than
-- `day`.
CREATE FUNCTION audit_drop_months(day date) RETURNS void
    LANGUAGE plpgsql AS $$
DECLARE
    partition_name text;
BEGIN
    FOR partition_name IN
        SELECT c.relname FROM pg_inherits i
        JOIN pg_class c ON c.oid = i.inhrelid
        WHERE i.inhparent = 'audit_entries'::regclass
          AND to_date(substring(c.relname FROM 'entries_(\d{4}_\d{2})'), 'YYYY_MM')
              + interval '1 month' <= day - interval '12 months'
    LOOP
        EXECUTE format('DROP TABLE audit.%I', partition_name);
    END LOOP;
END
$$;

ALTER FUNCTION audit_add_months(date) OWNER TO posthouse_audit_prune;
ALTER FUNCTION audit_drop_months(date) OWNER TO posthouse_audit_prune;
REVOKE ALL ON FUNCTION audit_add_months(date), audit_drop_months(date) FROM PUBLIC;

-- The first months' partitions, owned by the prune role like every later one.
SET LOCAL ROLE posthouse_audit_prune;
SELECT audit_add_months((now() AT TIME ZONE 'UTC')::date);
RESET ROLE;

-- Hides a secret column's value.
CREATE FUNCTION audit_hide(r jsonb, secret text[]) RETURNS jsonb
    LANGUAGE sql IMMUTABLE STRICT AS $$
    SELECT jsonb_object_agg(key, CASE
               WHEN key = ANY(secret) AND value <> 'null' THEN '"[secret]"'::jsonb
               ELSE value END)
    FROM jsonb_each(r)
$$;

-- The trigger on each audited table. Its two arguments list, comma-separated,
-- the table's secret columns, shown only as "[secret]", and its bookkeeping
-- columns, such as when a Device was last seen: an update that changes only
-- those writes no entry.
CREATE FUNCTION audit_row() RETURNS trigger
    LANGUAGE plpgsql AS $$
DECLARE
    actor text := nullif(current_setting('posthouse.actor', true), '');
    secret text[] := string_to_array(TG_ARGV[0], ',');
    bookkeeping text[] := string_to_array(TG_ARGV[1], ',');
    old_row jsonb;
    new_row jsonb;
    subject jsonb;
    before jsonb;
    after jsonb;
    row_key text;
BEGIN
    IF actor IS NULL THEN
        RAISE EXCEPTION 'no actor for this write to %', TG_TABLE_NAME
            USING ERRCODE = 'insufficient_privilege',
                  HINT = 'Name who is acting first: SET LOCAL posthouse.actor = ''operator: <reason>''.';
    END IF;
    IF TG_OP <> 'INSERT' THEN
        old_row := to_jsonb(OLD);
    END IF;
    IF TG_OP <> 'DELETE' THEN
        new_row := to_jsonb(NEW);
    END IF;
    subject := coalesce(new_row, old_row);

    IF TG_OP = 'UPDATE' THEN
        SELECT jsonb_object_agg(key, old_row -> key), jsonb_object_agg(key, new_row -> key)
        INTO before, after
        FROM jsonb_object_keys(new_row - bookkeeping) AS key
        WHERE old_row -> key IS DISTINCT FROM new_row -> key;
        IF before IS NULL THEN
            RETURN NULL;
        END IF;
    ELSE
        before := old_row;
        after := new_row;
    END IF;

    SELECT string_agg(subject ->> a.attname, ',' ORDER BY k.position)
    INTO row_key
    FROM pg_index i
    CROSS JOIN LATERAL unnest(i.indkey::int2[]) WITH ORDINALITY AS k(attnum, position)
    JOIN pg_attribute a ON a.attrelid = i.indrelid AND a.attnum = k.attnum
    WHERE i.indrelid = TG_RELID AND i.indisprimary;

    INSERT INTO audit_entries
        (actor, workspace_id, user_id, table_name, row_id, action, before, after, ip, user_agent)
    VALUES (
        actor,
        (CASE TG_TABLE_NAME WHEN 'workspaces' THEN subject ->> 'id' ELSE subject ->> 'workspace_id' END)::uuid,
        (CASE TG_TABLE_NAME WHEN 'users' THEN subject ->> 'id' ELSE subject ->> 'user_id' END)::uuid,
        TG_TABLE_NAME,
        row_key,
        CASE TG_OP WHEN 'INSERT' THEN 'create' WHEN 'UPDATE' THEN 'update' ELSE 'delete' END,
        audit_hide(before, secret),
        audit_hide(after, secret),
        nullif(current_setting('posthouse.ip', true), '')::inet,
        nullif(current_setting('posthouse.user_agent', true), ''));
    RETURN NULL;
END
$$;

CREATE TRIGGER audit AFTER INSERT OR UPDATE OR DELETE ON workspaces
    FOR EACH ROW EXECUTE FUNCTION audit_row('', '');
CREATE TRIGGER audit AFTER INSERT OR UPDATE OR DELETE ON workspace_members
    FOR EACH ROW EXECUTE FUNCTION audit_row('', '');
CREATE TRIGGER audit AFTER INSERT OR UPDATE OR DELETE ON users
    FOR EACH ROW EXECUTE FUNCTION audit_row('password_hash', '');
-- The stored passkey changes with each use, as its use count does, so it is
-- bookkeeping, and too bulky to copy into entries.
CREATE TRIGGER audit AFTER INSERT OR UPDATE OR DELETE ON passkeys
    FOR EACH ROW EXECUTE FUNCTION audit_row('credential', 'credential,last_used_at');
CREATE TRIGGER audit AFTER INSERT OR UPDATE OR DELETE ON devices
    FOR EACH ROW EXECUTE FUNCTION audit_row('', 'last_seen_at');
CREATE TRIGGER audit AFTER INSERT OR UPDATE OR DELETE ON domains
    FOR EACH ROW EXECUTE FUNCTION audit_row('', '');
CREATE TRIGGER audit AFTER INSERT OR UPDATE OR DELETE ON addresses
    FOR EACH ROW EXECUTE FUNCTION audit_row('', '');
-- Its version moves with every change to the mail in it.
CREATE TRIGGER audit AFTER INSERT OR UPDATE OR DELETE ON mailboxes
    FOR EACH ROW EXECUTE FUNCTION audit_row('', 'version,pruned_through');
CREATE TRIGGER audit AFTER INSERT OR UPDATE OR DELETE ON mailbox_access
    FOR EACH ROW EXECUTE FUNCTION audit_row('', '');
