-- The domain checks at sign-up (docs/build-plan.md, step 6): Spamhaus's
-- domain blocklist, and the age of the registered domain. What they find
-- that needs a person to look at is a Review, resolved from M2's review
-- page.

-- When a blocklist lookup last came back clean, or listed only as an abused
-- legitimate domain. A Domain can't move past Unverified without one, so a
-- Domain whose lookup failed waits for the dbl-lookup job, and one the job
-- found listed never gets there.
ALTER TABLE domains ADD COLUMN dbl_clean_at timestamptz;

-- dbl_clean_at is bookkeeping: setting it writes no audit entry.
DROP TRIGGER audit ON domains;
CREATE TRIGGER audit AFTER INSERT OR UPDATE OR DELETE ON domains
    FOR EACH ROW EXECUTE FUNCTION audit_row('', 'dbl_clean_at');

-- Domains past Unverified signed up before the blocklist was checked. Their
-- ownership is proven, and none were listed when this was written.
SET LOCAL posthouse.actor = 'migration';
UPDATE domains SET dbl_clean_at = now() WHERE stage <> 'unverified';

ALTER TABLE domains ADD CONSTRAINT domains_dbl_clean_to_verify
    CHECK (stage = 'unverified' OR dbl_clean_at IS NOT NULL);

-- Unverified Domains signed up before the blocklist was checked get their
-- lookup now, and their age looked up too.
INSERT INTO jobs (kind, payload, key)
SELECT kind, jsonb_build_object('domain_id', id), kind || ':' || id
FROM domains, unnest(ARRAY['dbl-lookup', 'rdap-age']) AS kind
WHERE stage = 'unverified';

CREATE TABLE domain_reviews (
    id           uuid        PRIMARY KEY DEFAULT uuidv7(),
    workspace_id uuid        NOT NULL,
    domain_id    uuid        NOT NULL,
    -- dbl_abused   listed by Spamhaus as an abused legitimate domain
    -- dbl_listed   listed as spam, phishing, malware or botnet, found by a
    --              lookup retried after sign-up
    -- dbl_unknown  the retried lookup kept failing, so it can't be Verified
    -- new_domain   registered less than 30 days ago
    -- age_unknown  its registry wouldn't say when it was registered
    reason       text        NOT NULL
                             CHECK (reason IN ('dbl_abused', 'dbl_listed', 'dbl_unknown',
                                               'new_domain', 'age_unknown')),
    -- What the check found, such as the listing or the registration date.
    details      jsonb       NOT NULL DEFAULT '{}',
    raised_at    timestamptz NOT NULL DEFAULT now(),
    FOREIGN KEY (workspace_id, domain_id) REFERENCES domains (workspace_id, id)
);

CREATE INDEX domain_reviews_domain ON domain_reviews (domain_id);

CREATE TRIGGER audit AFTER INSERT OR UPDATE OR DELETE ON domain_reviews
    FOR EACH ROW EXECUTE FUNCTION audit_row('', '');
