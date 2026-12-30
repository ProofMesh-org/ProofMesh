// Dispatch queue projection (#416 E): ACTIVE, dispatch-enabled tasks for one backend.
pub(super) const DISPATCH_TASKS: &str = "
SELECT t.task_id, t.module_name, t.owner_planner, t.priority, t.tags
FROM tasks t
WHERE t.status = 'ACTIVE' AND t.dispatch_enabled = 1 AND t.backend = $1
  AND ($2::text[] IS NULL OR t.task_id = ANY($2::text[]))
ORDER BY t.task_id";

// Queue-preview node rows: an expired, unreclaimed lease reads as OPEN
// (retired READ_NODE_STATUS), and has_assembly_body mirrors the retired
// ASSEMBLY_BODY CASE (verified body / glue proof presence).
// Uses octet_length to test non-empty proofs without decompressing TOASTed bodies,
// and joins pre-aggregated shared_children once instead of a correlated subquery.
pub(super) const DISPATCH_NODES: &str = "
WITH shared_children AS (
    SELECT e.task_id, e.parent_id, array_agg(e.child_id ORDER BY e.seq) AS children
    FROM node_edges e
    JOIN nodes c ON c.task_id = e.task_id AND c.node_id = e.child_id
    WHERE e.task_id = ANY($2::text[]) AND c.status != 'PRUNED'
    GROUP BY e.task_id, e.parent_id
)
SELECT n.task_id, n.seq, n.node_id, n.parent_node_id,
    CASE WHEN n.status = 'LEASED' AND n.lease_expires_at <= $1 THEN 'OPEN'
         WHEN n.status = 'OPEN' AND n.session_deadline_at <= $1 THEN 'EXPIRED'
         ELSE n.status END AS status,
    n.imports, n.lease_expires_at, n.depends_on,
    CASE n.status WHEN 'VERIFIED' THEN CASE WHEN octet_length(n.verified_body) > 0 THEN 1 ELSE 0 END
         WHEN 'DECOMPOSED' THEN CASE WHEN octet_length(n.glue_proof) > 0 THEN 1 ELSE 0 END
         ELSE 0 END AS has_assembly_body,
    n.first_false_family, n.first_false_version, n.difficulty, n.min_tier, n.preferred_tier,
    n.version, n.dispatch_paused, n.draft_checkpoint IS NOT NULL AS has_checkpoint,
    coalesce(sc.children, '{}'::text[]) AS shared_children
FROM nodes n
LEFT JOIN shared_children sc ON sc.task_id = n.task_id AND sc.parent_id = n.node_id
WHERE n.task_id = ANY($2::text[]) AND n.status != 'PRUNED'
ORDER BY n.task_id, n.seq";

// All non-pruned rows contribute to load, parents, dependency imports or
// unblock counts. Only an effective OPEN, unpaused node needs a leaf test.
// Join precomputed shared_parents once instead of probing node_edges per row.
pub(super) const CLAIM_NODES: &str = "
WITH shared_parents AS (
    SELECT DISTINCT e.task_id, e.parent_id
    FROM node_edges e
    JOIN nodes c ON c.task_id = e.task_id AND c.node_id = e.child_id
    WHERE e.task_id = ANY($2::text[]) AND c.status != 'PRUNED'
)
SELECT ranked.*,
    CASE WHEN ranked.status = 'OPEN' AND ranked.dispatch_paused = 0
        THEN (sp.parent_id IS NOT NULL)
        ELSE false END AS has_unlisted_shared_children
FROM (
    SELECT n.task_id, n.seq, n.node_id, n.parent_node_id,
        CASE WHEN n.status = 'LEASED' AND n.lease_expires_at <= $1 THEN 'OPEN'
             WHEN n.status = 'OPEN' AND n.session_deadline_at <= $1 THEN 'EXPIRED'
             ELSE n.status END AS status,
        n.imports, n.depends_on,
        n.first_false_family, n.first_false_version, n.difficulty, n.min_tier, n.preferred_tier,
        n.version, n.dispatch_paused, n.draft_checkpoint IS NOT NULL AS has_checkpoint
    FROM nodes n
    WHERE n.task_id = ANY($2::text[]) AND n.status != 'PRUNED'
) ranked
LEFT JOIN shared_parents sp ON sp.task_id = ranked.task_id AND sp.parent_id = ranked.node_id
ORDER BY ranked.task_id, ranked.seq";

// Retired `failed` map: counterexample families recorded against the node's
// current version, without a counterexample receipt (count_counterexample IS
// NULL), on open nodes only.
pub(super) const CACHE_FAMILIES: &str = "
SELECT n.task_id, n.node_id, c.model_family
FROM negative_cache c JOIN nodes n ON n.node_id = c.node_id AND n.version = c.version
WHERE n.task_id = ANY($1::text[]) AND n.status = 'OPEN' AND c.count_counterexample IS NULL";

// Retired `_higher_tier_skeleton_holes`: one receipt per (node, lease epoch)
// — the submit_skeleton receipt of the earliest decomposing session — with
// the hole list and author tier read out of the receipt JSON.
pub(in crate::repo) const SKELETON_HOLES: &str = "
SELECT s.task_id,
       coalesce(
           CASE WHEN jsonb_typeof(pm_json_extract_jsonb(r.result_json, '$.holes')) = 'array'
                THEN pm_json_extract_jsonb(r.result_json, '$.holes') END,
           CASE WHEN jsonb_typeof(pm_json_extract_jsonb(r.result_json, '$.children')) = 'array'
                THEN pm_json_extract_jsonb(r.result_json, '$.children') END,
           '[]'::jsonb
       ) AS holes,
       pm_json_text(r.result_json, '$.author_tier') AS author_tier,
       s.model_id, s.member_key
FROM contribution_sessions s
JOIN submission_receipts r
  ON r.operation = 'submit_skeleton' AND r.member_id = s.member_key
 AND r.agent_id = s.agent_id AND r.node_id = s.node_id
 AND r.lease_epoch = s.lease_epoch
WHERE s.task_id = ANY($1::text[]) AND s.outcome = 'DECOMPOSED' AND s.session_id = (
    SELECT min(original.session_id) FROM contribution_sessions original
    WHERE original.node_id = s.node_id AND original.lease_epoch = s.lease_epoch)";
