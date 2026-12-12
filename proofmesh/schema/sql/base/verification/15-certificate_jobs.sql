CREATE TABLE IF NOT EXISTS certificate_jobs (
    task_id TEXT PRIMARY KEY REFERENCES tasks(task_id) ON DELETE CASCADE,
    merge_version INTEGER NOT NULL, source_sha256 TEXT NOT NULL, baseline_id TEXT NOT NULL,
    baseline_json TEXT NOT NULL,
    status TEXT NOT NULL DEFAULT 'QUEUED' CHECK(status IN ('QUEUED','CLAIMED','FAILED','READY')),
    created_at DOUBLE PRECISION NOT NULL, worker_id TEXT, worker_admission TEXT,
    lease_epoch INTEGER NOT NULL DEFAULT 0,
    attempts INTEGER NOT NULL DEFAULT 0, lease_expires_at DOUBLE PRECISION, diagnostic TEXT,
    overlay_modules TEXT NOT NULL DEFAULT '[]', required_imports TEXT NOT NULL DEFAULT '[]',
    overlay_profile TEXT, required_profile TEXT, required_modules TEXT NOT NULL DEFAULT '[]',
    artifact BYTEA, artifact_sha256 TEXT, dependency_json TEXT, image TEXT
);
CREATE INDEX IF NOT EXISTS certificate_queue ON certificate_jobs(status,baseline_id,created_at);
CREATE INDEX IF NOT EXISTS certificate_jobs_queued_claim
    ON certificate_jobs(baseline_id,created_at,task_id)
    WHERE status='QUEUED';
CREATE INDEX IF NOT EXISTS certificate_jobs_claimed_lease
    ON certificate_jobs(lease_expires_at)
    WHERE status='CLAIMED';
