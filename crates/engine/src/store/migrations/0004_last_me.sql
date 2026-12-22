-- What the last /v1/me said of the Device: its User, whose store this is, and
-- the history the server was in (sync spec, sections 2 and 3). One row, or none
-- before the first /v1/me, and in a store from before this migration until its
-- next one.
CREATE TABLE last_me (
    one INTEGER PRIMARY KEY CHECK (one = 1),
    user_id BLOB NOT NULL,
    history BLOB NOT NULL
) STRICT;
