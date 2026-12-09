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
