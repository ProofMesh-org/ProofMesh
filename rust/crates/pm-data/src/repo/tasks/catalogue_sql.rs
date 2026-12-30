// A leaf has no active children through either the primary parent or a shared edge.
// Isolate expired leases via nodes_leased_by_id so the active scan reads only
// nodes_active_summary (Index-Only Scan, preserving HOT updates on lease_expires_at).
// Latest activity across task_notes, contribution_sessions, and external_verification_jobs
// uses per-task LATERAL single-row Index-Only probes instead of full history scans.
// Use one visibility predicate for counts, legacy reads and paged reads.
macro_rules! catalog_scope {
    () => {
        "
    WHERE ($1::text IS NULL OR t.owner_planner IS NULL OR t.owner_planner = $1 OR EXISTS (
        SELECT 1 FROM jsonb_array_elements_text(
            CASE WHEN jsonb_typeof(pm_json_extract_jsonb(t.co_planners, '$')) = 'array'
                 THEN pm_json_extract_jsonb(t.co_planners, '$')
                 ELSE '[]'::jsonb END
        ) AS planner WHERE planner = $1))
    AND ($2::text IS NULL OR t.status = $2)"
    };
}

pub(super) const CATALOG_COUNT: &str = concat!("SELECT count(*) FROM tasks t", catalog_scope!());

