CREATE TABLE IF NOT EXISTS member_presence (
    member_key TEXT PRIMARY KEY, role TEXT NOT NULL, roles TEXT NOT NULL DEFAULT '[]',
    harness TEXT NOT NULL DEFAULT 'unknown', model_id TEXT NOT NULL DEFAULT 'unknown',
    last_seen_at DOUBLE PRECISION NOT NULL, last_action TEXT NOT NULL DEFAULT ''
);
