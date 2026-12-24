-- The histories an operator has turned sending on for (docs/sending-mail.md).
-- A backup can list as waiting a Delivery that had already gone, so a server
-- that was restored must send nothing until someone has looked. A restore
-- begins a new history (docs/adr/0026), which has no row here, so sending is
-- off with nothing to remember. It is off on a new server for the same reason.
CREATE TABLE sending_histories (
    history_id   uuid        PRIMARY KEY REFERENCES histories (id),
    turned_on_at timestamptz NOT NULL DEFAULT now()
);

-- The reason is the actor, 'operator: <reason>'.
CREATE TRIGGER audit AFTER INSERT OR UPDATE OR DELETE ON sending_histories
    FOR EACH ROW EXECUTE FUNCTION audit_row('', '');

-- Whether sending is on for the history the database is in now.
CREATE FUNCTION sending_is_on() RETURNS boolean
LANGUAGE sql VOLATILE AS $$
    SELECT EXISTS (
        SELECT 1 FROM sending_histories s
        JOIN histories h ON h.id = s.history_id
        JOIN database_timeline() t
          ON h.system_identifier = t.system_identifier AND h.timeline = t.timeline
    )
$$;
