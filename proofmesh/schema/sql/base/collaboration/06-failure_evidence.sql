CREATE TABLE IF NOT EXISTS failure_evidence (
    run_id BIGINT NOT NULL, node_id TEXT NOT NULL, lease_epoch INTEGER NOT NULL,
    failure_id BIGINT, member_key TEXT NOT NULL, aggregate_id BIGINT, created_at DOUBLE PRECISION NOT NULL,
    PRIMARY KEY(run_id,node_id,lease_epoch)
);
