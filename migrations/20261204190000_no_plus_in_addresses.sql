-- An Address never contains a `+`: mail to joel+anything@ is delivered to
-- joel@ (docs/adr/0019), so a `+` Address could never receive mail.
ALTER TABLE addresses ADD CONSTRAINT addresses_no_plus
    CHECK (position('+' IN local_part) = 0);
