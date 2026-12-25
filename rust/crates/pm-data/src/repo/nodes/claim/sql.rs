//! SQL statements for `pm-data::repo::nodes::claim`.

pub(super) const LOCK_NODE_WITH_TASK: &str = "
SELECT n.node_id, n.task_id, n.status, n.dispatch_paused, n.version, n.lease_epoch,
       n.lease_expires_at, n.depends_on, n.min_tier,
       t.status AS task_status, t.dispatch_enabled, t.tags AS task_tags
FROM nodes n
JOIN tasks t USING(task_id)
WHERE n.node_id = $1
FOR UPDATE OF n";

pub(super) const HAS_ACTIVE_CHILD: &str = "
SELECT EXISTS(
    SELECT 1 FROM nodes
    WHERE parent_node_id = $1 AND status <> 'PRUNED'
    UNION ALL
    SELECT 1
    FROM node_edges edge
    JOIN nodes child
      ON child.task_id = edge.task_id AND child.node_id = edge.child_id
    WHERE edge.parent_id = $1 AND child.status <> 'PRUNED'
)";

pub(super) const COUNT_UNSATISFIED_DEPS: &str = "
SELECT COUNT(*)
FROM unnest($1::text[]) AS dep(dep_id)
LEFT JOIN nodes n ON n.node_id = dep.dep_id
WHERE n.node_id IS NULL OR n.status NOT IN ('VERIFIED', 'DECOMPOSED')";

pub(super) const EXPIRE_ACTIVE_SESSION_FOR_NODE: &str = "
UPDATE contribution_sessions
SET outcome = 'EXPIRED',
    ended_at = $1,
    active_seconds = GREATEST(0.0, last_activity_at - started_at)
WHERE node_id = $2 AND lease_epoch = $3 AND outcome = 'ACTIVE'";

pub(super) const FORCE_RELEASE_ACTIVE_SESSION_FOR_NODE: &str = "
UPDATE contribution_sessions
SET outcome = 'FORCE_RELEASED',
    ended_at = $1,
    active_seconds = GREATEST(0.0, last_activity_at - started_at)
WHERE node_id = $2 AND lease_epoch = $3 AND outcome = 'ACTIVE'";

pub(super) const CLAIM_NEXT_NODE_SKIP_LOCKED: &str = "
WITH candidate AS (
    SELECT n.node_id, n.status AS prev_status, n.lease_epoch AS prev_lease_epoch
    FROM nodes n
    JOIN tasks t USING(task_id)
    WHERE t.status = 'ACTIVE'
      AND t.dispatch_enabled = 1
      AND NOT (COALESCE(pm_json_extract_jsonb(t.tags, '$'), '[]'::jsonb) ? $2)
      AND ($1::text[] IS NULL OR n.task_id = ANY($1))
      AND (n.status = 'OPEN' OR (n.status = 'LEASED' AND n.lease_expires_at <= $11))
      AND n.dispatch_paused = 0
      AND (
          cardinality($3::text[]) = 0
          OR n.min_tier IS NULL
          OR n.min_tier = ANY($3)
      )
      AND NOT EXISTS (
          SELECT 1 FROM nodes c
          WHERE c.parent_node_id = n.node_id AND c.status <> 'PRUNED'
      )
      AND NOT EXISTS (
          SELECT 1
          FROM node_edges edge
          JOIN nodes c
            ON c.task_id = edge.task_id AND c.node_id = edge.child_id
          WHERE edge.task_id = n.task_id AND edge.parent_id = n.node_id AND c.status <> 'PRUNED'
      )
      AND NOT EXISTS (
          SELECT 1
          FROM jsonb_array_elements_text(
              CASE WHEN jsonb_typeof(pm_json_extract_jsonb(n.depends_on, '$')) = 'array'
                   THEN pm_json_extract_jsonb(n.depends_on, '$')
                   ELSE '[]'::jsonb END
          ) AS dep(dep_id)
          LEFT JOIN nodes dn ON dn.node_id = dep.dep_id
          WHERE dn.node_id IS NULL OR dn.status NOT IN ('VERIFIED', 'DECOMPOSED')
      )
    ORDER BY t.priority DESC, n.seq ASC
    FOR UPDATE OF n SKIP LOCKED
    LIMIT 1
)
UPDATE nodes n
SET status = 'LEASED',
    claimed_by = $4,
    model_id = $5,
    model_family = $6,
    harness = $7,
    harness_version = $8,
    lease_expires_at = $9,
    initial_activity_deadline_at = $10,
    session_deadline_at = CASE WHEN n.status = 'LEASED' THEN NULL ELSE n.session_deadline_at END,
    max_verify_attempts = CASE WHEN n.status = 'LEASED' THEN NULL ELSE n.max_verify_attempts END,
    token_budget = CASE WHEN n.status = 'LEASED' THEN NULL ELSE n.token_budget END,
    verify_attempts_used = CASE WHEN n.status = 'LEASED' THEN 0 ELSE n.verify_attempts_used END,
    lease_epoch = n.lease_epoch + 1
