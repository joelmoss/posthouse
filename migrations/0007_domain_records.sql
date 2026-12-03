-- The records page and its checker (docs/build-plan.md, step 6): each
-- Domain's Ownership record, and what the latest Check of its DNS records
-- found.

-- The Domain's own code for its Ownership record, the TXT record
-- `_posthouse.<domain>` = `posthouse-verification=<token>`: 128 random bits
-- as hex, from Postgres's strong random numbers. It is published in DNS,
-- so it isn't secret.
ALTER TABLE domains ADD COLUMN ownership_token text NOT NULL
    DEFAULT left(encode(sha256(convert_to(gen_random_uuid()::text || gen_random_uuid()::text, 'UTF8')), 'hex'), 32)
    CHECK (ownership_token ~ '^[0-9a-f]{32}$');

-- When the Domain was added or last changed stage: it is checked hourly for
-- 7 days after, then daily.
ALTER TABLE domains ADD COLUMN stage_changed_at timestamptz NOT NULL DEFAULT now();

-- The latest Check: what it found, as JSON, and when.
ALTER TABLE domains ADD COLUMN last_check jsonb;
ALTER TABLE domains ADD COLUMN checked_at timestamptz;
-- When a Check was last started from the website, which may start one at
-- most every 10 seconds.
ALTER TABLE domains ADD COLUMN check_claimed_at timestamptz;
-- Checks in a row with a clear failure (a record missing or wrong, or the
-- domain gone), and when a run of checks that couldn't reach its
-- nameservers began. 3 of the first, or 7 days of the second, drop the
-- Domain back a stage, never below Verified (docs/adr/0014).
ALTER TABLE domains ADD COLUMN failures_in_a_row integer NOT NULL DEFAULT 0
    CHECK (failures_in_a_row >= 0);
ALTER TABLE domains ADD COLUMN unreachable_since timestamptz;
-- When the blocklist was last looked up by a Check, which does so once a
-- day.
ALTER TABLE domains ADD COLUMN dbl_checked_at timestamptz;
-- The stage the Domain last dropped from, and when, shown to its Workspace
-- until it climbs again.
ALTER TABLE domains ADD COLUMN dropped_from text
    CHECK (dropped_from IN ('sending_ready', 'receiving'));
ALTER TABLE domains ADD COLUMN dropped_at timestamptz;

-- All of these are bookkeeping: only the stage changes they go with reach
-- the audit trail.
DROP TRIGGER audit ON domains;
CREATE TRIGGER audit AFTER INSERT OR UPDATE OR DELETE ON domains
    FOR EACH ROW EXECUTE FUNCTION audit_row('', 'dbl_clean_at,stage_changed_at,last_check,checked_at,check_claimed_at,failures_in_a_row,unreachable_since,dbl_checked_at,dropped_from,dropped_at');

SET LOCAL posthouse.actor = 'migration';
UPDATE domains SET stage_changed_at = created_at;

-- Every Domain gets its first Check now; each then queues its next.
INSERT INTO jobs (kind, payload, key)
SELECT 'domain-check', jsonb_build_object('domain_id', id), 'domain-check:' || id
FROM domains
ON CONFLICT (key) WHERE dead_at IS NULL DO NOTHING;
