-- `/v1/me` lists every Address of a Mailbox, not only the primary one. So any Address that is added,
-- changed, moved or removed nudges `me` for every User who can open its Mailbox.
DROP TRIGGER nudge ON addresses;
DROP FUNCTION nudge_primary_address();

CREATE FUNCTION nudge_address() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    mailbox uuid;
BEGIN
    FOR mailbox IN
        SELECT OLD.mailbox_id WHERE TG_OP <> 'INSERT'
        UNION
        SELECT NEW.mailbox_id WHERE TG_OP <> 'DELETE'
    LOOP
        PERFORM pg_notify('nudges', json_build_object('user', user_id)::text)
        FROM mailbox_access WHERE mailbox_id = mailbox;
    END LOOP;
    RETURN NULL;
END
$$;

CREATE TRIGGER nudge AFTER INSERT OR UPDATE OR DELETE ON addresses
    FOR EACH ROW EXECUTE FUNCTION nudge_address();
