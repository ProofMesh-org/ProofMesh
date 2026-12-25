-- Persist whole-task Lean merge preflight retry/backoff state across replicas and restarts.
CREATE TABLE IF NOT EXISTS task_merge_retries (
    task_id TEXT PRIMARY KEY REFERENCES tasks(task_id) ON DELETE CASCADE,
    generation TEXT NOT NULL,
    attempt BIGINT NOT NULL CHECK (attempt >= 1),
    retry_at DOUBLE PRECISION NOT NULL,
    updated_at DOUBLE PRECISION NOT NULL
);
CREATE INDEX IF NOT EXISTS task_merge_retries_retry_at_idx
    ON task_merge_retries (retry_at);
