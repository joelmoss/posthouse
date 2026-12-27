-- Which text of a draft each change of its Labels was for (docs/engine.md, "Drafts"). An undo or a
-- redo is for the same, or for what this Mac has saved in its place since. `at` is what the app
-- names the change by. The newest of these are kept, and `drafts_forgotten` says how far the rest
-- went.
--
-- An Action in the outbox can now say so too. An engine from before this would send one without it.
CREATE TABLE drafts_meant (
    at INTEGER NOT NULL,
    mailbox_id BLOB NOT NULL,
    -- The Message as the change named it.
    named BLOB NOT NULL,
    -- Which one it is by now, and the hash of the raw message that it is to have.
    message_id BLOB NOT NULL,
    raw TEXT NOT NULL,
    PRIMARY KEY (at, mailbox_id, named)
) STRICT, WITHOUT ROWID;

CREATE INDEX drafts_meant_by_message ON drafts_meant (mailbox_id, message_id, raw);

-- Where the outbox stood when a sync brought another Device's text in the place of what the draft
-- said. What was chosen before that wasn't meant for it.
ALTER TABLE messages ADD COLUMN raw_since INTEGER NOT NULL DEFAULT 0;
