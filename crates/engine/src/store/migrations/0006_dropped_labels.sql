-- The Labels a dropped Action named, as the protocol's JSON, so the app can say what it would have
-- done even once its Mailbox has gone.
--
-- An engine from before this can't read the outbox's Label changes. This version keeps it from
-- opening a store that may hold some.
ALTER TABLE dropped_actions ADD COLUMN labels TEXT NOT NULL DEFAULT '[]';
