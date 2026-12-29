-- Forwards (docs/engine.md, "Forwarding"), which are rows of `replies` too: what quotes a message.
-- An engine from before this would save one as a reply, and without what it was begun with.

-- 1 for a forward. It answers nothing, so `answers` is NULL, and it names no Message-ID.
ALTER TABLE replies ADD COLUMN is_forward INTEGER NOT NULL DEFAULT 0;

-- The original's files that the message has no room for, as JSON. Nothing in the message says so.
ALTER TABLE replies ADD COLUMN left_out TEXT NOT NULL DEFAULT '[]';

-- The files that a forward begins with. Once something in it changes they are the draft's own, in
-- `draft_files`, and go from here as its window closes. What each holds is a file in `attachments/`.
CREATE TABLE reply_files (
    -- What the app calls it by, then and once it is in `draft_files`.
    id BLOB PRIMARY KEY,
    reply BLOB NOT NULL REFERENCES replies (id) ON DELETE CASCADE,
    place INTEGER NOT NULL,
    hash TEXT NOT NULL,
    name TEXT NOT NULL,
    content_type TEXT NOT NULL,
    size INTEGER NOT NULL
) STRICT;

CREATE INDEX reply_files_by_reply ON reply_files (reply, place);
CREATE INDEX reply_files_by_hash ON reply_files (hash);
