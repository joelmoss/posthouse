-- posthouse_server is the role the server signs in as, or is a member of
-- (0004). It may read and change every table but two: the audit trail, which
-- it may only add to and read (0004), and sqlx's record of the migrations,
-- which only the role that migrates may change.
--
-- On the local stack and in tests, the server signs in as a superuser, so
-- these grants matter only in production, where the deploy migrates as an
-- admin role and the server signs in as a member of posthouse_server
-- (docs/build-plan.md, step 10).
DO $$
DECLARE
    table_name text;
BEGIN
    FOR table_name IN
        SELECT c.relname FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
        WHERE n.nspname = 'public' AND c.relkind IN ('r', 'p')
          AND c.relname NOT IN ('audit_entries', '_sqlx_migrations')
    LOOP
        EXECUTE format(
            'GRANT SELECT, INSERT, UPDATE, DELETE ON public.%I TO posthouse_server',
            table_name
        );
    END LOOP;
END
$$;

-- And every table the role that migrates adds from now on. A table it hands
-- to another role, as 0004 did the audit trail's, keeps these grants, so such
-- a migration revokes what that role mustn't have.
ALTER DEFAULT PRIVILEGES IN SCHEMA public
    GRANT SELECT, INSERT, UPDATE, DELETE ON TABLES TO posthouse_server;

-- A serial column's sequence needs its own grant. (An identity column's
-- doesn't: Postgres doesn't check it.)
GRANT USAGE, SELECT ON ALL SEQUENCES IN SCHEMA public TO posthouse_server;
ALTER DEFAULT PRIVILEGES IN SCHEMA public
    GRANT USAGE, SELECT ON SEQUENCES TO posthouse_server;

-- In production, posthouse_audit_prune can create in public only so that
-- 0004 could hand it the audit trail. The server's Linux user can sign in
-- as that role, so it mustn't keep that right: anything it put in public,
-- a later migration might run as the role that migrates.
REVOKE CREATE ON SCHEMA public FROM posthouse_audit_prune;
