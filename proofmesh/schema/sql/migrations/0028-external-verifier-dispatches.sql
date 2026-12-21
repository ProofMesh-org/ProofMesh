-- Migration 0028 (#985): bridge external ProofMesh-Verifier dispatches and
-- verified receipts for MCP proof submissions and v4 project deliveries.
-- Built-in verifier tables retired in migration 0026 remain dropped.
CREATE TABLE IF NOT EXISTS external_verification_jobs (
    job_id TEXT PRIMARY KEY CHECK (job_id ~ '^vj_[0-9a-f]{32}$'),
    operation TEXT NOT NULL CHECK (operation IN ('submit_proof', 'verify_draft')),
    node_id TEXT NOT NULL REFERENCES nodes(node_id) ON DELETE CASCADE,
    task_id TEXT NOT NULL REFERENCES tasks(task_id) ON DELETE CASCADE,
    node_version INTEGER NOT NULL,
    lease_epoch INTEGER NOT NULL,
    agent_id TEXT NOT NULL,
    member_id TEXT NOT NULL,
    authenticated_member TEXT,
    instance_session TEXT,
    submission_id TEXT NOT NULL,
    explicit_submission BOOLEAN NOT NULL DEFAULT FALSE,
    request_digest TEXT NOT NULL,
    payload_json TEXT NOT NULL,
    verifier_target TEXT NOT NULL CHECK (verifier_target IN ('trusted', 'draft')),
    verifier_request_id TEXT NOT NULL,
    verifier_request_json TEXT NOT NULL,
    status TEXT NOT NULL DEFAULT 'QUEUED' CHECK (status IN ('QUEUED', 'DONE')),
    pending BOOLEAN NOT NULL DEFAULT TRUE,
    result_json TEXT,
    created_at DOUBLE PRECISION NOT NULL,
    updated_at DOUBLE PRECISION NOT NULL,
    UNIQUE (operation, member_id, agent_id, node_id, lease_epoch, submission_id)
);

CREATE INDEX IF NOT EXISTS idx_ext_verif_jobs_pending
    ON external_verification_jobs (pending, updated_at)
    WHERE pending = TRUE;

CREATE TABLE IF NOT EXISTS pm_delivery_verifications (
    project_id TEXT NOT NULL,
    delivery_id TEXT NOT NULL,
    work_id TEXT NOT NULL,
    work_version BIGINT NOT NULL CHECK (work_version > 0),
    bench_id TEXT NOT NULL,
    manifest_version TEXT NOT NULL,
    delivery_kind TEXT NOT NULL,
    capability TEXT NOT NULL,
    environment_id TEXT NOT NULL DEFAULT '',
    verifier_request_id TEXT NOT NULL DEFAULT '',
    verifier_request_json TEXT,
    delivery_content_sha256 TEXT NOT NULL CHECK (delivery_content_sha256 ~ '^[0-9a-f]{64}$'),
    verifier_content_sha256 TEXT,
    dispatch_state TEXT NOT NULL DEFAULT 'pending_dispatch'
        CHECK (dispatch_state IN ('pending_dispatch', 'dispatched', 'completed', 'exhausted', 'skipped')),
    verification_status TEXT NOT NULL DEFAULT 'unverified'
        CHECK (verification_status IN ('unverified', 'verified')),
    outcome TEXT,
    receipt_json JSONB,
    created_at TIMESTAMPTZ NOT NULL DEFAULT clock_timestamp(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT clock_timestamp(),
    PRIMARY KEY (project_id, delivery_id),
    FOREIGN KEY (project_id, delivery_id) REFERENCES pm_deliveries(project_id, delivery_id) ON DELETE CASCADE
);

CREATE INDEX IF NOT EXISTS idx_pm_delivery_verif_active
    ON pm_delivery_verifications (dispatch_state, updated_at)
    WHERE dispatch_state IN ('pending_dispatch', 'dispatched');
