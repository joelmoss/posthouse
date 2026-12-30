-- The name in the From of what is written in a Mailbox (docs/engine.md, "Drafts"). NULL until the
-- next `/v1/me` gives one, and while the Mailbox has none.
ALTER TABLE mailboxes ADD COLUMN name TEXT;
