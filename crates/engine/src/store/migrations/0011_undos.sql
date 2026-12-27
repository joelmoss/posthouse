-- What an undo is for once the server has kept a save of a draft as a draft of its own
-- (docs/engine.md, "Drafts"). What was done to the draft since that save is for the new one, and so
-- is undoing it or doing it again. The old Message is what another Device made of the draft.

-- For an undo or a redo, the position of the first change that it undoes or makes again, and NULL for
-- anything else. Which Message it is for goes by that, as if it stood there.
ALTER TABLE outbox ADD COLUMN aimed_at INTEGER;

-- Each time that the server did so, in order. What had been done to `old` from `first_position` to
-- `last_position` in the outbox came to be for `new`. The apps' undos outlast the outbox's rows and
-- those in `drafts`. Only the latest of these are kept.
CREATE TABLE drafts_saved_as (
    id INTEGER PRIMARY KEY,
    mailbox_id BLOB NOT NULL,
    old BLOB NOT NULL,
    new BLOB NOT NULL,
    -- That of the save.
    first_position INTEGER NOT NULL,
    -- That of the last Action taken before the answer. Whoever acts on `old` after it means that one.
    last_position INTEGER NOT NULL
) STRICT;
