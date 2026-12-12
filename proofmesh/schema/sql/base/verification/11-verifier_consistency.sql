CREATE TABLE IF NOT EXISTS verifier_consistency (
    worker_id TEXT PRIMARY KEY, member_id TEXT NOT NULL,
    total_sampled INTEGER NOT NULL DEFAULT 0, confirmed_divergences INTEGER NOT NULL DEFAULT 0,
    env_faults TEXT NOT NULL DEFAULT '[]', attempts TEXT NOT NULL DEFAULT '[]',
    tripped_at DOUBLE PRECISION, cooldown_until DOUBLE PRECISION,
    probe_pending INTEGER NOT NULL DEFAULT 0, reason TEXT
);
