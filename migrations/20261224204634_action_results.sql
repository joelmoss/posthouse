-- What became of each Action a Device sent (docs/specs/sync-protocol.md, section 9), so one sent
-- again is never applied twice. Kept for 90 days, as long as an outbox can wait.
--
-- Not audited: it is mail, which the change log covers.
CREATE TABLE action_results (
    mailbox_id uuid        NOT NULL REFERENCES mailboxes ON DELETE CASCADE,
    -- The Action's ID, which the Device chose.
    id         uuid        NOT NULL,
    -- The result as the Device was given it: `applied` or `rejected`.
    result     jsonb       NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (mailbox_id, id)
);

CREATE INDEX action_results_age ON action_results (created_at);
