-- Telling the sender when a Delivery fails (docs/sending-mail.md): which
-- reports a Delivery has had, so each is made once, and which recipients our
-- own outbound Postfix gave up on, and why.

-- Not audited: it is mail, as `deliveries` is.
--
-- A row is written with the Message that holds its report, and stays when that
-- Message is deleted, so a report that comes again isn't filed again.
CREATE TABLE delivery_reports (
    delivery_id  uuid        NOT NULL REFERENCES deliveries (id) ON DELETE CASCADE,
    -- SHA-256 of the raw report. Postfix can send several for one Delivery, as
    -- it gives up on some recipients before others.
    raw_hash     bytea       NOT NULL CHECK (length(raw_hash) = 32),
    -- Whether our own outbound Postfix sent it. If not, the server wrote it,
    -- for a Delivery that failed before Postfix had it.
    from_postfix boolean     NOT NULL,
    created_at   timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (delivery_id, raw_hash)
);

-- The server writes at most one for a Delivery.
CREATE UNIQUE INDEX delivery_reports_our_own ON delivery_reports (delivery_id)
    WHERE NOT from_postfix;

-- Each recipient a report from our own outbound Postfix names. Nothing that
-- came from outside is ever written here, so it can be trusted to say which
-- addresses don't exist.
CREATE TABLE failed_recipients (
    delivery_id uuid     NOT NULL,
    raw_hash    bytea    NOT NULL,
    -- As the Delivery has it.
    recipient   text     NOT NULL CHECK (recipient <> ''),
    -- Its enhanced status code (RFC 3463), such as 5.1.1 for no such address.
    status      text     NOT NULL CHECK (status ~ '^[245]\.[0-9]{1,3}\.[0-9]{1,3}$'),
    -- The code of the other server's reply, such as 550. Empty when Postfix
    -- gave up with no reply to go by, so the status is its own.
    reply_code  smallint CHECK (reply_code BETWEEN 200 AND 599),
    PRIMARY KEY (delivery_id, raw_hash, recipient),
    FOREIGN KEY (delivery_id, raw_hash) REFERENCES delivery_reports ON DELETE CASCADE
);
