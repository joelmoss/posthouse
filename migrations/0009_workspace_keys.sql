-- Workspace keys (docs/adr/0018). Each Workspace's raw messages are
-- encrypted in object storage under keys derived from its own key: 256
-- random bits, made the first time it receives mail. Deleting a Workspace
-- deletes its key first, which makes its mail unreadable at once; a job
-- then removes the objects.

CREATE TABLE workspace_keys (
    workspace_id       uuid        PRIMARY KEY REFERENCES workspaces ON DELETE CASCADE,
    -- The key, encrypted with AES-256-GCM under the master key of
    -- `master_key_version`, with this nonce. The Workspace's ID is bound in
    -- as associated data, so a key can't be moved to another Workspace and
    -- still decrypt.
    key                bytea       NOT NULL,
    nonce              bytea       NOT NULL CHECK (length(nonce) = 12),
    master_key_version integer     NOT NULL CHECK (master_key_version > 0),
    created_at         timestamptz NOT NULL DEFAULT now()
);

-- The key is secret: entries only ever say it changed.
CREATE TRIGGER audit AFTER INSERT OR UPDATE OR DELETE ON workspace_keys
    FOR EACH ROW EXECUTE FUNCTION audit_row('key', '');

-- A Workspace deleted queues the job that removes its objects. The trigger
-- is on the Workspace, not its key, so a Workspace whose key was deleted
-- by hand earlier still has its objects removed.
CREATE FUNCTION workspace_deleted() RETURNS trigger
    LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO jobs (kind, payload, key)
    VALUES ('raw-delete', jsonb_build_object('workspace_id', OLD.id), 'raw-delete:' || OLD.id)
    ON CONFLICT (key) WHERE dead_at IS NULL DO NOTHING;
    RETURN NULL;
END
$$;

CREATE TRIGGER delete_objects AFTER DELETE ON workspaces
    FOR EACH ROW EXECUTE FUNCTION workspace_deleted();

-- A download asks whether a Mailbox holds a hash.
CREATE INDEX messages_raw_hash ON messages (mailbox_id, raw_hash);
