-- Nudges (docs/specs/sync-protocol.md, section 8). Triggers send each one on
-- the `nudges` channel, as JSON, so a write nudges only once it commits, and
-- every write does, however it is made. The server listens and passes each to
-- the live connections it concerns (docs/receiving-mail.md).

-- A Mailbox has a new version: `{"mailbox": <id>, "version": <version>}`.
CREATE FUNCTION nudge_mailbox() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    PERFORM pg_notify('nudges', json_build_object(
        'mailbox', NEW.id, 'version', NEW.version)::text);
    RETURN NULL;
END
$$;

CREATE TRIGGER nudge AFTER UPDATE OF version ON mailboxes
    FOR EACH ROW WHEN (NEW.version IS DISTINCT FROM OLD.version)
    EXECUTE FUNCTION nudge_mailbox();

-- What a User can open changed: `{"user": <id>}`, which nudges `me`.
CREATE FUNCTION nudge_member() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP <> 'INSERT' THEN
        PERFORM pg_notify('nudges', json_build_object('user', OLD.user_id)::text);
    END IF;
    IF TG_OP <> 'DELETE' THEN
        PERFORM pg_notify('nudges', json_build_object('user', NEW.user_id)::text);
    END IF;
    RETURN NULL;
END
$$;

CREATE TRIGGER nudge AFTER INSERT OR UPDATE OR DELETE ON workspace_members
    FOR EACH ROW EXECUTE FUNCTION nudge_member();
CREATE TRIGGER nudge AFTER INSERT OR UPDATE OR DELETE ON mailbox_access
    FOR EACH ROW EXECUTE FUNCTION nudge_member();

-- A Mailbox's primary Address changed: every User who can open it is nudged
-- `me`, since `/v1/me` shows it.
CREATE FUNCTION nudge_primary_address() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    mailbox uuid;
BEGIN
    FOR mailbox IN
        SELECT OLD.mailbox_id WHERE TG_OP <> 'INSERT' AND OLD.is_primary
        UNION
        SELECT NEW.mailbox_id WHERE TG_OP <> 'DELETE' AND NEW.is_primary
    LOOP
        PERFORM pg_notify('nudges', json_build_object('user', user_id)::text)
        FROM mailbox_access WHERE mailbox_id = mailbox;
    END LOOP;
    RETURN NULL;
END
$$;

CREATE TRIGGER nudge AFTER INSERT OR UPDATE OR DELETE ON addresses
    FOR EACH ROW EXECUTE FUNCTION nudge_primary_address();

-- A Device was revoked: `{"device": <id>}`, which closes its socket at once,
-- not only when its access token expires.
CREATE FUNCTION nudge_revoked_device() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    PERFORM pg_notify('nudges', json_build_object('device', OLD.id)::text);
    RETURN NULL;
END
$$;

CREATE TRIGGER nudge AFTER DELETE ON devices
    FOR EACH ROW EXECUTE FUNCTION nudge_revoked_device();
