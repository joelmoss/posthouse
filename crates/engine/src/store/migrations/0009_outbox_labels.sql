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
