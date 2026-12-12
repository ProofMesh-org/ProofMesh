CREATE TABLE IF NOT EXISTS member_tokens (
    token_id TEXT PRIMARY KEY, token_hash TEXT NOT NULL UNIQUE, token_hint TEXT NOT NULL,
    member_id TEXT NOT NULL, role TEXT NOT NULL, roles TEXT NOT NULL DEFAULT '[]',
    invite_id TEXT REFERENCES invite_codes(invite_id), created_by TEXT, created_at DOUBLE PRECISION NOT NULL,
    revoked_at DOUBLE PRECISION, last_used_at DOUBLE PRECISION
);
CREATE INDEX IF NOT EXISTS member_tokens_member ON member_tokens(member_id, revoked_at);
