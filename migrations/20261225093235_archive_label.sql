-- Every Mailbox has a sixth System label, Archive (docs/adr/0025).

-- Each Mailbox's next version, for the Labels it gains here, so its Devices sync them. This also
-- holds every Mailbox before the Labels, the order every other write takes them in.
SET LOCAL posthouse.actor = 'migration';
UPDATE mailboxes SET version = version + 1;

ALTER TABLE labels DROP CONSTRAINT labels_role_check;
ALTER TABLE labels ADD CONSTRAINT labels_role_check
    CHECK (role IN ('inbox', 'archive', 'sent', 'drafts', 'junk', 'trash'));

-- A Label a person named Archive becomes "Archive 2", or the next number free, on the same
-- Messages. Were it made the System label instead, the mail they chose for it could never again be
-- told from mail archived later.
UPDATE labels l
SET version = m.version,
    name = l.name || ' ' || (
        SELECT min(n) FROM generate_series(2, 2 + (
            SELECT count(*) FROM labels WHERE mailbox_id = l.mailbox_id)) AS n
        WHERE NOT EXISTS (
            SELECT FROM labels taken
            WHERE taken.mailbox_id = l.mailbox_id AND lower(taken.name) = 'archive ' || n))
FROM mailboxes m
WHERE m.id = l.mailbox_id AND lower(l.name) = 'archive';

INSERT INTO labels (mailbox_id, version, name, role)
SELECT id, version, 'Archive', 'archive' FROM mailboxes;

-- A System label can't be deleted while its Mailbox exists. The check waits for the end of the
-- transaction: by then a Mailbox being deleted, which takes its Labels with it, is gone.
CREATE FUNCTION labels_keep_system() RETURNS trigger
    LANGUAGE plpgsql AS $$
BEGIN
    IF EXISTS (SELECT 1 FROM mailboxes WHERE id = OLD.mailbox_id) THEN
        RAISE EXCEPTION 'A System label can''t be deleted while its Mailbox exists.'
            USING ERRCODE = 'restrict_violation';
    END IF;
    RETURN NULL;
END
$$;

CREATE CONSTRAINT TRIGGER keep_system AFTER DELETE ON labels
    DEFERRABLE INITIALLY DEFERRED
    FOR EACH ROW WHEN (OLD.role IS NOT NULL) EXECUTE FUNCTION labels_keep_system();

-- Nor renamed, nor lose its role, or it could then be deleted.
CREATE FUNCTION labels_guard_system() RETURNS trigger
    LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'A System label keeps its name and role.'
        USING ERRCODE = 'restrict_violation';
END
$$;

CREATE TRIGGER guard_system BEFORE UPDATE ON labels
    FOR EACH ROW WHEN (OLD.role IS NOT NULL
                       AND (NEW.name <> OLD.name OR NEW.role IS DISTINCT FROM OLD.role
                            OR NEW.mailbox_id <> OLD.mailbox_id))
    EXECUTE FUNCTION labels_guard_system();
