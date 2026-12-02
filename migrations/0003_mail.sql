-- What a Mailbox holds: Threads, Messages, Labels, and markers for what was
-- deleted. Everything here is keyed by (mailbox_id, id), so an ID a Device
-- chooses can't touch another Mailbox (docs/adr/0012), and goes when its
-- Mailbox does. `version` is the Mailbox version at which a row last changed
-- (docs/adr/0009).

-- SHA-256 of a text's UTF-8 bytes, for indexing values too long to index
-- whole. convert_to is only marked stable, because it takes any encoding;
-- with UTF-8 named, the result never changes.
CREATE FUNCTION utf8_sha256(value text) RETURNS bytea
    LANGUAGE sql IMMUTABLE STRICT PARALLEL SAFE
    RETURN sha256(convert_to(value, 'UTF8'));

-- Not synced: Devices see only each Message's thread_id. The row holds the
-- subject that new replies are compared against, so a reply that changes the
-- subject starts a new Thread.
CREATE TABLE threads (
    mailbox_id  uuid        NOT NULL REFERENCES mailboxes ON DELETE CASCADE,
    id          uuid        NOT NULL DEFAULT uuidv7(),
    subject_key text        NOT NULL,
    created_at  timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (mailbox_id, id)
);

CREATE TABLE labels (
    mailbox_id uuid        NOT NULL REFERENCES mailboxes ON DELETE CASCADE,
    id         uuid        NOT NULL DEFAULT uuidv7(),
    version    bigint      NOT NULL,
    name       text        NOT NULL CHECK (name <> '' AND length(name) <= 255),
    -- Set on the five system labels. Creating them with each Mailbox, and
    -- refusing to rename or delete them, is up to the server's code.
    role       text        CHECK (role IN ('inbox', 'sent', 'drafts', 'junk', 'trash')),
    created_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (mailbox_id, id)
);

CREATE UNIQUE INDEX labels_name ON labels (mailbox_id, lower(name));
CREATE UNIQUE INDEX labels_role ON labels (mailbox_id, role) WHERE role IS NOT NULL;
CREATE INDEX labels_changes ON labels (mailbox_id, version, id);

CREATE TABLE messages (
    mailbox_id         uuid        NOT NULL REFERENCES mailboxes ON DELETE CASCADE,
    id                 uuid        NOT NULL DEFAULT uuidv7(),
    thread_id          uuid        NOT NULL,
    version            bigint      NOT NULL,
    -- SHA-256 of the raw message, which lives in object storage.
    raw_hash           bytea       NOT NULL CHECK (length(raw_hash) = 32),
    size               bigint      NOT NULL CHECK (size >= 0),
    received_at        timestamptz NOT NULL,
    -- The Date header; null if missing or unreadable.
    date               timestamptz,
    -- Lists of {name, address}, sent to Devices whole.
    from_addresses     jsonb       NOT NULL DEFAULT '[]',
    to_addresses       jsonb       NOT NULL DEFAULT '[]',
    cc_addresses       jsonb       NOT NULL DEFAULT '[]',
    reply_to_addresses jsonb       NOT NULL DEFAULT '[]',
    subject            text        NOT NULL DEFAULT '',
    message_id_header  text,
    snippet            text        NOT NULL DEFAULT '',
    -- For each attachment: part, filename, type and size.
    attachments        jsonb       NOT NULL DEFAULT '[]',
    read               boolean     NOT NULL DEFAULT false,
    starred            boolean     NOT NULL DEFAULT false,
    answered           boolean     NOT NULL DEFAULT false,
    created_at         timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (mailbox_id, id),
    FOREIGN KEY (mailbox_id, thread_id) REFERENCES threads (mailbox_id, id)
);

-- Copies of a message merge only when they are byte for byte the same: a
-- mailing list's copy, with its footer, is kept beside the direct one. A
-- Message with no Message-ID is never merged (nulls are distinct).
--
-- The sender writes the Message-ID, at any length, so the index holds its
-- hash: a header too long to index whole must not stop a message being
-- stored. Threading finds Messages by Message-ID through this index too,
-- with `utf8_sha256(message_id_header) = utf8_sha256($1)`.
CREATE UNIQUE INDEX messages_copies
    ON messages (mailbox_id, utf8_sha256(message_id_header), raw_hash);
CREATE INDEX messages_changes ON messages (mailbox_id, version, id);
CREATE INDEX messages_newest ON messages (mailbox_id, received_at DESC, id);
CREATE INDEX messages_thread ON messages (mailbox_id, thread_id);

CREATE TABLE message_labels (
    mailbox_id uuid        NOT NULL,
    message_id uuid        NOT NULL,
    label_id   uuid        NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (mailbox_id, message_id, label_id),
    FOREIGN KEY (mailbox_id, message_id) REFERENCES messages (mailbox_id, id) ON DELETE CASCADE,
    FOREIGN KEY (mailbox_id, label_id) REFERENCES labels (mailbox_id, id) ON DELETE CASCADE
);

CREATE INDEX message_labels_label ON message_labels (mailbox_id, label_id);

-- Something removed from a Mailbox, kept for 30 days so Devices that have
-- been away learn of it.
CREATE TABLE deletion_markers (
    mailbox_id uuid        NOT NULL REFERENCES mailboxes ON DELETE CASCADE,
    kind       text        NOT NULL CHECK (kind IN ('message', 'label')),
    id         uuid        NOT NULL,
    version    bigint      NOT NULL,
    deleted_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (mailbox_id, kind, id)
);

CREATE INDEX deletion_markers_changes ON deletion_markers (mailbox_id, version, id);
CREATE INDEX deletion_markers_age ON deletion_markers (deleted_at);
