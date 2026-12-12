CREATE TABLE IF NOT EXISTS submission_receipts (
    operation TEXT NOT NULL, member_id TEXT NOT NULL, agent_id TEXT NOT NULL,
    node_id TEXT NOT NULL REFERENCES nodes(node_id), lease_epoch INTEGER NOT NULL, submission_id TEXT NOT NULL,
    request_digest TEXT NOT NULL, result_json TEXT NOT NULL,
    kept_node_id TEXT REFERENCES nodes(node_id), kept_epoch INTEGER,
    seq BIGSERIAL NOT NULL,
    PRIMARY KEY (operation, member_id, agent_id, node_id, lease_epoch, submission_id)
);
