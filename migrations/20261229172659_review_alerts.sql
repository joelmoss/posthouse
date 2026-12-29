-- Telling Joel of a Review that stops a Domain's mail (docs/domain-checks.md, "Reviews"), and what
-- the admin page needs to say what else stops it.

-- When Joel was told that this Review holds mail, so that he is told once. Empty while its Domain
-- can't send in any case.
ALTER TABLE domain_reviews ADD COLUMN alerted_at timestamptz;

-- That is bookkeeping: setting it writes no audit entry.
DROP TRIGGER audit ON domain_reviews;
CREATE TRIGGER audit AFTER INSERT OR UPDATE OR DELETE ON domain_reviews
    FOR EACH ROW EXECUTE FUNCTION audit_row('', 'alerted_at');

-- As before, and now also whether a Domain's Reviews would stop it but for one of them.
DROP FUNCTION held_by_review(uuid);
CREATE FUNCTION held_by_review(of_domain uuid, but_for uuid DEFAULT NULL) RETURNS text
LANGUAGE sql VOLATILE AS $$
    SELECT CASE WHEN bool_or(state = 'decided_against') THEN 'refused'
                WHEN bool_or(state = 'open') THEN 'in_review' END
    FROM domain_reviews WHERE domain_id = of_domain AND id IS DISTINCT FROM but_for
$$;
