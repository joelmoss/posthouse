-- Sending drafts (docs/engine.md, "Sending"). A `send` in the outbox can't be read by an engine from
-- before this. It has a row in `outbox_drafts` too, since it lies over its Message, goes by itself
-- and needs its raw message kept, as a `save_draft` does.

-- For a `send`, the row of `drafts` that holds what it sends, which stays until the server's answer
-- has synced. So whatever becomes of the send, the text is there to be a draft. NULL for a save.
ALTER TABLE outbox_drafts ADD COLUMN draft BLOB;

-- The History the server was in as the send was first tried. NULL until then. It never changes, so
-- a server that was restored since can tell that the message may have gone out already.
ALTER TABLE outbox_drafts ADD COLUMN first_tried_in BLOB;

-- 1 for a save, or a `send`, queued once the store knew that the draft's Message had gone. Whoever
-- sends it then means to, so the server's answer that it was deleted doesn't stop it. NULL otherwise.
ALTER TABLE outbox_drafts ADD COLUMN knew_gone INTEGER;

CREATE INDEX outbox_sends ON outbox_drafts (mailbox_id, message_id) WHERE draft IS NOT NULL;

-- For a `send` given up, the row of `drafts` that has the text, so that the app can open it.
-- `mailbox_id` is that of any Action given up from now on.
ALTER TABLE dropped_actions ADD COLUMN draft BLOB;
ALTER TABLE dropped_actions ADD COLUMN mailbox_id BLOB;
