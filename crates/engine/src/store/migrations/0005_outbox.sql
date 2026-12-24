-- The outbox: the Actions taken on this Device, in order, until the server's result for each has
-- synced (sync spec, section 9). It holds what exists nowhere else, so it is only ever emptied by
-- the rules there. `messages` stays as the server last described it, and `threads` and
-- `view_threads` hold what is shown, with the outbox laid over it.
CREATE TABLE outbox (
    position INTEGER PRIMARY KEY AUTOINCREMENT,
    id BLOB NOT NULL UNIQUE,
    mailbox_id BLOB NOT NULL REFERENCES mailboxes (id) ON DELETE CASCADE,
    -- The Action, as the protocol's JSON.
    action TEXT NOT NULL,
    -- In seconds since 1970.
    queued_at INTEGER NOT NULL,
    -- The version in the server's result, and the history that version belongs to. NULL until the
    -- result comes, and again once a restore may have undone the Action.
    result_version INTEGER,
    result_history BLOB
) STRICT;

CREATE INDEX outbox_by_mailbox ON outbox (mailbox_id, position);

-- The Messages each Action names, to find what lies over one.
CREATE TABLE outbox_messages (
    mailbox_id BLOB NOT NULL,
    message_id BLOB NOT NULL,
    position INTEGER NOT NULL REFERENCES outbox (position) ON DELETE CASCADE,
    PRIMARY KEY (mailbox_id, message_id, position)
) STRICT, WITHOUT ROWID;

CREATE INDEX outbox_messages_by_position ON outbox_messages (position);

-- Actions taken out of the outbox without being applied, until the person has been told why. No
-- foreign key: the Mailbox may be what has gone.
CREATE TABLE dropped_actions (
    position INTEGER PRIMARY KEY AUTOINCREMENT,
    action TEXT NOT NULL,
    -- The subject of the first Message it names, if the store held it.
    subject TEXT,
    -- `rejected`, `mailbox_gone` or `too_old`.
    reason TEXT NOT NULL,
    -- Why the server rejected it, as the protocol's JSON.
    problem TEXT
) STRICT;

-- Whether any of the Thread's Messages is Starred.
ALTER TABLE threads ADD COLUMN starred INTEGER NOT NULL DEFAULT 0;
UPDATE threads SET starred = 1
WHERE (mailbox_id, id) IN (SELECT mailbox_id, thread_id FROM messages WHERE starred);
