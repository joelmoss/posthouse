-- Sending (docs/sending-mail.md): which Workspaces may send, and a Delivery
-- for each Message on its way to recipients outside its Mailbox.

-- Off until Joel allows it. The reason he gives is in the audit trail, as
-- the actor 'operator: <reason>'. The first time it was allowed stays when
-- sending is paused, since the sending limits count from it.
ALTER TABLE workspaces
    ADD COLUMN sending_allowed          boolean NOT NULL DEFAULT false,
    ADD COLUMN sending_first_allowed_at timestamptz,
    ADD CONSTRAINT workspaces_first_allowed
        CHECK (NOT sending_allowed OR sending_first_allowed_at IS NOT NULL);

-- Not audited: it is mail, and holds its recipients.
--
-- The state is changed by transactions of its own, never by the `deliver`
-- job's, which rolls back when the job fails (docs/adr/0017). So the job
-- never locks a row here in its own transaction.
CREATE TABLE deliveries (
    -- Random, since every recipient may see it: it says nothing of when the
    -- Delivery was made, nor can another's be guessed from it.
    id               uuid        PRIMARY KEY DEFAULT gen_random_uuid(),
    workspace_id     uuid        NOT NULL,
    mailbox_id       uuid        NOT NULL,
    -- The Message sent, which keeps the ID its draft had. It refers to no
    -- row: the ID must stay for at least 90 days after the send, even once
    -- the Message is deleted for good, so a draft is never sent twice.
    message_id       uuid        NOT NULL,
    -- SHA-256 of the raw message, which still has its Bcc header.
    raw_hash         bytea       NOT NULL CHECK (length(raw_hash) = 32),
    -- The envelope: the From Address, and everyone in To, Cc and Bcc.
    sender           text        NOT NULL CHECK (sender <> ''),
    recipients       text[]      NOT NULL CHECK (cardinality(recipients) > 0),
    state            text        NOT NULL DEFAULT 'waiting'
                                 CHECK (state IN ('waiting', 'handing_over', 'handed_over',
                                                  'uncertain', 'failed')),
    state_changed_at timestamptz NOT NULL DEFAULT now(),
    created_at       timestamptz NOT NULL DEFAULT now(),
    FOREIGN KEY (workspace_id, mailbox_id) REFERENCES mailboxes (workspace_id, id) ON DELETE CASCADE
);

-- By the Message, or its draft, that was sent.
CREATE INDEX deliveries_message ON deliveries (mailbox_id, message_id);
-- What to bring forward when a Workspace may send again.
CREATE INDEX deliveries_waiting ON deliveries (workspace_id) WHERE state = 'waiting';
