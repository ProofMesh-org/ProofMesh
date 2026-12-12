CREATE TABLE IF NOT EXISTS nodes (
    node_id TEXT PRIMARY KEY, task_id TEXT NOT NULL REFERENCES tasks(task_id),
    parent_node_id TEXT REFERENCES nodes(node_id),
    statement TEXT NOT NULL, imports TEXT NOT NULL, version INTEGER NOT NULL DEFAULT 1,
    replan_count INTEGER NOT NULL DEFAULT 0,
    dispatch_paused INTEGER NOT NULL DEFAULT 0 CHECK(dispatch_paused IN (0,1)),
    pause_reason TEXT NOT NULL DEFAULT '', pause_category TEXT NOT NULL DEFAULT '',
    dispatch_pause_origin TEXT NOT NULL DEFAULT '',
    status TEXT NOT NULL DEFAULT 'OPEN' CHECK(status IN
        ('OPEN','LEASED','DECOMPOSED','VERIFIED','NEEDS_REPLAN','PRUNED')),
    difficulty TEXT NOT NULL DEFAULT 'normal' CHECK(difficulty IN ('hard','normal','chore')),
    min_tier TEXT CHECK(min_tier IN ('S','A','B','C')),
    preferred_tier TEXT CHECK(preferred_tier IN ('S','A','B','C')),
    claimed_by TEXT, model_family TEXT, harness TEXT,
    lease_expires_at DOUBLE PRECISION, initial_activity_deadline_at DOUBLE PRECISION,
    lease_epoch INTEGER NOT NULL DEFAULT 0, verified_body TEXT, glue_proof TEXT,
    draft_checkpoint TEXT, contributor TEXT, first_false_family TEXT, first_false_version INTEGER,
    verified_helpers TEXT NOT NULL DEFAULT '', glue_helpers TEXT NOT NULL DEFAULT '',
    model_id TEXT NOT NULL DEFAULT 'unknown', harness_version TEXT NOT NULL DEFAULT 'unknown',
    session_deadline_at DOUBLE PRECISION, max_verify_attempts INTEGER,
    verify_attempts_used INTEGER NOT NULL DEFAULT 0,
    token_budget BIGINT, planner_guidance TEXT NOT NULL DEFAULT '', depends_on TEXT NOT NULL DEFAULT '[]',
    hypothesis_changes TEXT,
    seq BIGSERIAL NOT NULL
);
CREATE INDEX IF NOT EXISTS task_nodes ON nodes(task_id, parent_node_id);
