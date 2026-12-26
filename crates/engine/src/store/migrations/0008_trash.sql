-- A Message in Trash counts only towards the Trash View. So a Thread has up to two rows: one for
-- its Messages in Trash, which that View lists, and one for the rest, which every other View does.
-- `Writes::work_out_trash` then works out again each Thread with a Message in Trash, from what the
-- store holds.
CREATE TABLE new_threads (
    mailbox_id BLOB NOT NULL REFERENCES mailboxes (id) ON DELETE CASCADE,
    id BLOB NOT NULL,
    -- Whether it describes the Thread's Messages in Trash, or the rest.
    in_trash INTEGER NOT NULL,
    -- From the newest of them.
    received_at TEXT NOT NULL,
    subject TEXT NOT NULL,
    snippet TEXT NOT NULL,
    -- Everyone in them, as the protocol's JSON.
    people TEXT NOT NULL,
    message_count INTEGER NOT NULL,
    unread INTEGER NOT NULL,
    starred INTEGER NOT NULL,
    PRIMARY KEY (mailbox_id, id, in_trash)
) STRICT, WITHOUT ROWID;

INSERT INTO new_threads
SELECT mailbox_id, id, 0, received_at, subject, snippet, people, message_count, unread, starred
FROM threads;

DROP TABLE threads;
ALTER TABLE new_threads RENAME TO threads;

-- Which of the Thread's rows the View lists.
ALTER TABLE view_threads ADD COLUMN in_trash INTEGER NOT NULL DEFAULT 0;

-- With it in the index, scrolling reads nothing else of the rows it passes over.
DROP INDEX view_threads_in_order;
CREATE INDEX view_threads_in_order
    ON view_threads (mailbox_id, label_id, sorted_at DESC, thread_id DESC, in_trash);
