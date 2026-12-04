-- DKIM keys (docs/build-plan.md, step 6). Each Domain gets two 2048-bit RSA
-- keys when it becomes Verified, made and published by the dkim-publish
-- job: `ph1` signs, and `ph2` is the next key, already published for the
-- first rotation. The public keys are published as TXT records at
-- `<selector>.<domain id>.dkim.posthousemail.net`, which the customer's
-- CNAMEs at `<selector>._domainkey.<domain>` point to.

CREATE TABLE dkim_keys (
    workspace_id       uuid        NOT NULL,
    domain_id          uuid        NOT NULL,
    selector           text        NOT NULL CHECK (selector IN ('ph1', 'ph2')),
    -- The public key, as the `p=` of its DKIM record: base64 of its DER
    -- SubjectPublicKeyInfo. It is published, so it isn't secret.
    public_key         text        NOT NULL CHECK (public_key <> ''),
    -- The private key, as PKCS#8 DER, encrypted with AES-256-GCM under the
    -- master key of `master_key_version`, with this nonce. The Domain's ID
    -- and the selector are bound in as associated data, so a key can't be
    -- moved to another row and still decrypt.
    private_key        bytea       NOT NULL,
    nonce              bytea       NOT NULL CHECK (length(nonce) = 12),
    master_key_version integer     NOT NULL CHECK (master_key_version > 0),
    created_at         timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (domain_id, selector),
    -- Deleting a Domain, by hand or not, deletes its keys, and the trigger
    -- below queues their removal from DNS.
    FOREIGN KEY (workspace_id, domain_id) REFERENCES domains (workspace_id, id) ON DELETE CASCADE
);

-- The private key is secret: entries only ever say it changed.
CREATE TRIGGER audit AFTER INSERT OR UPDATE OR DELETE ON dkim_keys
    FOR EACH ROW EXECUTE FUNCTION audit_row('private_key', '');

-- A key deleted, with its Domain or on its own, queues the job that removes
-- its published record. The row is gone by the time the job runs, so the
-- payload holds the record's name.
CREATE FUNCTION dkim_key_deleted() RETURNS trigger
    LANGUAGE plpgsql AS $$
DECLARE
    name text := OLD.selector || '.' || OLD.domain_id || '.dkim.posthousemail.net';
BEGIN
    INSERT INTO jobs (kind, payload, key)
    VALUES ('dkim-unpublish', jsonb_build_object('name', name), 'dkim-unpublish:' || name)
    ON CONFLICT (key) WHERE dead_at IS NULL DO NOTHING;
    RETURN NULL;
END
$$;

CREATE TRIGGER unpublish AFTER DELETE ON dkim_keys
    FOR EACH ROW EXECUTE FUNCTION dkim_key_deleted();

-- Domains already past Unverified get their keys now.
INSERT INTO jobs (kind, payload, key)
SELECT 'dkim-publish', jsonb_build_object('domain_id', id), 'dkim-publish:' || id
FROM domains
WHERE stage <> 'unverified'
ON CONFLICT (key) WHERE dead_at IS NULL DO NOTHING;
