
CREATE TABLE IF NOT EXISTS replan_proposals (
    proposal_id TEXT PRIMARY KEY, task_id TEXT NOT NULL REFERENCES tasks(task_id),
    target_node_id TEXT NOT NULL REFERENCES nodes(node_id), proposer_member TEXT NOT NULL,
    proposer_model_id TEXT NOT NULL DEFAULT 'unknown', proposer_model_family TEXT NOT NULL DEFAULT 'unknown',
    proposer_harness TEXT NOT NULL DEFAULT 'unknown', proposer_tier TEXT NOT NULL DEFAULT 'U',
    status TEXT NOT NULL DEFAULT 'PENDING' CHECK(status IN ('PENDING', 'APPROVED', 'REJECTED', 'SUPERSEDED')),
    keep_children TEXT NOT NULL DEFAULT '[]', shared_child_ids TEXT NOT NULL DEFAULT '[]',
    child_specs TEXT NOT NULL, glue_proof TEXT NOT NULL,
    glue_helpers TEXT NOT NULL DEFAULT '', rationale TEXT NOT NULL, target_version INTEGER NOT NULL,
    reviewed_by TEXT, review_note TEXT NOT NULL DEFAULT '',
    created_at DOUBLE PRECISION NOT NULL, reviewed_at DOUBLE PRECISION,
    seq BIGSERIAL NOT NULL
);
