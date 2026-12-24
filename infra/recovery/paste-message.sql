-- Puts a Message that copy-message.sql copied back in the live database
-- (docs/deleted-mail.md). Run it after the statement that script printed, in
-- the same session. It does all of it or nothing, and refuses a Message the
-- Mailbox already holds, so running it twice adds nothing.
--
-- The Message goes forward like any other write, with the Mailbox's next
-- version, so every Device fetches it. It takes a new ID, since the old one's
-- deletion marker tells Devices to remove it. It leaves Trash, and goes to
-- the Inbox if none of its other Labels is left.
BEGIN;
SET LOCAL posthouse.actor = 'operator: bring back a deleted message';
DO $$
DECLARE
    copy        jsonb := (SELECT row FROM copied);
    message     messages := jsonb_populate_record(NULL::messages, copy->'message');
    old_id      uuid := message.id;
    new_version bigint;
BEGIN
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

    INSERT INTO threads
    SELECT * FROM jsonb_populate_record(NULL::threads, copy->'thread')
    ON CONFLICT DO NOTHING;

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
