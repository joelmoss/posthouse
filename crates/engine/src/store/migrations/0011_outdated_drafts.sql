-- Whether another Device has saved the draft since it was last saved or opened here, so the server's
-- is the newer. After a restore of the server the two hashes alone can't say.
ALTER TABLE drafts ADD COLUMN outdated INTEGER NOT NULL DEFAULT 0;
