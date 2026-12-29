-- The addresses each Workspace can't send to (docs/sending-mail.md, "Suppressed addresses"), since
-- our own outbound Postfix reported that they don't exist.
--
-- It is a list of its own, and not read from `failed_recipients`, whose rows go with their Delivery
-- and so with its Mailbox. This goes only with its Workspace.
--
-- It begins empty. The reports filed before it are no use to it, since nothing kept of one says
-- whether the recipient was refused by name, or the message was refused for them all.
CREATE TABLE suppressed_addresses (
    -- Names the row in the audit trail, which must never hold the address.
    id            uuid        PRIMARY KEY DEFAULT uuidv7(),
    workspace_id  uuid        NOT NULL REFERENCES workspaces (id) ON DELETE CASCADE,
    -- In lower case as the server makes it (`address::ignoring_case`), which isn't always how
    -- `lower` does. Nothing else is ignored: a+b@ and a@ are two addresses.
    address       text        NOT NULL CHECK (address <> ''),
    suppressed_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (workspace_id, address)
);

-- The address is somebody a message was to, so an entry says only that it changed.
CREATE TRIGGER audit AFTER INSERT OR UPDATE OR DELETE ON suppressed_addresses
    FOR EACH ROW EXECUTE FUNCTION audit_row('address', '');

-- The server adds, reads and clears them. Nothing changes one.
REVOKE ALL ON suppressed_addresses FROM posthouse_server;
GRANT SELECT, INSERT, DELETE ON suppressed_addresses TO posthouse_server;
