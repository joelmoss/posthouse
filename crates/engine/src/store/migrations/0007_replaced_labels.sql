-- The ID of each System label that the server made again under another, and the one it has now. A
-- restore to before the migration that made it does this. An undo or a redo from before then still
-- names the old one.
CREATE TABLE replaced_labels (
    mailbox_id BLOB NOT NULL REFERENCES mailboxes (id) ON DELETE CASCADE,
    old BLOB NOT NULL,
    new BLOB NOT NULL,
    PRIMARY KEY (mailbox_id, old)
) STRICT, WITHOUT ROWID;
