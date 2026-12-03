-- The job queue: work the server does in the background, such as checking a
-- Domain's records (docs/build-plan.md, step 6). Workers in the server take
-- due jobs with FOR UPDATE SKIP LOCKED and run each inside the transaction
-- that claimed it (docs/adr/0017), so a job left by a crashed worker runs
-- again and a failed job's writes roll back.
--
-- Not audited: a job is work waiting to run. What it changes is audited as
-- it, under the actor 'job: <kind> <id>'.

CREATE TABLE jobs (
    id         uuid        PRIMARY KEY DEFAULT uuidv7(),
    -- What to do, such as 'domain-check'. The audit trail's actor form
    -- allows only these characters.
    kind       text        NOT NULL CHECK (kind ~ '^[a-z_-]+$'),
    payload    jsonb       NOT NULL DEFAULT '{}',
    -- Queueing a job whose key is already pending does nothing, such as a
    -- second 'domain-check:<id>' for one Domain.
    key        text,
    -- When it is due.
    run_at     timestamptz NOT NULL DEFAULT now(),
    -- Failed tries so far, and the last one's error.
    attempts   integer     NOT NULL DEFAULT 0 CHECK (attempts >= 0),
    last_error text,
    -- Set once it has failed too often. Dead jobs never run, and the hourly
    -- clean-up deletes them after 30 days.
    dead_at    timestamptz,
    created_at timestamptz NOT NULL DEFAULT now()
);

-- A finished job deletes its own row, so every job that isn't dead is
-- pending.
CREATE UNIQUE INDEX jobs_pending_key ON jobs (key) WHERE dead_at IS NULL;
CREATE INDEX jobs_due ON jobs (run_at) WHERE dead_at IS NULL;
CREATE INDEX jobs_dead ON jobs (dead_at) WHERE dead_at IS NOT NULL;
