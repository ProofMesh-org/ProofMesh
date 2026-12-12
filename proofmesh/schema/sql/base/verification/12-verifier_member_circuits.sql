CREATE TABLE IF NOT EXISTS verifier_member_circuits (
    member_id TEXT PRIMARY KEY, confirmed_divergences INTEGER NOT NULL DEFAULT 0,
    attempts TEXT NOT NULL DEFAULT '[]', env_faults TEXT NOT NULL DEFAULT '[]',
    tripped_at DOUBLE PRECISION, cooldown_until DOUBLE PRECISION,
    probe_pending INTEGER NOT NULL DEFAULT 0, reason TEXT,
    challenge_id TEXT, challenge_hash TEXT, challenge_expires_at DOUBLE PRECISION, challenge_probe TEXT
);
