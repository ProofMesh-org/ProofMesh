CREATE TABLE IF NOT EXISTS github_flows (
    state_hash TEXT PRIMARY KEY, verifier TEXT NOT NULL, expires_at DOUBLE PRECISION NOT NULL
);
