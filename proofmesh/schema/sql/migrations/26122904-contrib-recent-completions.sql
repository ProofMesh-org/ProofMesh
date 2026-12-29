-- 26122904 - Global top ten for the cluster snapshot, independent of task and last activity.
CREATE INDEX IF NOT EXISTS contrib_recent_completions
    ON contribution_sessions (ended_at DESC, session_id DESC)
    WHERE outcome IN ('VERIFIED','DECOMPOSED') AND ended_at IS NOT NULL;
