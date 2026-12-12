CREATE TABLE IF NOT EXISTS github_legacy_usage (
    credential_hash TEXT PRIMARY KEY, last_used_at DOUBLE PRECISION NOT NULL
);
