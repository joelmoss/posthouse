-- The addresses each Workspace can't send to (docs/sending-mail.md, "Suppressed addresses"), since
-- our own outbound Postfix reported that they don't exist.
--
-- It is a list of its own, and not read from `failed_recipients`, whose rows go with their Delivery
-- and so with its Mailbox. This goes only with its Workspace.
CREATE TABLE suppressed_addresses (
    -- Names the row in the audit trail, which must never hold the address.
    id            uuid        PRIMARY KEY DEFAULT uuidv7(),
    workspace_id  uuid        NOT NULL REFERENCES workspaces (id) ON DELETE CASCADE,
    -- In lower case, since case is ignored. Nothing else is: a+b@ and a@ are two addresses.
    address       text        NOT NULL CHECK (address <> '' AND address = lower(address)),
    suppressed_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (workspace_id, address)
);

-- The address is somebody a message was to, so an entry says only that it changed.
CREATE TRIGGER audit AFTER INSERT OR UPDATE OR DELETE ON suppressed_addresses
    FOR EACH ROW EXECUTE FUNCTION audit_row('address', '');

-- The server adds, reads and clears them. Nothing changes one.
REVOKE ALL ON suppressed_addresses FROM posthouse_server;
GRANT SELECT, INSERT, DELETE ON suppressed_addresses TO posthouse_server;

-- Those in the reports kept already, by the rule in `crates/server/src/suppressed.rs`.
SET LOCAL posthouse.actor = 'migration';
INSERT INTO suppressed_addresses (workspace_id, address, suppressed_at)
SELECT d.workspace_id, lower(f.recipient), min(r.created_at)
FROM failed_recipients f
JOIN delivery_reports r USING (delivery_id, raw_hash)
JOIN deliveries d ON d.id = f.delivery_id
WHERE r.from_postfix AND f.status IN ('5.1.1', '5.1.10') AND f.reply_code BETWEEN 500 AND 599
GROUP BY 1, 2;
