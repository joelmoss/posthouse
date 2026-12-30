-- The name of a Mailbox, which mail sent from it has in `From`.
--
-- The server gives one to every Mailbox it makes, and never takes one away. It is NULL only for one
-- from before this, or made by the build from before it, which a failed deploy goes back to. What a
-- name can be is decided in crates/server/src/mailbox_name.rs. The check here is only that it is
-- one line that names somebody: a control character, a line break or an `@` never gets in.
ALTER TABLE mailboxes ADD COLUMN name text
    CHECK (char_length(name) BETWEEN 1 AND 64 AND name = btrim(name)
           AND name !~ '[\u0001-\u001f\u007f-\u009f\u2028\u2029@]');

-- `/v1/me` shows it, so everybody who can open the Mailbox is nudged `me`. Its version stays, since
-- no mail in it has changed.
CREATE FUNCTION nudge_mailbox_name() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    PERFORM pg_notify('nudges', json_build_object('user', user_id)::text)
    FROM mailbox_access WHERE mailbox_id = NEW.id;
    RETURN NULL;
END
$$;

CREATE TRIGGER nudge_name AFTER UPDATE OF name ON mailboxes
    FOR EACH ROW WHEN (NEW.name IS DISTINCT FROM OLD.name)
    EXECUTE FUNCTION nudge_mailbox_name();
