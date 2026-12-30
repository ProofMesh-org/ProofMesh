CREATE TABLE IF NOT EXISTS points_decomposition_evidence (
    parent_node_id TEXT NOT NULL,
    parent_version INTEGER NOT NULL,
    task_id TEXT NOT NULL,
    sibling_statements JSONB NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (parent_node_id, parent_version)
);

ALTER TABLE points_claim_outbox
    ADD COLUMN IF NOT EXISTS evidence_parent_node_id TEXT,
    ADD COLUMN IF NOT EXISTS evidence_parent_version INTEGER;

INSERT INTO points_decomposition_evidence(
    parent_node_id, parent_version, task_id, sibling_statements
)
SELECT o.node_id, o.node_version, n.task_id,
       jsonb_agg(c.statement ORDER BY c.seq)
FROM points_claim_outbox o
JOIN nodes n ON n.node_id = o.node_id
JOIN nodes c ON c.parent_node_id = o.node_id
            AND c.task_id = n.task_id
            AND c.status <> 'PRUNED'
WHERE o.claim_type = 'DECOMP_ACCEPTED'
GROUP BY o.node_id, o.node_version, n.task_id
ON CONFLICT (parent_node_id, parent_version) DO NOTHING;

UPDATE points_claim_outbox
SET evidence_parent_node_id = node_id,
    evidence_parent_version = node_version
WHERE claim_type = 'DECOMP_ACCEPTED'
  AND evidence_parent_node_id IS NULL;

CREATE INDEX IF NOT EXISTS points_claim_outbox_evidence_parent
    ON points_claim_outbox(evidence_parent_node_id, evidence_parent_version)
    WHERE claim_type = 'DECOMP_ACCEPTED';
