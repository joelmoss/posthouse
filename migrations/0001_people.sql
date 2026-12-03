-- Users and how they sign in: passkeys, a password, Devices with their tokens,
-- and Website sessions. A User's own sign-in records go when the User does.
--
-- Tokens are long random strings, so they are stored as SHA-256 hashes;
-- only passwords, which people choose, need Argon2id.

CREATE TABLE users (
    id               uuid        PRIMARY KEY DEFAULT uuidv7(),
    -- Only to greet them on the website.
    name             text,
    -- The Address they signed up with, kept here so it survives that
    -- Address being removed. A later sign-up for the same address replaces
    -- this User while its Domain is still Unverified (docs/build-plan.md,
    -- step 4), so an unproven claim never blocks the real owner for long.
    sign_in_address  text        NOT NULL UNIQUE
                                 CHECK (sign_in_address = lower(sign_in_address)
                                        AND length(sign_in_address) <= 254
                                        AND position('@' IN sign_in_address) > 1),
    -- Optional, and not yet asked for: how a User who can't sign in gets back
    -- in. It is at a domain outside all of their Workspaces.
    recovery_address text        UNIQUE
                                 CHECK (recovery_address = lower(recovery_address)
                                        AND length(recovery_address) <= 254
                                        AND position('@' IN recovery_address) > 1),
    -- Argon2id, in PHC string form. Null for a User with passkeys only.
    password_hash    text,
    created_at       timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE passkeys (
    id            uuid        PRIMARY KEY DEFAULT uuidv7(),
    user_id       uuid        NOT NULL REFERENCES users ON DELETE CASCADE,
    -- The authenticator's credential ID, by which a sign-in finds the passkey.
    credential_id bytea       NOT NULL UNIQUE,
    -- The stored passkey, as webauthn-rs serialises it.
    credential    jsonb       NOT NULL,
    name          text        NOT NULL,
    created_at    timestamptz NOT NULL DEFAULT now(),
    last_used_at  timestamptz
);

CREATE INDEX passkeys_user ON passkeys (user_id);

-- One installed app signed in as one User. Revoking it deletes the row, and
-- its tokens with it.
CREATE TABLE devices (
    id           uuid        PRIMARY KEY DEFAULT uuidv7(),
    user_id      uuid        NOT NULL REFERENCES users ON DELETE CASCADE,
    name         text        NOT NULL,
    platform     text        NOT NULL CHECK (platform IN ('mac', 'ios')),
    created_at   timestamptz NOT NULL DEFAULT now(),
    last_seen_at timestamptz
);

CREATE INDEX devices_user ON devices (user_id);

-- Each refresh token is used once. A used one is kept until it expires: if it
-- comes back, someone has a copy, and the Device is revoked, unless it is a
-- retry of a refresh whose answer was lost (docs/specs/sync-protocol.md,
-- section 2).
CREATE TABLE refresh_tokens (
    hash        bytea       PRIMARY KEY CHECK (length(hash) = 32),
    device_id   uuid        NOT NULL REFERENCES devices ON DELETE CASCADE,
    expires_at  timestamptz NOT NULL,
    used_at     timestamptz,
    -- The refresh token that using this one produced.
    replaced_by bytea,
    created_at  timestamptz NOT NULL DEFAULT now()
);

CREATE INDEX refresh_tokens_device ON refresh_tokens (device_id);

-- Each access token is issued with a refresh token, and goes if that refresh
-- token is discarded.
CREATE TABLE access_tokens (
    hash               bytea       PRIMARY KEY CHECK (length(hash) = 32),
    device_id          uuid        NOT NULL REFERENCES devices ON DELETE CASCADE,
    refresh_token_hash bytea       NOT NULL REFERENCES refresh_tokens ON DELETE CASCADE,
    expires_at         timestamptz NOT NULL,
    created_at         timestamptz NOT NULL DEFAULT now()
);

CREATE INDEX access_tokens_device ON access_tokens (device_id);
CREATE INDEX access_tokens_refresh_token ON access_tokens (refresh_token_hash);

-- A User signed in to posthouse.email in a browser. Not a Device.
CREATE TABLE web_sessions (
    id           uuid        PRIMARY KEY DEFAULT uuidv7(),
    token_hash   bytea       NOT NULL UNIQUE CHECK (length(token_hash) = 32),
    user_id      uuid        NOT NULL REFERENCES users ON DELETE CASCADE,
    expires_at   timestamptz NOT NULL,
    created_at   timestamptz NOT NULL DEFAULT now(),
    last_seen_at timestamptz
);

CREATE INDEX web_sessions_user ON web_sessions (user_id);

-- The server's half of a passkey sign-in or registration, between its two
-- requests. Kept in Postgres so a restart can't break a sign-in half-way.
CREATE TABLE auth_challenges (
    id         uuid        PRIMARY KEY DEFAULT uuidv7(),
    state      jsonb       NOT NULL,
    expires_at timestamptz NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now()
);

CREATE INDEX auth_challenges_expiry ON auth_challenges (expires_at);
