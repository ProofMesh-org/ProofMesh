CREATE TABLE IF NOT EXISTS exploration_settings (
    task_id TEXT PRIMARY KEY REFERENCES tasks(task_id), enabled INTEGER NOT NULL DEFAULT 0,
    max_active INTEGER NOT NULL, draft_limit INTEGER NOT NULL, drafts_used INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS exploration_enabled ON exploration_settings(task_id) WHERE enabled=1;
