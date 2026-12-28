-- Whether any of the Messages that a Thread's row describes has an attachment. A Thread partly in
-- Trash has two rows, and the outbox may change which Message is in which. SQL can't tell, so
-- `Writes::work_out_attachments` works those out again.
ALTER TABLE threads ADD COLUMN has_attachments INTEGER NOT NULL DEFAULT 0;

UPDATE threads SET has_attachments = 1
WHERE (mailbox_id, id) IN (SELECT mailbox_id, thread_id FROM messages WHERE attachments <> '[]');

-- A message with large attachments is downloaded without what they hold, in a file of its own. 0
-- is for one of which only that is here.
ALTER TABLE bodies ADD COLUMN is_whole INTEGER NOT NULL DEFAULT 1;
