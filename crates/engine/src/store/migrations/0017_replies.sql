-- Replies (docs/engine.md, "Replies"). An engine from before this would save one without its quote.
--
-- What the app calls a draft by, and what makes that a reply. It is here from when the reply is
-- begun, before there is anything to be kept as a draft, and never changes. A row with no draft goes
-- once its window closes, or as the store next opens.
CREATE TABLE replies (
    -- That of its row in `drafts`, if there is one.
    id BLOB PRIMARY KEY,
    mailbox_id BLOB NOT NULL,
    -- As it began, which is no change yet.
    "to" TEXT NOT NULL,
    cc TEXT NOT NULL,
    subject TEXT NOT NULL,
    -- Message-IDs without angle brackets, with a space between two.
    in_reply_to TEXT NOT NULL,
    "references" TEXT NOT NULL,
    -- The Message it answers. NULL if that wasn't known, as for one opened from its raw message.
    answers BLOB,
    -- What is quoted, in both its forms. All three are NULL if nothing is.
    attribution TEXT,
    quoted_text TEXT,
    quoted_html TEXT,
    -- 1 if some of the original was left out, since the message would be too large with it. Nothing
    -- in the message says so.
    is_shortened INTEGER NOT NULL
) STRICT;

-- The pictures that the quote shows. What each holds is a file in `attachments/`, as for an
-- attached file.
CREATE TABLE reply_pictures (
    reply BLOB NOT NULL REFERENCES replies (id) ON DELETE CASCADE,
    place INTEGER NOT NULL,
    content_id TEXT NOT NULL,
    content_type TEXT NOT NULL,
    hash TEXT NOT NULL,
    size INTEGER NOT NULL,
    PRIMARY KEY (reply, place)
) STRICT;

CREATE INDEX reply_pictures_by_hash ON reply_pictures (hash);

-- The Message whose Thread a draft shows in until the server has it, for one that the server will
-- put there. NULL for one that begins a Thread.
ALTER TABLE outbox_drafts ADD COLUMN joins BLOB;

-- All the Mailbox's Addresses, as JSON. Empty until the server next says.
ALTER TABLE mailboxes ADD COLUMN addresses TEXT NOT NULL DEFAULT '[]';

-- A reply opened from its raw message finds what it answers by its Message-ID.
CREATE INDEX messages_by_message_id ON messages (mailbox_id, message_id)
WHERE message_id IS NOT NULL;
