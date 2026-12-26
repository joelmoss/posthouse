-- The raw messages a Device has uploaded for a draft or a send (docs/specs/sync-protocol.md,
-- section 7), so that an Action may name one before any Message does. The object is stored as any
-- other raw message is.
--
-- One is needed for 24 hours after `held_at`, whether or not an Action has named it. The clean-up
-- job that comes with POST-77 deletes the row then, and the object if nothing else in the Workspace
-- needs it. So a row is also how that job hears of the raw messages that earlier saves of a draft
-- leave behind, which no Message names any more.
CREATE TABLE uploads (
    mailbox_id uuid        NOT NULL REFERENCES mailboxes ON DELETE CASCADE,
    -- SHA-256 of the raw message.
    raw_hash   bytea       NOT NULL CHECK (length(raw_hash) = 32),
    -- When its last byte arrived, or a Device was last told that the server has it.
    held_at    timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (mailbox_id, raw_hash)
);

CREATE INDEX uploads_age ON uploads (held_at);
