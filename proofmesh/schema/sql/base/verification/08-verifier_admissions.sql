CREATE TABLE IF NOT EXISTS verifier_admissions (
    token_hash TEXT PRIMARY KEY, member_id TEXT NOT NULL, worker_id TEXT NOT NULL,
    tier TEXT NOT NULL CHECK(tier IN ('basic','heavy')), baseline_id TEXT NOT NULL,
    expires_at DOUBLE PRECISION NOT NULL
);
