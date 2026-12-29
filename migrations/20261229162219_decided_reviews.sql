-- Deciding a Review (docs/domain-checks.md, "Reviews"): a person clears it, or decides against its
-- Domain. Every Review from before this is open, so its Domain sends nothing until it is decided.

ALTER TABLE domain_reviews
    ADD COLUMN state      text NOT NULL DEFAULT 'open'
                          CHECK (state IN ('open', 'cleared', 'decided_against')),
    -- When it was last decided. Who by, and why, is the actor in the audit trail.
    ADD COLUMN decided_at timestamptz,
    ADD CONSTRAINT domain_reviews_decided CHECK ((state = 'open') = (decided_at IS NULL));

-- Whether a Domain's Reviews stop it sending: 'refused' if any was decided against, or else
-- 'in_review' if any is open. Empty if neither.
--
-- It is volatile, as `sending_is_on` is, so that it sees what has been committed by the time it is
-- asked.
CREATE FUNCTION held_by_review(of_domain uuid) RETURNS text
LANGUAGE sql VOLATILE AS $$
    SELECT CASE WHEN bool_or(state = 'decided_against') THEN 'refused'
                WHEN bool_or(state = 'open') THEN 'in_review' END
    FROM domain_reviews WHERE domain_id = of_domain
$$;

-- When a blocklist lookup last found the Domain on no list at all. `dbl_clean_at` is set by a
-- listing as an abused legitimate domain too, and is the first such time, not the last. A listing
-- a person has cleared opens another Review only if it is found again after this.
ALTER TABLE domains ADD COLUMN dbl_unlisted_at timestamptz;

-- It is bookkeeping, as the others are.
DROP TRIGGER audit ON domains;
CREATE TRIGGER audit AFTER INSERT OR UPDATE OR DELETE ON domains
    FOR EACH ROW EXECUTE FUNCTION audit_row('', 'dbl_clean_at,stage_changed_at,last_check,checked_at,check_claimed_at,failures_in_a_row,unreachable_since,dbl_checked_at,dropped_from,dropped_at,dbl_unlisted_at');
