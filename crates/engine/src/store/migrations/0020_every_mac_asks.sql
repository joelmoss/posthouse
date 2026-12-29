-- Asking on every Mac before a message goes twice (docs/engine.md, "Sending"). An engine from
-- before this would not keep what the server says of a draft, nor tell it that the person agreed.

-- What the server says: 1 for a draft whose message went already, 0 for any other. NULL if it
-- hasn't said, as one from before this doesn't, nor has it of what was synced before this.
ALTER TABLE messages ADD COLUMN was_sent INTEGER;

-- 1 once the person has agreed that a draft with `was_sent` goes, until the server says that it
-- knows. `was_sent` itself stays 1 till then.
ALTER TABLE drafts ADD COLUMN may_repeat INTEGER NOT NULL DEFAULT 0;

-- An older engine didn't note whether the person had agreed to a `send` that waits. It is taken for
-- one that nobody was asked about, so if the server refuses it, the person is asked, perhaps again.
-- Were nothing said, it could go twice with no question.
UPDATE outbox SET action = json_set(action, '$.may_repeat', json('false'))
WHERE action ->> 'type' = 'send';
