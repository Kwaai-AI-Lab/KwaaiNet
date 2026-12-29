-- Pending node-binding challenges (F-015): a binding is only minted after
-- the requester proves control of the node's libp2p key by signing the
-- challenge. Single-use (taken rows are deleted), 5-minute TTL like the
-- WebAuthn challenges.
CREATE TABLE IF NOT EXISTS node_binding_challenges (
    challenge_id UUID        PRIMARY KEY DEFAULT gen_random_uuid(),
    passkey_did  TEXT        NOT NULL,
    node_did     TEXT        NOT NULL,
    challenge    BYTEA       NOT NULL,
    created_at   TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    expires_at   TIMESTAMPTZ NOT NULL DEFAULT NOW() + INTERVAL '5 minutes'
);
