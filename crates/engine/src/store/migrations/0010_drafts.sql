-- Drafts being written here (docs/engine.md, "Drafts"). What a person types is kept here at once,
-- and a `save_draft` joins the outbox after a pause. A row stays while its draft does.
--
-- An engine from before this can't read a `save_draft`. This version keeps it from opening a store
-- that may hold some, or a draft that has never been sent.
CREATE TABLE drafts (
    -- What the app calls it by. The draft's Message can change, when the server keeps a save as a
    -- draft of its own.
    id BLOB PRIMARY KEY,
    -- No foreign key: what was typed outlasts losing the Mailbox.
    mailbox_id BLOB NOT NULL,
    message_id BLOB NOT NULL,
    -- As typed.
    "from" TEXT NOT NULL,
    "to" TEXT NOT NULL,
    cc TEXT NOT NULL,
    bcc TEXT NOT NULL,
    subject TEXT NOT NULL,
    text TEXT NOT NULL,
    -- When it was last changed, in seconds since 1970, and its `Message-ID`. Both are in the raw
    -- message, so building it again gives the same bytes.
    date INTEGER NOT NULL,
    message_id_header TEXT NOT NULL,
    -- The hash of the raw message last saved or opened, which the next save is written from. NULL
    -- until the first.
    raw TEXT,
    -- Whether it has changed since then.
    edited INTEGER NOT NULL
) STRICT;

CREATE INDEX drafts_by_message ON drafts (mailbox_id, message_id);

-- The `save_draft`s in the outbox.
CREATE TABLE outbox_drafts (
    position INTEGER PRIMARY KEY REFERENCES outbox (position) ON DELETE CASCADE,
    mailbox_id BLOB NOT NULL,
    message_id BLOB NOT NULL,
    raw TEXT NOT NULL,
    -- What the raw message says, as the protocol's JSON for a Message.
    message TEXT NOT NULL,
    -- Whether it may have reached the server. Then no later save takes its place.
    tried INTEGER NOT NULL DEFAULT 0
) STRICT;

CREATE INDEX outbox_drafts_by_message ON outbox_drafts (mailbox_id, message_id);

-- The raw messages built here, by content hash, while a save in the outbox or a draft names them.
CREATE TABLE draft_raws (
    hash TEXT PRIMARY KEY,
    raw BLOB NOT NULL
) STRICT;

-- A Message is found by its Mailbox and ID (ADR 0012). A Device chooses the ID of a draft, so two
-- Mailboxes can hold the same one, and nothing looks for one by ID alone any more, as 0002 has it.
DROP INDEX messages_by_id;
