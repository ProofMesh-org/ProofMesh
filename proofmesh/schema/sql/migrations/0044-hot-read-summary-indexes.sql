-- Covering partial and history indexes for hot read projections
-- (/api/cluster/live, /api/tasks, /api/dispatch/queue).
-- Omit lease_expires_at from every index on nodes so expiry-only lease
-- renewals stay HOT-eligible (preserving the 0041/0043 invariant).
CREATE INDEX IF NOT EXISTS nodes_active_summary
    ON nodes (task_id, node_id, parent_node_id, status, dispatch_paused)
    WHERE status != 'PRUNED';

CREATE INDEX IF NOT EXISTS nodes_open_by_task
    ON nodes (task_id, node_id, version)
    WHERE status = 'OPEN';

-- Immutable (node_id, task_id) lookup avoids scanning the wide nodes heap when
-- mapping dispatch_events.node_id back to task_id and in node_task lookups.
CREATE INDEX IF NOT EXISTS nodes_id_task
    ON nodes (node_id) INCLUDE (task_id);

-- Latest-activity covering indexes for per-task LATERAL lookups in SUMMARIES.
CREATE INDEX IF NOT EXISTS task_notes_task_created
    ON task_notes (task_id, created_at DESC);

CREATE INDEX IF NOT EXISTS contrib_task_activity
    ON contribution_sessions (task_id, last_activity_at DESC);

CREATE INDEX IF NOT EXISTS dispatch_events_node_created
    ON dispatch_events (node_id, created_at DESC);

CREATE INDEX IF NOT EXISTS ext_verif_jobs_task_updated
    ON external_verification_jobs (task_id, updated_at DESC);
