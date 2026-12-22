-- Since when a Workspace's sending has been paused (docs/sending-mail.md), so
-- a pause counts from when it began, not from when a worker first saw it.

ALTER TABLE workspaces
    -- Empty while it may send, and before it was first allowed to.
    ADD COLUMN sending_paused_at timestamptz;

ALTER TABLE deliveries
    DROP COLUMN held_since;
