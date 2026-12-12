CREATE TABLE IF NOT EXISTS exploration_grants (
    credential TEXT PRIMARY KEY, work_id BIGINT NOT NULL REFERENCES explorations(work_id),
    epoch INTEGER NOT NULL, operator TEXT NOT NULL, parent_credential TEXT NOT NULL,
    handoff_until DOUBLE PRECISION NOT NULL, UNIQUE(work_id,epoch)
);
CREATE INDEX IF NOT EXISTS exploration_parent_credential ON exploration_grants(parent_credential);
