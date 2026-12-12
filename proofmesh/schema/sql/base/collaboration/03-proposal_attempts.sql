CREATE TABLE IF NOT EXISTS proposal_attempts (member_key TEXT NOT NULL, created_at DOUBLE PRECISION NOT NULL);
CREATE INDEX IF NOT EXISTS proposal_attempts_time ON proposal_attempts(created_at);
