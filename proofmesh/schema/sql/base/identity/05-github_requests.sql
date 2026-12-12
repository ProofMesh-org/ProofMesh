CREATE TABLE IF NOT EXISTS github_requests (
    github_id BIGINT PRIMARY KEY, login TEXT NOT NULL, member_id TEXT NOT NULL, credential_hash TEXT NOT NULL,
    requested_at DOUBLE PRECISION NOT NULL, request_id TEXT NOT NULL UNIQUE, roles TEXT NOT NULL
);
