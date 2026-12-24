-- Copies one Message out of a database restored from a backup, for
-- paste-message.sql to put in the live one (docs/deleted-mail.md). Run it
-- after setting posthouse.mailbox and posthouse.message to the Mailbox's ID and
-- the Message's: another Mailbox may hold the same Message ID (docs/adr/0012).
-- Without either, it fails, naming the one missing. It changes nothing.
--
-- It prints one SQL statement, which holds the Message's addresses, subject
-- and snippet: pass it straight on, and never save it. It first turns off the
-- live database's own logging for the session, since Postgres logs a statement
-- that fails.
SELECT format(
    'SET log_min_messages = panic; CREATE TEMP TABLE copied AS SELECT %L::jsonb AS row;',
    jsonb_build_object(
        'message', to_jsonb(m),
        'thread', to_jsonb(t),
        'labels', (
            SELECT coalesce(jsonb_agg(l.label_id), '[]') FROM message_labels l
            WHERE l.mailbox_id = m.mailbox_id AND l.message_id = m.id
        ),
        'references', (
            SELECT coalesce(jsonb_agg(r.referenced), '[]') FROM message_references r
            WHERE r.mailbox_id = m.mailbox_id AND r.message_id = m.id
        )
    )
)
FROM messages m
JOIN threads t ON t.mailbox_id = m.mailbox_id AND t.id = m.thread_id
WHERE m.mailbox_id = current_setting('posthouse.mailbox')::uuid
  AND m.id = current_setting('posthouse.message')::uuid;
