-- The clean-up of stored raw messages that nothing needs (docs/deleted-mail.md,
-- crates/server/src/storage/clean_up.rs).

-- The raw messages whose removal has begun and isn't known to have ended. A row is written before
-- its object is deleted, with its `uploads` rows removed, and goes once the object has. One that
-- stays is of a job that stopped part-way, or whose delete had no clear answer: it may still land,
-- so for a few minutes nothing may rely on the object. After that the job tries again.
CREATE TABLE raw_removals (
    workspace_id uuid        NOT NULL REFERENCES workspaces ON DELETE CASCADE,
    -- SHA-256 of the raw message.
    raw_hash     bytea       NOT NULL CHECK (length(raw_hash) = 32),
    -- When it last began.
    began_at     timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (workspace_id, raw_hash)
);

-- What must be in object storage, and why: the one rule for what the clean-up keeps for as long as
-- it takes, and for what `missing-raw` looks for after a restore. A Delivery needs its raw message
-- even once its Message has been deleted for good.
CREATE VIEW needed_raw AS
    SELECT b.workspace_id, m.raw_hash, 'message' AS needed_by
    FROM messages m JOIN mailboxes b ON b.id = m.mailbox_id
    UNION ALL
    SELECT workspace_id, raw_hash, 'delivery'
    FROM deliveries WHERE state IN ('waiting', 'handing_over', 'uncertain');

-- The clean-up asks whether an unfinished Delivery needs a raw message.
CREATE INDEX deliveries_unfinished ON deliveries (workspace_id, raw_hash)
    WHERE state IN ('waiting', 'handing_over', 'uncertain');

-- From here on a row is written for every raw message about to be stored or named, arriving mail
-- included, and not only for a Device's uploads.
COMMENT ON TABLE uploads IS
    'Raw messages needed for 24 hours after held_at, whether or not a Message names them';
