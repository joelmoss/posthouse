-- The ingest worker (docs/receiving-mail.md): who each Message was
-- delivered to, where its attachments lie, how copies merge, the Message-IDs
-- each Message refers to, and the `ingest` actor.

-- `delivered_to` holds each recipient as Postfix gave it, lower-cased, with
-- any +tag kept; a copy that merges adds its own. `attachment_spans` gives,
-- for each attachment, where its encoded body lies in the raw message
-- (`{part, start, end, encoding}`). Neither is synced.
ALTER TABLE messages
    ADD COLUMN delivered_to     text[] NOT NULL DEFAULT '{}',
    ADD COLUMN attachment_spans jsonb  NOT NULL DEFAULT '[]';

-- Copies of a message merge when they are byte for byte the same, with or
-- without a Message-ID, so a retried delivery makes one Message. A mailing
-- list's copy, with its footer, is still kept beside the direct one.
DROP INDEX messages_copies;
CREATE UNIQUE INDEX messages_copies ON messages (mailbox_id, raw_hash);

-- Threading finds Messages by Message-ID, with
-- `utf8_sha256(message_id_header) = utf8_sha256($1)`. The sender writes it,
-- at any length, so the index holds its hash.
CREATE INDEX messages_message_id ON messages (mailbox_id, utf8_sha256(message_id_header));

-- A Thread started by a Message filed as Junk, which never joins, nor is
-- joined by, another Thread through its references.
ALTER TABLE threads ADD COLUMN junk boolean NOT NULL DEFAULT false;

-- The Message-IDs each Message's `In-Reply-To` and `References` name, so a
-- parent that arrives after its replies finds them. Each is kept as
-- utf8_sha256 of the ID in angle brackets, as messages_message_id is.
CREATE TABLE message_references (
    mailbox_id uuid  NOT NULL,
    message_id uuid  NOT NULL,
    referenced bytea NOT NULL CHECK (length(referenced) = 32),
    PRIMARY KEY (mailbox_id, message_id, referenced),
    FOREIGN KEY (mailbox_id, message_id) REFERENCES messages (mailbox_id, id) ON DELETE CASCADE
);

CREATE INDEX message_references_referenced ON message_references (mailbox_id, referenced);

-- The ingest worker acts as `ingest: <Postfix's queue ID>`, or as `ingest`
-- when the queue ID can't be read.
ALTER TABLE audit_entries DROP CONSTRAINT audit_entries_actor_check;
ALTER TABLE audit_entries ADD CONSTRAINT audit_entries_actor_check CHECK (actor ~ (
    '^(user:[0-9a-f-]{36} (device|web-session):[0-9a-f-]{36}'
    '|sign-(up|in): [0-9a-fA-F.:]+'
    '|job: [a-z_-]+ \S+'
    '|ingest(: [0-9A-Za-z]+)?'
    '|clean-up|migration'
    '|operator: \S.*)$'));
