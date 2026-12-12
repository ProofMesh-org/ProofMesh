CREATE TABLE IF NOT EXISTS verifier_workers (
    worker_id TEXT PRIMARY KEY, trusted INTEGER NOT NULL DEFAULT 0, member_id TEXT,
    backend TEXT NOT NULL, worker_version TEXT NOT NULL DEFAULT 'unknown',
    max_concurrency INTEGER NOT NULL DEFAULT 1, active_jobs INTEGER NOT NULL DEFAULT 0,
    capabilities TEXT NOT NULL DEFAULT '{}', last_heartbeat_at DOUBLE PRECISION NOT NULL,
    memory_tier TEXT NOT NULL DEFAULT '8g' CHECK(memory_tier IN ('8g','16g','32g')),
    available_memory_bytes BIGINT,
    hardware JSONB, hardware_at DOUBLE PRECISION,
    jobs_completed INTEGER NOT NULL DEFAULT 0, jobs_failed INTEGER NOT NULL DEFAULT 0,
    jobs_failed_env INTEGER NOT NULL DEFAULT 0, jobs_failed_resource INTEGER NOT NULL DEFAULT 0,
    jobs_failed_transport INTEGER NOT NULL DEFAULT 0,
    total_compile_ms BIGINT NOT NULL DEFAULT 0,
    expired_leases INTEGER NOT NULL DEFAULT 0, last_expiry_at DOUBLE PRECISION,
    cooldown_until DOUBLE PRECISION,
    cooldown_reason TEXT, cooldown_note TEXT, cooldown_level INTEGER NOT NULL DEFAULT 0,
    env_streak INTEGER NOT NULL DEFAULT 0, health_reset_at DOUBLE PRECISION,
    selfcheck_interval DOUBLE PRECISION, selfcheck_id TEXT,
    selfcheck_at DOUBLE PRECISION, selfcheck_due_at DOUBLE PRECISION,
    selfcheck_ok INTEGER, selfcheck_result TEXT, selfcheck_state TEXT, selfcheck_challenge TEXT,
    manual_cooldown_until DOUBLE PRECISION
);
CREATE INDEX IF NOT EXISTS verifier_workers_member ON verifier_workers(member_id);
