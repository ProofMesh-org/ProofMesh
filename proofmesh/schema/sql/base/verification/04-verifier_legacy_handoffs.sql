CREATE TABLE IF NOT EXISTS verifier_legacy_handoffs (
    worker_id TEXT PRIMARY KEY REFERENCES verifier_workers(worker_id) ON DELETE CASCADE,
    challenge TEXT NOT NULL
);
