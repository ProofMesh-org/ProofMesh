CREATE TABLE IF NOT EXISTS submission_attempts (
    operation TEXT NOT NULL, member_id TEXT NOT NULL, agent_id TEXT NOT NULL,
    node_id TEXT NOT NULL REFERENCES nodes(node_id), lease_epoch INTEGER NOT NULL, submission_id TEXT NOT NULL,
    request_digest TEXT NOT NULL, state TEXT NOT NULL CHECK(state IN ('QUEUED','RUNNING','DONE','FAILED')),
    error TEXT NOT NULL DEFAULT '', created_at DOUBLE PRECISION NOT NULL, updated_at DOUBLE PRECISION NOT NULL,
    draft_reserved INTEGER NOT NULL DEFAULT 0,
    seq BIGSERIAL NOT NULL,
    PRIMARY KEY (operation, member_id, agent_id, node_id, lease_epoch, submission_id)
);
CREATE INDEX IF NOT EXISTS submission_attempts_node
    ON submission_attempts(node_id, agent_id, updated_at DESC);
