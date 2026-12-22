-- What it takes to hand a Delivery over once, and only once
-- (docs/sending-mail.md): which try is under way, and how long it has waited.

ALTER TABLE deliveries
    -- How many times it has been marked as handing over. A result is recorded
    -- only against the try it belongs to, so a slow answer to one try can't
    -- undo a later one.
    ADD COLUMN handovers       integer     NOT NULL DEFAULT 0 CHECK (handovers >= 0),
    -- When its 5 days of trying began. A hold that doesn't count, such as a
    -- paused Workspace, moves it later by as long as the hold lasted.
    ADD COLUMN trying_since    timestamptz NOT NULL DEFAULT now(),
    -- Since when it has been held in a way that doesn't count.
    ADD COLUMN held_since      timestamptz,
    -- When Joel was told that it hasn't gone after an hour, so he is told once.
    ADD COLUMN late_alerted_at timestamptz;

-- The ones that aren't settled, which are few: to list those that are
-- uncertain, and to find any that has lost its job.
CREATE INDEX deliveries_unsettled ON deliveries (state, id)
    WHERE state IN ('waiting', 'handing_over', 'uncertain');
