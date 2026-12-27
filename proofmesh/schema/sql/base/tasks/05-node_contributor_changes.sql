-- Keep attribution history even if the underlying task is later removed.
CREATE TABLE IF NOT EXISTS node_contributor_changes (
    id BIGSERIAL PRIMARY KEY,
    node_id TEXT NOT NULL,
    task_id TEXT NOT NULL,
    actor TEXT NOT NULL,
    old_contributor TEXT,
    new_contributor TEXT NOT NULL,
    reason TEXT NOT NULL,
    at DOUBLE PRECISION NOT NULL DEFAULT EXTRACT(EPOCH FROM clock_timestamp()),
    CHECK (old_contributor IS DISTINCT FROM new_contributor)
);
CREATE INDEX IF NOT EXISTS node_contributor_changes_recent
    ON node_contributor_changes (node_id, id DESC);
