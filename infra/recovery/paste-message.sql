-- Puts a Message that copy-message.sql copied back in the live database
-- (docs/deleted-mail.md). Run it after the statement that script printed, in
-- the same session. It does all of it or nothing, and refuses a Message the
-- Mailbox already holds, so running it twice adds nothing.
--
-- The Message goes forward like any other write, with the Mailbox's next
-- version, so every Device fetches it. It takes a new ID, since the old one's
-- deletion marker tells Devices to remove it. It leaves Trash, and goes to
-- the Inbox if none of its other Labels is left.
--
-- It is threaded as `thread` in crates/server/src/ingest.rs threads mail that
-- arrives, since replies may have come, and Threads merged, while it was gone.
--
-- It holds the raw message as the server does before naming one
-- (crates/server/src/storage/clean_up.rs), so the clean-up can't remove that at the
-- same moment. It waits for a removal under way, and refuses for 5 minutes after one
-- that stopped part-way.
BEGIN;
SET LOCAL posthouse.actor = 'operator: bring back a deleted message';
DO $$
DECLARE
    copy        jsonb := (SELECT row FROM copied);
    message     messages := jsonb_populate_record(NULL::messages, copy->'message');
    old_id      uuid := message.id;
    new_version bigint;
    own         bytea;
    linked      uuid[] := '{}';
    workspace   uuid := (SELECT workspace_id FROM mailboxes WHERE id = message.mailbox_id);
BEGIN
    -- Before the Mailbox, as the server takes them.
    PERFORM pg_advisory_xact_lock_shared(raw_lock(workspace, message.raw_hash));
    IF EXISTS (
        SELECT 1 FROM raw_removals r
        WHERE r.workspace_id = workspace AND r.raw_hash = message.raw_hash
          AND may_still_land(r.began_at)
    ) THEN
        RAISE EXCEPTION 'the raw message is being removed: run this again in 5 minutes';
    END IF;
    UPDATE mailboxes SET version = version + 1 WHERE id = message.mailbox_id
    RETURNING version INTO new_version;
    IF NOT FOUND THEN
        RAISE EXCEPTION 'the Message''s Mailbox is not in this database';
    END IF;
    IF EXISTS (
        SELECT 1 FROM messages m WHERE m.mailbox_id = message.mailbox_id
        AND (m.id = old_id OR m.raw_hash = message.raw_hash)
    ) THEN
        RAISE EXCEPTION 'the Mailbox already holds this Message';
    END IF;

    -- The Threads it is linked to, earliest first: those of the Messages it
    -- refers to or shares its Message-ID with, and of those that refer to it.
    -- Junk is linked to none. A Message-ID too long to be real isn't followed.
    IF NOT (copy->'thread'->>'junk')::boolean THEN
        IF octet_length(message.message_id_header) <= 998 THEN
            own := utf8_sha256(message.message_id_header);
        END IF;
        SELECT coalesce(array_agg(t.id ORDER BY t.created_at, t.id), '{}') INTO linked
        FROM threads t
        WHERE t.mailbox_id = message.mailbox_id AND NOT t.junk
          AND t.subject_key = copy->'thread'->>'subject_key'
          AND t.id IN (
              SELECT m.thread_id FROM messages m
              WHERE m.mailbox_id = message.mailbox_id
                AND (utf8_sha256(m.message_id_header) = own
                     OR utf8_sha256(m.message_id_header) IN (
                         SELECT r::bytea FROM jsonb_array_elements_text(copy->'references') r))
              UNION
              SELECT m.thread_id FROM message_references r
              JOIN messages m ON m.mailbox_id = r.mailbox_id AND m.id = r.message_id
              WHERE r.mailbox_id = message.mailbox_id AND r.referenced = own);
    END IF;
    IF cardinality(linked) = 0 THEN
        -- Its old Thread, made again if it has gone.
        INSERT INTO threads
        SELECT * FROM jsonb_populate_record(NULL::threads, copy->'thread')
        ON CONFLICT DO NOTHING;
    ELSE
        message.thread_id := linked[1];
        UPDATE messages SET thread_id = linked[1], version = new_version
        WHERE mailbox_id = message.mailbox_id AND thread_id = ANY(linked[2:]);
        DELETE FROM threads
        WHERE mailbox_id = message.mailbox_id AND id = ANY(linked[2:]);
    END IF;

    INSERT INTO uploads (mailbox_id, raw_hash) VALUES (message.mailbox_id, message.raw_hash)
    ON CONFLICT ON CONSTRAINT uploads_pkey DO UPDATE SET held_at = now();

    message.id := uuidv7();
    message.version := new_version;
    INSERT INTO messages VALUES (message.*);

    INSERT INTO message_labels (mailbox_id, message_id, label_id)
    SELECT l.mailbox_id, message.id, l.id FROM labels l
    WHERE l.mailbox_id = message.mailbox_id
      AND copy->'labels' ? l.id::text
      AND l.role IS DISTINCT FROM 'trash';
    IF NOT FOUND THEN
        INSERT INTO message_labels (mailbox_id, message_id, label_id)
        SELECT l.mailbox_id, message.id, l.id FROM labels l
        WHERE l.mailbox_id = message.mailbox_id AND l.role = 'inbox';
    END IF;

    INSERT INTO message_references (mailbox_id, message_id, referenced)
    SELECT message.mailbox_id, message.id, r::bytea
    FROM jsonb_array_elements_text(copy->'references') r;

    RAISE NOTICE 'brought back as Message %', message.id;
END
$$;
COMMIT;
