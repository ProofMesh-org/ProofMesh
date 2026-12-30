CREATE TABLE IF NOT EXISTS points_claim_outbox (
    event_id BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    claim_type TEXT NOT NULL CHECK (claim_type IN ('PROOF_SOLVED', 'DECOMP_ACCEPTED')),
    task_id TEXT NOT NULL,
    node_id TEXT NOT NULL,
    node_version INTEGER NOT NULL,
    member_id TEXT NOT NULL,
    difficulty TEXT NOT NULL,
    settled_at DOUBLE PRECISION NOT NULL,
    source_leaf TEXT NOT NULL DEFAULT '',
    extra_evidence JSONB NOT NULL DEFAULT '{}',
    retry_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    attempts INTEGER NOT NULL DEFAULT 0,
    delivered_at TIMESTAMPTZ,
    decision JSONB,
    wire_key_version SMALLINT NOT NULL DEFAULT 2 CHECK (wire_key_version = 2),
    UNIQUE (claim_type, task_id, node_id, node_version, source_leaf)
);
CREATE INDEX IF NOT EXISTS points_claim_outbox_pending
    ON points_claim_outbox (retry_at, event_id) WHERE delivered_at IS NULL;
