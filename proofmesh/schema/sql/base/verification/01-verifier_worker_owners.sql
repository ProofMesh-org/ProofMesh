CREATE TABLE IF NOT EXISTS verifier_worker_owners (
    worker_id TEXT PRIMARY KEY, member_id TEXT, first_seen_at DOUBLE PRECISION
);
