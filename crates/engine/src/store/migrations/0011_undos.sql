-- What a change is for once the server has kept a save of a draft as a draft of its own
-- (docs/engine.md, "Drafts"). What was done to the draft since that save is for the new one, and so
-- is undoing it or doing it again. The old Message is what another Device made of the draft.

-- Where the outbox stood when the person chose what this changes, or for an undo or a redo, when
-- they chose what the first change did. NULL if that is where this stands. Which Message it is for
-- goes by that.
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
    -- That of the last Action taken before the answer, which has the next position to itself.
    -- Whoever acts on `old` after that means that one.
    last_position INTEGER NOT NULL
) STRICT;

-- How far those no longer kept went, in one row once there are any. What was done up to there may
-- have come to be for another Message than it names, so undoing it does nothing.
CREATE TABLE drafts_forgotten (
    one INTEGER PRIMARY KEY CHECK (one = 1),
    to_position INTEGER NOT NULL
) STRICT;
