
CREATE INDEX IF NOT EXISTS vjobs_queued_claim
    ON verification_jobs(backend,priority DESC,created_at,seq)
    WHERE status='QUEUED';
CREATE INDEX IF NOT EXISTS vjobs_queued_expires
    ON verification_jobs(expires_at)
    WHERE status='QUEUED' AND expires_at IS NOT NULL;
CREATE INDEX IF NOT EXISTS certificate_jobs_queued_claim
    ON certificate_jobs(baseline_id,created_at,task_id)
    WHERE status='QUEUED';
CREATE INDEX IF NOT EXISTS certificate_jobs_claimed_lease
    ON certificate_jobs(lease_expires_at)
    WHERE status='CLAIMED';
CREATE INDEX IF NOT EXISTS module_build_jobs_queued_claim
    ON module_build_jobs(backend,created_at,seq)
    WHERE status='QUEUED';
CREATE INDEX IF NOT EXISTS module_build_jobs_claimed_lease
    ON module_build_jobs(lease_expires_at)
    WHERE status='CLAIMED';
