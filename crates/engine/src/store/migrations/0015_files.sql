-- Files attached to drafts (docs/engine.md, "Files"). What each holds is a file in `attachments/`,
-- beside this database, named by its content hash. An engine from before this would save a draft
-- without its files.
CREATE TABLE draft_files (
    -- What the app calls it by.
    id BLOB PRIMARY KEY,
    draft BLOB NOT NULL REFERENCES drafts (id) ON DELETE CASCADE,
    -- Those of one draft are in this order.
    place INTEGER NOT NULL,
    hash TEXT NOT NULL,
    name TEXT NOT NULL,
    content_type TEXT NOT NULL,
    size INTEGER NOT NULL,
    -- 1 once the person has taken it out, for as long as that can be undone.
    is_removed INTEGER NOT NULL DEFAULT 0
) STRICT;

CREATE INDEX draft_files_by_draft ON draft_files (draft, place);
CREATE INDEX draft_files_by_hash ON draft_files (hash);

-- The files that go in a raw message of `draft_raws`, whose `raw` is then what is round them. `gap`
-- is where in it each goes, in base64. A raw message with none here is there whole.
CREATE TABLE draft_raw_files (
    raw TEXT NOT NULL REFERENCES draft_raws (hash) ON DELETE CASCADE,
    gap INTEGER NOT NULL,
    hash TEXT NOT NULL,
    size INTEGER NOT NULL,
    PRIMARY KEY (raw, gap)
) STRICT;

CREATE INDEX draft_raw_files_by_hash ON draft_raw_files (hash);

-- How long the raw message of all that a draft has now would be. NULL until it is next written.
ALTER TABLE drafts ADD COLUMN length INTEGER;

-- `tried` is 1 while a save is uploaded, which the server knows nothing of but some bytes, and 2 from
-- just before the server is asked to apply it. Before this, 1 was both.
UPDATE outbox_drafts SET tried = 2 WHERE tried = 1;
