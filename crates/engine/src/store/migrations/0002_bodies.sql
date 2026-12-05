-- Bodies on the device: which raw messages are cached, by content hash, in
-- the data directory's bodies/ folder. A hash is listed once its file is
-- complete and checked.

CREATE TABLE bodies (
    hash TEXT PRIMARY KEY
) STRICT, WITHOUT ROWID;

-- A body is opened by Message ID alone, and kept while any Message refers
-- to its hash.
CREATE INDEX messages_by_id ON messages (id);
CREATE INDEX messages_by_raw ON messages (raw);

-- Prefetch reads the newest Messages first.
CREATE INDEX messages_by_received_at ON messages (received_at);
