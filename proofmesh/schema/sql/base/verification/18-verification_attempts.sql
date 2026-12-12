CREATE TABLE IF NOT EXISTS verification_attempts (
    job_id TEXT NOT NULL REFERENCES verification_jobs(job_id) ON DELETE CASCADE,
    epoch INTEGER NOT NULL, worker_id TEXT NOT NULL, member_id TEXT,
    wait_seconds DOUBLE PRECISION NOT NULL, retry INTEGER NOT NULL,
    expired INTEGER NOT NULL DEFAULT 0, finished_at DOUBLE PRECISION, completion_digest TEXT,
    execution_class TEXT, retryable INTEGER, counts_toward_job_outcome INTEGER, env_result_json TEXT,
    environment_pin TEXT, duration_seconds DOUBLE PRECISION,
    PRIMARY KEY(job_id, epoch)
);
CREATE INDEX IF NOT EXISTS verification_attempt_worker_completion
    ON verification_attempts(worker_id,finished_at) WHERE completion_digest IS NOT NULL;
CREATE INDEX IF NOT EXISTS verification_attempt_member_completion
    ON verification_attempts(member_id,finished_at) WHERE completion_digest IS NOT NULL AND member_id IS NOT NULL;
