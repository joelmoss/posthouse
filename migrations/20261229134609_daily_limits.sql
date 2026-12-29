-- How many recipients each Workspace can send to in a day (docs/sending-mail.md, "The daily
-- limit").

-- The limit an operator set for this Workspace alone. Empty for the server's own, which are
-- settings. The reason is in the audit trail, as the actor 'operator: <reason>'.
ALTER TABLE workspaces ADD COLUMN daily_limit bigint CHECK (daily_limit > 0);

-- How many recipients a Workspace's messages of its latest day of sending had, counted as each
-- Delivery is made. It isn't read from `deliveries`, whose rows go with their Mailbox: deleting one
-- would let the Workspace send as many again.
--
-- Not audited: it changes with every message sent.
CREATE TABLE daily_recipients (
    workspace_id uuid   PRIMARY KEY REFERENCES workspaces (id) ON DELETE CASCADE,
    -- In UTC. A count from another day says nothing of today.
    day          date   NOT NULL,
    recipients   bigint NOT NULL CHECK (recipients > 0)
);

-- What has been sent today counts, on a server that sends already.
INSERT INTO daily_recipients (workspace_id, day, recipients)
SELECT workspace_id, (now() AT TIME ZONE 'UTC')::date, sum(cardinality(recipients))
FROM deliveries
WHERE (created_at AT TIME ZONE 'UTC')::date = (now() AT TIME ZONE 'UTC')::date
GROUP BY workspace_id;
