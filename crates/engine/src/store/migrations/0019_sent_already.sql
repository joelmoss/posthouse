-- Asking before a message goes twice (docs/engine.md, "Sending"). An engine from before this would
-- send such a draft without asking.

-- 1 for a draft whose message went already, as the server said of a save or a `send` of it. It is a
-- draft of its own, which the server would send as a second message. 0 again once the person has
-- agreed to that.
ALTER TABLE drafts ADD COLUMN was_sent INTEGER NOT NULL DEFAULT 0;

UPDATE drafts SET was_sent = 1 WHERE id IN (
    SELECT draft FROM dropped_actions
    WHERE reason = 'sent_elsewhere' OR problem ->> 'type' LIKE '%/already-sent'
);
