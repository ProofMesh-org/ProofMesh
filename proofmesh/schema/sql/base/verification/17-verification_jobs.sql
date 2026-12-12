CREATE TABLE IF NOT EXISTS verification_jobs (
    job_id TEXT PRIMARY KEY, kind TEXT NOT NULL CHECK(kind IN ('L1','L2','AXIOMS')), backend TEXT NOT NULL,
    status TEXT NOT NULL DEFAULT 'QUEUED' CHECK(status IN ('QUEUED','CLAIMED','DONE','FAILED','EXPIRED')),
    job_class TEXT NOT NULL DEFAULT 'SHORT' CHECK(job_class IN ('SHORT','LONG')),
    memory_tier TEXT NOT NULL DEFAULT '8g' CHECK(memory_tier IN ('8g','16g','32g')),
    source TEXT NOT NULL, expected_signature TEXT, allow_sorry INTEGER NOT NULL DEFAULT 0, target_module TEXT,
    allowed_imports TEXT NOT NULL DEFAULT '[]', required_imports TEXT NOT NULL DEFAULT '[]',
    requires_mathlib INTEGER NOT NULL DEFAULT 0,
    required_profile TEXT NOT NULL DEFAULT 'basic', required_modules TEXT NOT NULL DEFAULT '[]',
    overlay_modules TEXT NOT NULL DEFAULT '[]', overlay_profile TEXT,
    audit_target TEXT, worker_id TEXT, worker_member_id TEXT,
    lease_epoch INTEGER NOT NULL DEFAULT 0, lease_expires_at DOUBLE PRECISION,
    attempts INTEGER NOT NULL DEFAULT 0, max_attempts INTEGER NOT NULL DEFAULT 3,
    priority INTEGER NOT NULL DEFAULT 0, blocked_on TEXT NOT NULL DEFAULT '[]',
    required_replicas INTEGER NOT NULL DEFAULT 1,
    replicas TEXT NOT NULL DEFAULT '[]', replica_members TEXT NOT NULL DEFAULT '[]',
    first_claimed_at DOUBLE PRECISION, quorum_conflict INTEGER NOT NULL DEFAULT 0,
    created_at DOUBLE PRECISION NOT NULL, started_at DOUBLE PRECISION,
    trust_tier TEXT NOT NULL DEFAULT 'AUTHORITATIVE' CHECK(trust_tier IN ('DRAFT','AUTHORITATIVE')),
    completed_at DOUBLE PRECISION, result_json TEXT, preferred_member_id TEXT,
    affinity_until DOUBLE PRECISION, expires_at DOUBLE PRECISION,
    baseline_id TEXT, worker_admission TEXT, claim_id TEXT, completion_digest TEXT, task_id TEXT,
    execution_class TEXT, attempt_class_history TEXT NOT NULL DEFAULT '[]',
    node_id TEXT, submission_operation TEXT, submission_member_id TEXT, submission_agent_id TEXT,
    submission_lease_epoch INTEGER, submission_id TEXT, submission_request_digest TEXT,
    capacity_request_key TEXT, sample_of_job_id TEXT, sampled_worker_id TEXT, shared_verdict TEXT,
    cache_options TEXT, source_sha256 TEXT, environment_pin TEXT, sampled_member_id TEXT,
    replica_pins TEXT NOT NULL DEFAULT '[]',
    seq BIGSERIAL NOT NULL
);
CREATE INDEX IF NOT EXISTS vjobs_status_backend ON verification_jobs(status,backend,created_at);
CREATE INDEX IF NOT EXISTS vjobs_lease ON verification_jobs(lease_expires_at) WHERE status='CLAIMED';
CREATE INDEX IF NOT EXISTS vjobs_submission
    ON verification_jobs(submission_operation,submission_member_id,submission_agent_id,node_id,
                         submission_lease_epoch,submission_id,submission_request_digest);
CREATE INDEX IF NOT EXISTS vjobs_prover_lease
    ON verification_jobs(node_id,submission_lease_epoch,submission_agent_id)
    WHERE status IN ('QUEUED','CLAIMED') AND submission_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS vjobs_claim
    ON verification_jobs(status,backend,priority DESC,created_at);
CREATE INDEX IF NOT EXISTS vjobs_class
    ON verification_jobs(status,backend,job_class,priority DESC,created_at);
CREATE INDEX IF NOT EXISTS vjobs_claim_id ON verification_jobs(worker_id,claim_id,status);
CREATE INDEX IF NOT EXISTS vjobs_capacity_request ON verification_jobs(capacity_request_key)
    WHERE expires_at IS NULL AND capacity_request_key IS NOT NULL;
CREATE INDEX IF NOT EXISTS vjobs_queued_claim
    ON verification_jobs(backend,priority DESC,created_at,seq)
    WHERE status='QUEUED';
CREATE INDEX IF NOT EXISTS vjobs_queued_expires
    ON verification_jobs(expires_at)
    WHERE status='QUEUED' AND expires_at IS NOT NULL;
