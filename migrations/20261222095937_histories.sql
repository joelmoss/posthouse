-- Which history the database is in (docs/adr/0026). A restore from a backup
-- takes each Mailbox back to an earlier version, and the same version numbers
-- are then used again for other changes. So a version means something only
-- within one history, and a restore begins a new one.
--
-- Not audited: it is the server's own bookkeeping, one row for each restore.

-- The Postgres cluster the database is in, and its timeline, which goes up at
-- the end of every recovery. `pg_control_checkpoint()` has the timeline too,
-- but only from the first checkpoint after the recovery.
CREATE FUNCTION database_timeline(OUT system_identifier bigint, OUT timeline bigint)
LANGUAGE sql VOLATILE AS $$
    SELECT (pg_control_system()).system_identifier,
           ('x' || left(pg_walfile_name(pg_current_wal_insert_lsn()), 8))::bit(32)::bigint
$$;

CREATE TABLE histories (
    system_identifier bigint      NOT NULL,
    timeline          bigint      NOT NULL,
    -- Random, not the timeline itself: two restores of one backup can both
    -- take the same timeline.
    id                uuid        NOT NULL UNIQUE DEFAULT gen_random_uuid(),
    began_at          timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (system_identifier, timeline)
);
