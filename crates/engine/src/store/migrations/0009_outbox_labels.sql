-- The outbox's Actions that make, rename or delete a Label, and which, to find what lies over the
-- Labels and over every Message that carries one that goes.
--
-- An engine from before this can't read those Actions. This version keeps it from opening a store
-- that may hold some.
CREATE TABLE outbox_labels (
    mailbox_id BLOB NOT NULL,
    position INTEGER NOT NULL REFERENCES outbox (position) ON DELETE CASCADE,
    label_id BLOB NOT NULL,
    PRIMARY KEY (mailbox_id, position)
) STRICT, WITHOUT ROWID;

CREATE INDEX outbox_labels_by_position ON outbox_labels (position);

-- The position of the last Action that had joined the outbox when the Label came, or of the one that
-- made it here. Those after it were taken by someone who could see the Label.
ALTER TABLE labels ADD COLUMN came_after INTEGER NOT NULL DEFAULT 0;
