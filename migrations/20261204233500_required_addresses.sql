-- Every Domain past Unverified has the Required addresses postmaster@ and
-- abuse@ (docs/adr/0021). They are ordinary Addresses, so mail to them is
-- found and delivered like any other, marked so the database keeps them.
ALTER TABLE addresses ADD COLUMN required boolean NOT NULL DEFAULT false;
ALTER TABLE addresses ADD CONSTRAINT addresses_required_names
    CHECK (NOT required OR local_part IN ('postmaster', 'abuse'));

-- Gives a Domain past Unverified its Required addresses. They go to the
-- Mailbox of the Domain's oldest Address, or with none, to the Workspace's
-- oldest Mailbox. An Address already named postmaster@ or abuse@ becomes the
-- Required one where it is. None is made Primary. Running it again changes
-- nothing. A Workspace with no Mailbox gets none yet, as it can't take mail.
--
-- Every Check of a Domain past Unverified calls it, in the Check's own
-- transaction, so one that missed them gets them on its next Check. This
-- migration calls it too, so the two can't make them differently.
CREATE FUNCTION create_required_addresses(for_domain uuid) RETURNS void
    LANGUAGE sql AS $$
    INSERT INTO addresses (workspace_id, domain_id, mailbox_id, local_part, required)
    SELECT d.workspace_id, d.id, target.mailbox_id, required.local_part, true
    FROM domains d
    CROSS JOIN unnest(ARRAY['postmaster', 'abuse']) AS required (local_part)
    CROSS JOIN LATERAL (
        SELECT coalesce(
            (SELECT a.mailbox_id FROM addresses a WHERE a.domain_id = d.id
             ORDER BY a.created_at, a.id LIMIT 1),
            (SELECT m.id FROM mailboxes m WHERE m.workspace_id = d.workspace_id
             ORDER BY m.created_at, m.id LIMIT 1)
        ) AS mailbox_id
    ) AS target
    WHERE d.id = for_domain AND d.stage <> 'unverified' AND target.mailbox_id IS NOT NULL
    ON CONFLICT (domain_id, local_part) DO UPDATE SET required = true
        WHERE NOT addresses.required
$$;

-- A Required address can't be deleted while its Domain exists. Every path
-- that removes a Domain deletes its Addresses first, as their foreign key
-- asks, so the Domain is still there when they go. The check waits for the
-- end of the transaction instead: by then a Domain being removed is gone,
-- and only a plain Address delete is refused.
CREATE FUNCTION addresses_keep_required() RETURNS trigger
    LANGUAGE plpgsql AS $$
BEGIN
    IF EXISTS (SELECT 1 FROM domains WHERE id = OLD.domain_id) THEN
        RAISE EXCEPTION 'A Required address can''t be deleted while its Domain exists.'
            USING ERRCODE = 'restrict_violation',
                  HINT = 'Move it to another Mailbox instead (docs/adr/0021).';
    END IF;
    RETURN NULL;
END
$$;

CREATE CONSTRAINT TRIGGER keep_required AFTER DELETE ON addresses
    DEFERRABLE INITIALLY DEFERRED
    FOR EACH ROW WHEN (OLD.required) EXECUTE FUNCTION addresses_keep_required();

-- A Required address can move to another Mailbox, but keeps its name, its
-- Domain and its mark, or it could be renamed and then deleted.
CREATE FUNCTION addresses_guard_required() RETURNS trigger
    LANGUAGE plpgsql AS $$
BEGIN
    IF NOT NEW.required OR NEW.domain_id <> OLD.domain_id
       OR NEW.local_part <> OLD.local_part THEN
        RAISE EXCEPTION 'A Required address keeps its name and Domain.'
            USING ERRCODE = 'restrict_violation';
    END IF;
    RETURN NEW;
END
$$;

CREATE TRIGGER guard_required BEFORE UPDATE ON addresses
    FOR EACH ROW WHEN (OLD.required) EXECUTE FUNCTION addresses_guard_required();

-- A Mailbox that an Address delivers into can't be deleted: their foreign
-- key has no cascade. So a Mailbox holding a Required address must have it
-- moved first, as ADR 0021 asks, and Mailbox deletion needs no rule of its
-- own.

SET LOCAL posthouse.actor = 'migration';
SELECT create_required_addresses(id) FROM domains WHERE stage <> 'unverified';
