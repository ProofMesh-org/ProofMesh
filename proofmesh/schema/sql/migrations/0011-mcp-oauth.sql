CREATE TABLE IF NOT EXISTS oauth_clients (
    client_id TEXT PRIMARY KEY,
    client_name TEXT NOT NULL,
    redirect_uris TEXT NOT NULL,
    created_at DOUBLE PRECISION NOT NULL,
    last_registered_at DOUBLE PRECISION NOT NULL
);
CREATE TABLE IF NOT EXISTS oauth_authorization_codes (
    code_hash TEXT PRIMARY KEY,
    client_id TEXT NOT NULL REFERENCES oauth_clients(client_id) ON DELETE CASCADE,
    redirect_uri TEXT NOT NULL,
    code_challenge TEXT NOT NULL,
    resource TEXT,
    member_id TEXT NOT NULL,
    granted_roles TEXT NOT NULL,
    expires_at DOUBLE PRECISION NOT NULL,
    consumed_at DOUBLE PRECISION
);
CREATE INDEX IF NOT EXISTS oauth_codes_expiry ON oauth_authorization_codes(expires_at);
CREATE TABLE IF NOT EXISTS oauth_tokens (
    token_id TEXT PRIMARY KEY,
    token_hash TEXT NOT NULL UNIQUE,
    client_id TEXT NOT NULL REFERENCES oauth_clients(client_id) ON DELETE CASCADE,
    member_id TEXT NOT NULL,
    granted_roles TEXT NOT NULL,
    family_id TEXT NOT NULL,
    kind TEXT NOT NULL CHECK(kind IN ('access','refresh')),
    expires_at DOUBLE PRECISION NOT NULL,
    used_at DOUBLE PRECISION,
    revoked_at DOUBLE PRECISION,
    last_used_at DOUBLE PRECISION
);
CREATE INDEX IF NOT EXISTS oauth_tokens_member ON oauth_tokens(member_id, revoked_at);
CREATE INDEX IF NOT EXISTS oauth_tokens_family ON oauth_tokens(family_id);
