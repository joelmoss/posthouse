-- A draft whose message went already, so that every Device asks before it goes twice
-- (docs/specs/sync-protocol.md, "A draft whose message went already").

-- True for a draft kept for a save since the one it was for had been sent, and for what was made of
-- such a draft since. False again once a person has agreed that it goes, or it is sent. No draft
-- from before this is marked.
ALTER TABLE messages ADD COLUMN was_sent boolean NOT NULL DEFAULT false;

-- The same of a draft as it was deleted for good, since a save of it makes another.
ALTER TABLE deletion_markers ADD COLUMN was_sent boolean NOT NULL DEFAULT false;