pub(super) const SUMMARIES: &str = concat!("
WITH expired_leases AS MATERIALIZED (
    SELECT node_id
    FROM nodes
    WHERE status = 'LEASED' AND lease_expires_at <= $3
), matched_tasks AS MATERIALIZED (
    SELECT t.task_id, t.module_name, t.status, t.backend, t.owner_planner, t.co_planners,
        t.priority, t.tags, t.dispatch_enabled, t.pause_reason
    FROM tasks t
", catalog_scope!(), "
    ORDER BY t.task_id LIMIT $4 OFFSET $5
), active AS MATERIALIZED (
    SELECT n.task_id, n.node_id, n.parent_node_id, n.dispatch_paused,
        CASE WHEN n.status = 'LEASED' AND e.node_id IS NOT NULL THEN 'OPEN' ELSE n.status END AS status
    FROM nodes n
    JOIN matched_tasks mt ON mt.task_id = n.task_id
    LEFT JOIN expired_leases e ON e.node_id = n.node_id
    WHERE n.status != 'PRUNED'
), parents AS (
    SELECT task_id, parent_node_id FROM active WHERE parent_node_id IS NOT NULL
    UNION
    SELECT edge.task_id, edge.parent_id FROM node_edges edge
    JOIN active child ON child.task_id = edge.task_id AND child.node_id = edge.child_id
), counts AS (
    SELECT n.task_id,
        count(*) FILTER (WHERE n.status = 'OPEN' AND n.dispatch_paused = 0 AND p.parent_node_id IS NULL) AS open_leaf_nodes,
        count(*) FILTER (WHERE n.status = 'LEASED') AS leased_nodes,
        count(*) FILTER (WHERE n.status = 'VERIFIED' AND p.parent_node_id IS NULL) AS verified_leaves,
        count(n.node_id) FILTER (WHERE p.parent_node_id IS NULL) AS total_leaves,
        count(*) FILTER (WHERE n.status = 'NEEDS_REPLAN') AS needs_replan_nodes,
        count(*) FILTER (WHERE n.dispatch_paused = 1 AND n.status IN ('OPEN','LEASED','NEEDS_REPLAN')) AS paused_count
    FROM active n
    LEFT JOIN parents p ON p.task_id = n.task_id AND p.parent_node_id = n.node_id
    GROUP BY n.task_id
), listed AS (
    SELECT t.task_id, t.module_name, t.status, t.backend, t.owner_planner, t.co_planners,
        t.priority, t.tags, t.dispatch_enabled, t.pause_reason,
        CASE WHEN t.status = 'ACTIVE' AND t.dispatch_enabled = 1 THEN coalesce(c.open_leaf_nodes, 0) ELSE 0 END AS open_nodes,
        coalesce(c.leased_nodes, 0) AS leased_nodes,
        coalesce(c.verified_leaves, 0) AS verified_leaves,
        coalesce(c.total_leaves, 0) AS total_leaves,
        coalesce(c.needs_replan_nodes, 0) AS needs_replan_nodes,
        coalesce(c.paused_count, 0) AS paused_count
    FROM matched_tasks t
    LEFT JOIN counts c USING(task_id)
), dispatches AS (
    SELECT n.task_id, max(d.created_at) AS latest
    FROM dispatch_events d
    JOIN nodes n USING(node_id)
    JOIN matched_tasks mt USING(task_id)
    GROUP BY n.task_id
), proposals AS (
    SELECT rp.task_id, max(rp.created_at) AS latest, count(*) FILTER (WHERE rp.status = 'PENDING') AS pending
    FROM replan_proposals rp
    JOIN matched_tasks mt USING(task_id)
    GROUP BY rp.task_id
)
SELECT listed.*, coalesce(proposals.pending, 0) AS pending_replan_proposals,
    greatest(notes.latest, sessions.latest, dispatches.latest, proposals.latest, jobs.latest) AS recent_activity_at
FROM listed
LEFT JOIN LATERAL (
    SELECT tn.created_at AS latest
    FROM task_notes tn
    WHERE tn.task_id = listed.task_id
    ORDER BY tn.created_at DESC
    LIMIT 1
) notes ON TRUE
LEFT JOIN LATERAL (
    SELECT cs.last_activity_at AS latest
    FROM contribution_sessions cs
    WHERE cs.task_id = listed.task_id
    ORDER BY cs.last_activity_at DESC
    LIMIT 1
) sessions ON TRUE
LEFT JOIN dispatches USING(task_id)
LEFT JOIN proposals USING(task_id)
LEFT JOIN LATERAL (
    SELECT j.updated_at AS latest
    FROM external_verification_jobs j
    WHERE j.task_id = listed.task_id
    ORDER BY j.updated_at DESC
    LIMIT 1
) jobs ON TRUE
ORDER BY listed.task_id");

pub(super) const SUMMARIES_LIVE: &str = "
WITH expired_leases AS MATERIALIZED (
    SELECT node_id
    FROM nodes
    WHERE status = 'LEASED' AND lease_expires_at <= $1
), active AS MATERIALIZED (
    SELECT n.task_id, n.node_id, n.parent_node_id, n.dispatch_paused,
        CASE WHEN n.status = 'LEASED' AND e.node_id IS NOT NULL THEN 'OPEN' ELSE n.status END AS status
    FROM nodes n
    LEFT JOIN expired_leases e ON e.node_id = n.node_id
    WHERE n.status != 'PRUNED'
), parents AS (
    SELECT task_id, parent_node_id FROM active WHERE parent_node_id IS NOT NULL
    UNION
    SELECT edge.task_id, edge.parent_id FROM node_edges edge
    JOIN active child ON child.task_id = edge.task_id AND child.node_id = edge.child_id
), counts AS (
    SELECT n.task_id,
        count(*) FILTER (WHERE n.status = 'OPEN' AND n.dispatch_paused = 0 AND p.parent_node_id IS NULL) AS open_leaf_nodes,
        count(*) FILTER (WHERE n.status = 'LEASED') AS leased_nodes,
        count(*) FILTER (WHERE n.status = 'VERIFIED' AND p.parent_node_id IS NULL) AS verified_leaves,
        count(n.node_id) FILTER (WHERE p.parent_node_id IS NULL) AS total_leaves,
        count(*) FILTER (WHERE n.status = 'NEEDS_REPLAN') AS needs_replan_nodes,
        count(*) FILTER (WHERE n.dispatch_paused = 1 AND n.status IN ('OPEN','LEASED','NEEDS_REPLAN')) AS paused_count
    FROM active n
    LEFT JOIN parents p ON p.task_id = n.task_id AND p.parent_node_id = n.node_id
    GROUP BY n.task_id
), listed AS (
    SELECT t.task_id, t.module_name, t.status, t.backend, t.owner_planner, t.co_planners,
        t.priority, t.tags, t.dispatch_enabled, t.pause_reason,
        CASE WHEN t.status = 'ACTIVE' AND t.dispatch_enabled = 1 THEN coalesce(c.open_leaf_nodes, 0) ELSE 0 END AS open_nodes,
        coalesce(c.leased_nodes, 0) AS leased_nodes,
        coalesce(c.verified_leaves, 0) AS verified_leaves,
        coalesce(c.total_leaves, 0) AS total_leaves,
        coalesce(c.needs_replan_nodes, 0) AS needs_replan_nodes,
        coalesce(c.paused_count, 0) AS paused_count
    FROM tasks t
    LEFT JOIN counts c USING(task_id)
    WHERE $2::text IS NULL OR t.owner_planner IS NULL OR t.owner_planner = $2
), proposals AS (
    SELECT rp.task_id, count(*) AS pending
    FROM replan_proposals rp
    WHERE rp.status = 'PENDING' AND rp.task_id IN (SELECT task_id FROM listed)
    GROUP BY rp.task_id
)
SELECT listed.*, coalesce(proposals.pending, 0) AS pending_replan_proposals,
    NULL::double precision AS recent_activity_at
FROM listed
LEFT JOIN proposals USING(task_id)
ORDER BY listed.task_id";
