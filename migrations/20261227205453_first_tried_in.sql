-- A Delivery for a send that a Device first tried before a restore (docs/sending-mail.md, "One a
-- Device tried before a restore"). It may have gone then, under another ID that the restore lost.

ALTER TABLE deliveries
    -- The history the Device first tried it in, for such a Delivery only. It refers to no row, since
    -- the restore can have lost that too. While its first handover is the one in doubt, Postfix's
    -- log can't settle it by its ID.
    ADD COLUMN first_tried_in   uuid,
    -- When Joel was last told of one, so that he is told again only a day later.
    ADD COLUMN doubt_alerted_at timestamptz;
