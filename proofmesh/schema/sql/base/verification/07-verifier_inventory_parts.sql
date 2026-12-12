CREATE TABLE IF NOT EXISTS verifier_inventory_parts (
    worker_id TEXT NOT NULL REFERENCES verifier_workers(worker_id) ON DELETE CASCADE,
    batch_id TEXT NOT NULL, part INTEGER NOT NULL, total INTEGER NOT NULL,
    backend TEXT NOT NULL, trusted INTEGER NOT NULL, inventory BYTEA NOT NULL,
    expires_at DOUBLE PRECISION NOT NULL,
    PRIMARY KEY(worker_id,part)
);
CREATE INDEX IF NOT EXISTS verifier_inventory_expiry ON verifier_inventory_parts(expires_at);
