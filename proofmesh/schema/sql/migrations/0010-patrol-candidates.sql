-- #642: result patrol candidates. One row per (task_id, node_id) candidate
-- (node_id '' = whole-task frozen proposition). Re-running the patrol updates
-- last_seen_at / seen_count instead of duplicating rows, and status_history
-- keeps the upgrade trail (issue #642 items 3 and 5). Review conclusions land
-- in review_state / review_note; the patrol never records member identity.
CREATE TABLE IF NOT EXISTS patrol_candidates (
    task_id TEXT NOT NULL,
    node_id TEXT NOT NULL DEFAULT '',
    status_class TEXT NOT NULL CHECK (status_class IN
        ('goldbach_proved','merged','preflight_passed','closed_subtree')),
    statement TEXT NOT NULL,
    merged_source TEXT,
    merge_version INTEGER,
    depends_on TEXT NOT NULL DEFAULT '[]',
    first_seen_at DOUBLE PRECISION NOT NULL,
    last_seen_at DOUBLE PRECISION NOT NULL,
    seen_count INTEGER NOT NULL DEFAULT 1 CHECK (seen_count > 0),
    status_history TEXT NOT NULL DEFAULT '[]',
    review_state TEXT NOT NULL DEFAULT 'pending' CHECK (review_state IN
        ('pending','reviewed','literature_covered','needs_recheck','hold_publication')),
    review_note TEXT NOT NULL DEFAULT '',
    reviewed_at DOUBLE PRECISION,
    PRIMARY KEY (task_id, node_id)
);
