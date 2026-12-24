-- Which of a Delivery's handovers Postfix is known to have taken, by its answer
-- or by its report that it then gave up (docs/sending-mail.md). `handovers` is
-- the highest number used, which may be one Postfix refused. Kept apart, so a
-- second report of a handover isn't taken for another copy sent.
--
-- Empty until Postfix says so: one that Joel closed as sent has none. Those
-- handed over before this have none either, though Postfix took their latest.
ALTER TABLE deliveries
    ADD COLUMN taken_handovers integer[] NOT NULL DEFAULT '{}';