FROM candidate
WHERE n.node_id = candidate.node_id
RETURNING n.node_id, n.task_id, n.version, n.lease_epoch, n.status, n.claimed_by,
          n.lease_expires_at, n.initial_activity_deadline_at, n.statement, n.imports,
          n.depends_on, n.draft_checkpoint, n.planner_guidance, n.difficulty,
          n.min_tier, n.preferred_tier, candidate.prev_status, candidate.prev_lease_epoch";

pub(super) const CAS_RENEW_LEASE: &str = "
UPDATE nodes
SET lease_expires_at = $1
WHERE node_id = $2
  AND status = 'LEASED'
  AND claimed_by = $3
  AND lease_expires_at > $4
  AND ($5::int IS NULL OR lease_epoch = $5)
RETURNING version, lease_epoch, lease_expires_at, initial_activity_deadline_at";

pub(super) const SELECT_LATEST_SUBMISSION_ATTEMPT: &str = "
SELECT status AS state, COALESCE(pm_json_text(result_json, '$.error'), '') AS error
FROM external_verification_jobs
WHERE node_id = $1 AND agent_id = $2
ORDER BY updated_at DESC
LIMIT 1";

pub(super) const SELECT_OPEN_NODES_BY_TASK: &str = "
SELECT n.node_id, n.task_id, n.version, n.statement, n.difficulty,
       n.min_tier, n.preferred_tier, n.depends_on, n.planner_guidance
FROM nodes n
WHERE n.task_id = $1
  AND n.dispatch_paused = 0
  AND (n.status = 'OPEN' OR (n.status = 'LEASED' AND n.lease_expires_at <= $2))
  AND NOT EXISTS (
      SELECT 1 FROM nodes c
      WHERE c.parent_node_id = n.node_id AND c.status <> 'PRUNED'
  )
  AND NOT EXISTS (
      SELECT 1
      FROM node_edges edge
      JOIN nodes c
        ON c.task_id = edge.task_id AND c.node_id = edge.child_id
      WHERE edge.task_id = n.task_id AND edge.parent_id = n.node_id AND c.status <> 'PRUNED'
  )
ORDER BY n.seq ASC";

pub(super) const SELECT_MEMBER_ACTIVE_LEASES: &str = "
SELECT node_id, task_id, lease_epoch, claimed_by, lease_expires_at
FROM nodes
WHERE status = 'LEASED'
  AND lease_expires_at > $3
  AND (claimed_by = $1 OR strpos(claimed_by, $2) = 1)
ORDER BY lease_expires_at ASC, node_id ASC";

pub(super) const INSERT_SUBMISSION_RECEIPT: &str = "
INSERT INTO submission_receipts(
    operation, member_id, agent_id, node_id, lease_epoch, submission_id,
    request_digest, result_json
) VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
ON CONFLICT (operation, member_id, agent_id, node_id, lease_epoch, submission_id) DO NOTHING";

pub(super) const SAVE_CHECKPOINT_KEEP_LEASE: &str = "
UPDATE nodes
SET draft_checkpoint = COALESCE($1, draft_checkpoint),
    initial_activity_deadline_at = CASE WHEN $1::text IS NOT NULL THEN NULL ELSE initial_activity_deadline_at END
WHERE node_id = $2 AND lease_epoch = $3 AND version = $4";

