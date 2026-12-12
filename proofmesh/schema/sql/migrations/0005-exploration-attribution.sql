
        ALTER TABLE exploration_events ADD COLUMN IF NOT EXISTS model_id TEXT NOT NULL DEFAULT 'unknown';
        ALTER TABLE exploration_events ADD COLUMN IF NOT EXISTS harness TEXT NOT NULL DEFAULT 'unknown';
        CREATE INDEX IF NOT EXISTS exploration_claim_attribution
            ON exploration_events(work_id,epoch) WHERE kind='claimed';
    