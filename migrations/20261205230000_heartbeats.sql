-- Heartbeats (docs/build-plan.md, "Monitoring"): each job worker records the
-- job queue's every minute, whether or not it found work, and the hourly
-- clean-up records its own each run. The watch script on the server reads
-- them, and skips its Sentry check-in when one is stale, by the limits
-- docs/build-plan.md gives.
--
-- Not audited: a heartbeat is the server's own bookkeeping, rewritten every
-- minute.

CREATE TABLE heartbeats (
    -- 'job-queue' or 'clean-up'.
    name    text        PRIMARY KEY,
    beat_at timestamptz NOT NULL
);
