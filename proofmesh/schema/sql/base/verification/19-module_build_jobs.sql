CREATE TABLE IF NOT EXISTS module_build_jobs (
    build_key TEXT PRIMARY KEY, module TEXT NOT NULL, backend TEXT NOT NULL,
    status TEXT NOT NULL DEFAULT 'QUEUED' CHECK(status IN ('QUEUED','CLAIMED','DONE','FAILED')),
    assigned_worker TEXT, baseline_id TEXT, image TEXT, inventory_field TEXT,
    worker_id TEXT, lease_epoch INTEGER NOT NULL DEFAULT 0, lease_expires_at DOUBLE PRECISION,
    attempts INTEGER NOT NULL DEFAULT 0, created_at DOUBLE PRECISION NOT NULL,
    updated_at DOUBLE PRECISION NOT NULL, diagnostic TEXT NOT NULL DEFAULT '',
    seq BIGSERIAL NOT NULL
);
CREATE INDEX IF NOT EXISTS module_build_queue ON module_build_jobs(status,backend,created_at);
CREATE INDEX IF NOT EXISTS module_build_jobs_queued_claim
    ON module_build_jobs(backend,created_at,seq)
    WHERE status='QUEUED';
CREATE INDEX IF NOT EXISTS module_build_jobs_claimed_lease
    ON module_build_jobs(lease_expires_at)
    WHERE status='CLAIMED';
