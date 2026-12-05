-- The store's first schema: each Mailbox's server state, and the Threads and
-- Views worked out from it. Objects in a Mailbox are keyed by Mailbox and ID
-- (ADR 0012). Times are RFC 3339 strings in UTC with whole seconds, so they
-- sort as text.

CREATE TABLE mailboxes (
    id BLOB PRIMARY KEY,
    workspace_id BLOB NOT NULL,
    primary_address TEXT,
    -- The Mailbox's version on the server, from /v1/me.
    version INTEGER NOT NULL,
    -- The version the store has synced to; NULL until first sync ends.
    synced_version INTEGER
) STRICT;

CREATE TABLE labels (
    mailbox_id BLOB NOT NULL REFERENCES mailboxes (id) ON DELETE CASCADE,
    id BLOB NOT NULL,
    version INTEGER NOT NULL,
    name TEXT NOT NULL,
    role TEXT,
    PRIMARY KEY (mailbox_id, id)
) STRICT, WITHOUT ROWID;

CREATE TABLE messages (
    mailbox_id BLOB NOT NULL REFERENCES mailboxes (id) ON DELETE CASCADE,
    id BLOB NOT NULL,
    thread_id BLOB NOT NULL,
    version INTEGER NOT NULL,
    raw TEXT NOT NULL,
    size INTEGER NOT NULL,
    received_at TEXT NOT NULL,
    date TEXT,
    -- Lists of people and attachments, as the protocol's JSON.
    "from" TEXT NOT NULL,
    "to" TEXT NOT NULL,
    cc TEXT NOT NULL,
    reply_to TEXT NOT NULL,
    subject TEXT NOT NULL,
    message_id TEXT,
    snippet TEXT NOT NULL,
    attachments TEXT NOT NULL,
    read INTEGER NOT NULL,
    starred INTEGER NOT NULL,
    answered INTEGER NOT NULL,
    PRIMARY KEY (mailbox_id, id)
) STRICT;

CREATE INDEX messages_by_thread ON messages (mailbox_id, thread_id);

-- The Labels each Message carries, in the order the server sent them. No
-- foreign key to labels: a Message may carry a Label the store doesn't hold
-- yet.
CREATE TABLE message_labels (
    mailbox_id BLOB NOT NULL,
    message_id BLOB NOT NULL,
    label_id BLOB NOT NULL,
    position INTEGER NOT NULL,
    PRIMARY KEY (mailbox_id, message_id, label_id),
    FOREIGN KEY (mailbox_id, message_id)
        REFERENCES messages (mailbox_id, id) ON DELETE CASCADE
) STRICT, WITHOUT ROWID;

-- One row per Thread, describing all its Messages.
CREATE TABLE threads (
    mailbox_id BLOB NOT NULL REFERENCES mailboxes (id) ON DELETE CASCADE,
    id BLOB NOT NULL,
    -- From the newest Message.
    received_at TEXT NOT NULL,
    subject TEXT NOT NULL,
    snippet TEXT NOT NULL,
    -- Everyone in the Thread, as the protocol's JSON.
    people TEXT NOT NULL,
    message_count INTEGER NOT NULL,
    unread INTEGER NOT NULL,
    PRIMARY KEY (mailbox_id, id)
) STRICT, WITHOUT ROWID;

-- The Threads in each View: one row per Label and Thread in which any Message
-- carries that Label, sorted by the newest received_at among those Messages.
CREATE TABLE view_threads (
    mailbox_id BLOB NOT NULL REFERENCES mailboxes (id) ON DELETE CASCADE,
    label_id BLOB NOT NULL,
    thread_id BLOB NOT NULL,
    sorted_at TEXT NOT NULL,
    PRIMARY KEY (mailbox_id, label_id, thread_id)
) STRICT, WITHOUT ROWID;

CREATE INDEX view_threads_in_order
    ON view_threads (mailbox_id, label_id, sorted_at DESC, thread_id DESC);

CREATE INDEX view_threads_by_thread ON view_threads (mailbox_id, thread_id);
