-- The history the synced version belongs to (sync spec, section 4). NULL
-- until first sync ends, and for a Mailbox synced before the server named its
-- histories, which resyncs.
ALTER TABLE mailboxes ADD COLUMN synced_history BLOB;