pub(super) const SAVE_CHECKPOINT_AND_RELEASE: &str = "
UPDATE nodes
SET draft_checkpoint = COALESCE($1, draft_checkpoint),
    status = 'OPEN',
    claimed_by = NULL,
    lease_expires_at = NULL,
    initial_activity_deadline_at = NULL,
    session_deadline_at = NULL,
    max_verify_attempts = NULL,
    token_budget = NULL,
    verify_attempts_used = 0
WHERE node_id = $2 AND lease_epoch = $3 AND version = $4";

pub(super) const UPDATE_SESSION_ON_CHECKPOINT: &str = "
UPDATE contribution_sessions
SET saved_checkpoint = 1,
    last_activity_at = GREATEST(last_activity_at, $1),
    reported_input_tokens = reported_input_tokens + $2::bigint,
    reported_output_tokens = reported_output_tokens + $3::bigint,
    reported_total_tokens = reported_total_tokens + $4::bigint
WHERE node_id = $5 AND lease_epoch = $6 AND outcome = 'ACTIVE'";

pub(super) const CLOSE_SESSION_ON_CHECKPOINT_RELEASE: &str = "
UPDATE contribution_sessions
SET saved_checkpoint = 1,
    outcome = 'CHECKPOINT',
    last_activity_at = GREATEST(last_activity_at, $1),
    ended_at = $1,
    active_seconds = GREATEST(0.0, GREATEST(last_activity_at, $1) - started_at),
    reported_input_tokens = reported_input_tokens + $2::bigint,
    reported_output_tokens = reported_output_tokens + $3::bigint,
    reported_total_tokens = reported_total_tokens + $4::bigint
WHERE node_id = $5 AND lease_epoch = $6 AND outcome = 'ACTIVE'";

pub(super) const INSERT_NEGATIVE_CACHE: &str = "
INSERT INTO negative_cache(
    node_id, version, failure_class, strategy_fingerprint, tried_approach,
    lean_error_digest, verifiable_fact, recommended_action, member_key,
    model_family, compiler_fact, compiler_digest
) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)
RETURNING id";

// #410§5: bound the failure-guidance cache per node. report_failure keeps the
// newest 32 negative_cache rows for a node and evicts the oldest (lowest id),
// so a lease-holding worker cannot grow negative_cache without limit. The
// per-node cap is the author's stated 口径 (#410 "每节点 ≤ 32"); newest-first
// keeps the current version's recent observations and drops stale ones first.
pub(super) const EVICT_NEGATIVE_CACHE_OVER_CAP: &str = "
DELETE FROM negative_cache
WHERE node_id = $1
  AND id NOT IN (
    SELECT id FROM negative_cache
    WHERE node_id = $1
    ORDER BY id DESC
    LIMIT 32
  )";

pub(super) const RELEASE_NODE_TO_OPEN: &str = "
UPDATE nodes
SET status = 'OPEN',
    claimed_by = NULL,
    lease_expires_at = NULL,
    initial_activity_deadline_at = NULL,
    session_deadline_at = NULL,
    max_verify_attempts = NULL,
    token_budget = NULL,
    verify_attempts_used = 0
WHERE node_id = $1 AND lease_epoch = $2 AND version = $3";

pub(super) const UPDATE_SESSION_ON_FAILURE: &str = "
UPDATE contribution_sessions
SET last_activity_at = GREATEST(last_activity_at, $1),
    reported_input_tokens = reported_input_tokens + $2::bigint,
    reported_output_tokens = reported_output_tokens + $3::bigint,
    reported_total_tokens = reported_total_tokens + $4::bigint
WHERE node_id = $5 AND lease_epoch = $6 AND outcome = 'ACTIVE'";

pub(super) const CLOSE_SESSION_ON_FAILURE: &str = "
UPDATE contribution_sessions
SET outcome = 'FAILED',
    last_activity_at = GREATEST(last_activity_at, $1),
    ended_at = $1,
    active_seconds = GREATEST(0.0, GREATEST(last_activity_at, $1) - started_at),
    reported_input_tokens = reported_input_tokens + $2::bigint,
    reported_output_tokens = reported_output_tokens + $3::bigint,
    reported_total_tokens = reported_total_tokens + $4::bigint
WHERE node_id = $5 AND lease_epoch = $6 AND outcome = 'ACTIVE'";
