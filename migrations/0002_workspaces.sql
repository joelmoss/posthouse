-- Workspaces, the Domains and Mailboxes they own, and the Addresses that
-- deliver into Mailboxes (docs/adr/0006).

CREATE TABLE workspaces (
    id         uuid        PRIMARY KEY DEFAULT uuidv7(),
    name       text        NOT NULL CHECK (name <> ''),
    created_at timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE domains (
    id           uuid        PRIMARY KEY DEFAULT uuidv7(),
    workspace_id uuid        NOT NULL REFERENCES workspaces,
    name         text        NOT NULL CHECK (name <> '' AND name = lower(name)),
    stage        text        NOT NULL DEFAULT 'unverified'
                             CHECK (stage IN ('unverified', 'verified', 'sending_ready', 'receiving')),
    created_at   timestamptz NOT NULL DEFAULT now(),
    UNIQUE (workspace_id, id),
    UNIQUE (workspace_id, name)
);

-- Anyone can enter any domain, so an Unverified Domain claims nothing: the
-- name is unique only once ownership is proven, and the first Workspace to
-- prove it wins.
CREATE UNIQUE INDEX domains_proven_name ON domains (name) WHERE stage <> 'unverified';

-- A Mailbox's version only goes up; every write to the Mailbox takes the next
-- one under this row's lock (docs/specs/sync-protocol.md, section 4). Devices
-- read versions as JSON numbers, so they stay below 2^53.
CREATE TABLE mailboxes (
    id             uuid        PRIMARY KEY DEFAULT uuidv7(),
    workspace_id   uuid        NOT NULL REFERENCES workspaces,
    version        bigint      NOT NULL DEFAULT 0
                               CHECK (version >= 0 AND version < 9007199254740992),
    -- The transaction that took the current version: it may ask again and
    -- gets the same one, since everything a transaction writes shares one.
    version_xact   xid8,
    -- The highest version of any deletion marker cleaned out. A Device asking
    -- for changes since an older version must Resync.
    pruned_through bigint      NOT NULL DEFAULT 0
                               CHECK (pruned_through >= 0 AND pruned_through <= version),
    created_at     timestamptz NOT NULL DEFAULT now(),
    UNIQUE (workspace_id, id)
);

-- An Address delivers into exactly one Mailbox in its own Workspace: both
-- foreign keys carry workspace_id, so the database refuses any other.
CREATE TABLE addresses (
    id           uuid        PRIMARY KEY DEFAULT uuidv7(),
    workspace_id uuid        NOT NULL,
    domain_id    uuid        NOT NULL,
    mailbox_id   uuid        NOT NULL,
    -- The part before the @. Mail is matched ignoring case, as nearly every
    -- provider does, so it is stored lowercased.
    local_part   text        NOT NULL
                             CHECK (local_part <> '' AND local_part = lower(local_part)
                                    AND position('@' IN local_part) = 0),
    -- The Address the Mailbox sends from by default.
    is_primary   boolean     NOT NULL DEFAULT false,
    created_at   timestamptz NOT NULL DEFAULT now(),
    FOREIGN KEY (workspace_id, domain_id) REFERENCES domains (workspace_id, id),
    FOREIGN KEY (workspace_id, mailbox_id) REFERENCES mailboxes (workspace_id, id),
    UNIQUE (domain_id, local_part)
);

CREATE UNIQUE INDEX addresses_one_primary ON addresses (mailbox_id) WHERE is_primary;

-- A User may only be a member: removing them from the Workspace is explicit,
-- and a User still in one can't be deleted.
CREATE TABLE workspace_members (
    workspace_id uuid        NOT NULL REFERENCES workspaces,
    user_id      uuid        NOT NULL REFERENCES users,
    created_at   timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (workspace_id, user_id)
);

CREATE INDEX workspace_members_user ON workspace_members (user_id);

-- Users open a Mailbox only in a Workspace they have joined, and leaving the
-- Workspace takes their access with it.
CREATE TABLE mailbox_access (
    workspace_id uuid        NOT NULL,
    mailbox_id   uuid        NOT NULL,
    user_id      uuid        NOT NULL,
    created_at   timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (mailbox_id, user_id),
    FOREIGN KEY (workspace_id, mailbox_id) REFERENCES mailboxes (workspace_id, id) ON DELETE CASCADE,
    FOREIGN KEY (workspace_id, user_id) REFERENCES workspace_members (workspace_id, user_id) ON DELETE CASCADE
);

CREATE INDEX mailbox_access_user ON mailbox_access (user_id);
