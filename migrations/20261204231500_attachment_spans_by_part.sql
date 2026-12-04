-- Each Message's attachment spans are kept under their part numbers, as
-- `{"2": {start, end, encoding}}` (docs/receiving-mail.md), so a download of
-- one part finds its span directly.
ALTER TABLE messages ALTER COLUMN attachment_spans SET DEFAULT '{}';
UPDATE messages SET attachment_spans = '{}' WHERE attachment_spans = '[]';
