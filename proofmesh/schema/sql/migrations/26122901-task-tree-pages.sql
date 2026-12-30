-- The default branch and task-wide search both use the exclusive
-- (seq, node_id) key. Keep lease expiration out of indexes so renewals
-- remain HOT-eligible, as in 0041 and 0043.
CREATE INDEX IF NOT EXISTS nodes_active_branch_page
    ON nodes (task_id, parent_node_id, seq, node_id)
    WHERE status <> 'PRUNED';

CREATE INDEX IF NOT EXISTS nodes_active_task_page
    ON nodes (task_id, seq, node_id)
    WHERE status <> 'PRUNED';

-- Only a replan updates this counter. Avoid rescanning every task node
-- just to validate a search cursor on the next page.
CREATE INDEX IF NOT EXISTS nodes_replanned_task
    ON nodes (task_id, replan_count)
    WHERE replan_count > 0;
