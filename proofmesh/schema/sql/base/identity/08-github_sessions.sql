CREATE TABLE IF NOT EXISTS github_sessions (
    session_hash TEXT PRIMARY KEY, github_id BIGINT NOT NULL, login TEXT NOT NULL,
    expires_at DOUBLE PRECISION NOT NULL
);
