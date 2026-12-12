CREATE TABLE IF NOT EXISTS public_verification_jobs (
    job_id TEXT PRIMARY KEY,
    operation TEXT NOT NULL,
    member_id TEXT NOT NULL,
    authenticated_member TEXT,
    instance_session TEXT,
    agent_id TEXT NOT NULL,
    node_id TEXT NOT NULL,
    node_version INTEGER NOT NULL,
    lease_epoch INTEGER NOT NULL,
    submission_id TEXT NOT NULL,
    request_digest TEXT NOT NULL,
    request_json TEXT,
    explicit_submission INTEGER NOT NULL,
    status TEXT NOT NULL DEFAULT 'QUEUED' CHECK(status IN ('QUEUED','RUNNING','DONE','FAILED')),
    runner TEXT,
    runner_expires_at DOUBLE PRECISION,
    result_json TEXT,
    exception_type TEXT,
    preflight_version INTEGER,
    seq BIGSERIAL NOT NULL,
    UNIQUE(operation, member_id, agent_id, node_id, lease_epoch, submission_id)
);
CREATE INDEX IF NOT EXISTS public_verification_jobs_pending
    ON public_verification_jobs(status, runner_expires_at);

