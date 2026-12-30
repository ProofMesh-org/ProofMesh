//! SQL statements for `pm-data::repo::nodes::claim`.

use crate::DataError;
use pm_domain::{ClaimCandidate, ClaimNextNodeRequest};
use sqlx::{postgres::PgRow, PgConnection, Row};

pub(super) async fn select_next_claim_candidate_batch(
    db: &mut PgConnection,
    candidates: &[ClaimCandidate],
    req: &ClaimNextNodeRequest,
    task_ids: Option<&[String]>,
    exclude_task_ids: &[String],
    checked_at: f64,
    cooldown_secs: u32,
) -> Result<Option<PgRow>, sqlx::Error> {
    let (ids, versions): (Vec<_>, Vec<_>) = candidates
        .iter()
        .map(|c| (c.node_id.as_str(), c.version))
        .unzip();
    sqlx::query(&SELECT_NEXT_CLAIM_CANDIDATE_SKIP_LOCKED)
        .bind(&ids)
        .bind(&versions)
        .bind(task_ids)
        .bind(exclude_task_ids)
        .bind(&req.required_tags)
        .bind(req.allowed_tiers.as_slice())
        .bind(req.allowed_tiers.as_slice() == ["C"])
        .bind(checked_at)
        .bind(&req.member_key)
        .bind((cooldown_secs > 0).then_some(f64::from(cooldown_secs)))
        .fetch_optional(db)
        .await
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn update_claimed_next_node(
    db: &mut PgConnection,
    node_id: &str,
    version: i32,
    lease_epoch: i32,
    req: &ClaimNextNodeRequest,
    checked_at: f64,
    (lease_expiry, init_deadline): (f64, Option<f64>),
    settlement_mode: &'static str,
    writer_configured: bool,
) -> Result<Option<PgRow>, sqlx::Error> {
    sqlx::query(UPDATE_CLAIMED_NEXT_NODE)
        .bind(node_id)
        .bind(&req.agent_id)
        .bind(&req.model_id)
        .bind(&req.model_family)
        .bind(&req.harness)
        .bind(&req.harness_version)
        .bind(lease_expiry)
        .bind(init_deadline)
        .bind(version)
        .bind(lease_epoch)
        .bind(&req.member_key)
        .bind(checked_at)
        .bind(settlement_mode)
        .bind(writer_configured)
        .fetch_optional(db)
        .await
}

pub(super) async fn apply_claim_budgets(
    db: &mut PgConnection,
    row: PgRow,
    now: f64,
    available_minutes: Option<i32>,
    max_verify_attempts: Option<i32>,
) -> Result<PgRow, DataError> {
    let existing_deadline: Option<f64> = row.try_get("session_deadline_at")?;
    let deadline = available_minutes.map(|minutes| now + f64::from(minutes) * 60.0);
    if existing_deadline.is_some_and(|end| end <= now) {
        return Err(DataError::Conflict(
            "lease session deadline has passed".into(),
        ));
    }
    if deadline.is_none() && existing_deadline.is_none() && max_verify_attempts.is_none() {
        return Ok(row);
    }
    let node_id: String = row.try_get("node_id")?;
    let lease_epoch: i32 = row.try_get("lease_epoch")?;
    Ok(sqlx::query(
        "UPDATE nodes
         SET session_deadline_at = LEAST(session_deadline_at, $2::double precision),
             lease_expires_at = LEAST(lease_expires_at, session_deadline_at, $2::double precision),
             initial_activity_deadline_at = CASE
                 WHEN initial_activity_deadline_at IS NULL THEN NULL
                 ELSE LEAST(initial_activity_deadline_at, session_deadline_at, $2::double precision)
             END,
             max_verify_attempts = LEAST(max_verify_attempts, $3::int)
         WHERE node_id = $1 AND lease_epoch = $4
         RETURNING node_id, task_id, version, lease_epoch, status, claimed_by,
                   lease_expires_at, initial_activity_deadline_at, session_deadline_at,
                   max_verify_attempts, verify_attempts_used, statement, imports,
                   depends_on, draft_checkpoint, planner_guidance, difficulty,
                   min_tier, preferred_tier",
    )
    .bind(node_id)
    .bind(deadline)
    .bind(max_verify_attempts)
    .bind(lease_epoch)
    .fetch_one(db)
    .await?)
}

pub(super) const LOCK_NODE_FOR_CLAIM: &str = "
SELECT node_id, task_id, status, dispatch_paused, version, lease_epoch,
       lease_expires_at, depends_on, min_tier, difficulty,
       claimed_by, lease_started_at, lease_member_key, lease_released_at,
       lease_cooldown_member_key, lease_cooldown_started_at
FROM nodes
WHERE node_id = $1
FOR UPDATE";

// Acquired strictly AFTER locking the candidate `nodes` row (`nodes -> tasks`
// canonical lock order) so concurrent `tasks` pause/archive/tag updates
// serialize with claims without deadlocking against `update_task_policy` or
// `nodes -> tasks` planner/verification transactions.
pub(super) const LOCK_TASK_FOR_CLAIM_SHARE: &str = "
SELECT status, dispatch_enabled, tags
FROM tasks
WHERE task_id = $1
FOR SHARE";

// Older links can point across tasks. Probe both parent indexes (0042)
// without restricting children or edges to the locked parent's task.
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

// Both branches must apply exactly the same dispatch filters. Only the first
// takes a row lock. On a miss the second reports the earliest retry time,
// without locking cooled nodes or preventing another member from taking them.
const CLAIMABLE_NODES: &str = "
FROM nodes n
JOIN tasks t USING(task_id)
JOIN selected s ON s.node_id=n.node_id AND s.version=n.version
CROSS JOIN LATERAL (
    SELECT CASE
        WHEN n.lease_member_key = $9 THEN
            (CASE WHEN n.status = 'LEASED' THEN n.lease_expires_at ELSE n.lease_released_at END)
            + $10::double precision
        WHEN n.lease_cooldown_member_key = $9 THEN
            n.lease_cooldown_started_at + $10::double precision
    END AS retry_at
) cooldown
WHERE t.status = 'ACTIVE'
  AND t.dispatch_enabled = 1
  AND ($3::text[] IS NULL OR n.task_id = ANY($3))
  AND NOT (n.task_id = ANY($4::text[]))
  AND NOT EXISTS (
      SELECT 1 FROM unnest($5::text[]) required(tag)
      WHERE NOT (
          COALESCE(pm_json_extract_jsonb(t.tags, '$'), '[]'::jsonb) ? required.tag
      )
  )
  AND ((n.status = 'OPEN' AND (n.session_deadline_at IS NULL OR n.session_deadline_at > $8))
       OR (n.status = 'LEASED' AND n.lease_expires_at <= $8))
  AND n.dispatch_paused = 0
  AND (
      cardinality($6::text[]) = 0
      OR n.min_tier IS NULL
      OR n.min_tier = ANY($6)
  )
  AND (NOT $7::boolean OR (n.version = 1 AND n.difficulty <> 'hard'))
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
  )";

static SELECT_NEXT_CLAIM_CANDIDATE_SKIP_LOCKED: std::sync::LazyLock<String> =
    std::sync::LazyLock::new(|| {
        format!(
            "
WITH selected AS (
    SELECT candidate.node_id, candidate.version, candidate.ordinality
    FROM unnest($1::text[], $2::int[]) WITH ORDINALITY
         AS candidate(node_id, version, ordinality)
), picked AS (
    SELECT n.node_id, n.task_id, n.version, n.lease_epoch
    {CLAIMABLE_NODES}
      AND (cooldown.retry_at > $8) IS NOT TRUE
    ORDER BY s.ordinality
    FOR UPDATE OF n SKIP LOCKED
    LIMIT 1
)
SELECT picked.*, NULL::double precision AS retry_at FROM picked
UNION ALL
SELECT NULL, NULL, NULL, NULL, min(cooldown.retry_at)
{CLAIMABLE_NODES}
  AND $10 IS NOT NULL AND NOT EXISTS (SELECT 1 FROM picked)
  AND cooldown.retry_at > $8
HAVING count(*) > 0"
        )
    });

pub(super) const UPDATE_CLAIMED_NEXT_NODE: &str = "
UPDATE nodes n
SET status = 'LEASED',
    lease_member_key = $11,
    lease_released_at = NULL,
    lease_started_at = $12,
    lease_cooldown_member_key = NULL,
    lease_cooldown_started_at = NULL,
    settlement_mode = CASE WHEN $14::boolean THEN COALESCE((
        SELECT CASE btrim(value)
                   WHEN '\"microservice\"' THEN 'microservice'
                   WHEN '\"legacy\"' THEN 'legacy'
                   ELSE NULL
               END
        FROM runtime_settings WHERE name = 'scoring_mode'
    ), $13) ELSE 'legacy' END,
    claimed_by = $2,
    model_id = $3,
    model_family = $4,
    harness = $5,
    harness_version = $6,
    lease_expires_at = $7,
    initial_activity_deadline_at = $8,
    session_deadline_at = CASE WHEN n.status = 'LEASED' THEN NULL ELSE n.session_deadline_at END,
    max_verify_attempts = CASE WHEN n.status = 'LEASED' THEN NULL ELSE n.max_verify_attempts END,
    token_budget = CASE WHEN n.status = 'LEASED' THEN NULL ELSE n.token_budget END,
    verify_attempts_used = CASE WHEN n.status = 'LEASED' THEN 0 ELSE n.verify_attempts_used END,
    lease_epoch = n.lease_epoch + 1
WHERE n.node_id = $1
  AND n.version = $9
  AND n.lease_epoch = $10
RETURNING n.node_id, n.task_id, n.version, n.lease_epoch, n.status, n.claimed_by,
          n.lease_expires_at, n.initial_activity_deadline_at, n.statement, n.imports,
          n.session_deadline_at, n.max_verify_attempts, n.verify_attempts_used,
          n.depends_on, n.draft_checkpoint, n.planner_guidance, n.difficulty,
          n.min_tier, n.preferred_tier";

pub(super) const CAS_RENEW_LEASE: &str = "
UPDATE nodes
SET lease_expires_at = $1
WHERE node_id = $2
  AND status = 'LEASED'
  AND claimed_by = $3
  AND lease_expires_at > $4
  AND (session_deadline_at IS NULL OR session_deadline_at > $4)
  AND lease_epoch = $5
  AND lease_member_key IS NOT DISTINCT FROM $6
RETURNING version, lease_epoch, lease_expires_at, initial_activity_deadline_at";

pub(super) const SELECT_LATEST_SUBMISSION_ATTEMPT: &str = "
SELECT status AS state, COALESCE(pm_json_text(result_json, '$.error'), '') AS error
FROM external_verification_jobs
WHERE node_id = $1 AND agent_id = $2
  AND operation NOT IN ('propose_replan', 'replan_node')
ORDER BY updated_at DESC
LIMIT 1";

pub(super) const SELECT_OPEN_NODES_BY_TASK: &str = "
SELECT n.node_id, n.task_id, n.version, n.statement, n.difficulty,
       n.min_tier, n.preferred_tier, n.depends_on, n.planner_guidance,
       n.draft_checkpoint IS NOT NULL AS has_checkpoint
FROM nodes n
WHERE n.task_id = $1
  AND ($3::text IS NULL OR (n.seq, n.node_id) > (
      SELECT seq, node_id FROM nodes WHERE task_id = $1 AND node_id = $3
  ))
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
ORDER BY n.seq, n.node_id
LIMIT $4";

// Use the same candidate key as member_quota.rs. Always recheck ownership.
pub(super) const SELECT_MEMBER_ACTIVE_LEASES: &str = "
SELECT node_id, task_id, lease_epoch, claimed_by, lease_expires_at
FROM nodes
WHERE status = 'LEASED'
  AND lease_expires_at > $3
  AND left(split_part(claimed_by, ':', 1), 64) = left(split_part($1, ':', 1), 64)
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
    lease_expires_at = $2,
    initial_activity_deadline_at = CASE WHEN $1::text IS NOT NULL THEN NULL ELSE initial_activity_deadline_at END
WHERE node_id = $3 AND lease_epoch = $4 AND version = $5";

pub(super) const SAVE_CHECKPOINT_AND_RELEASE: &str = "
UPDATE nodes
SET draft_checkpoint = COALESCE($1, draft_checkpoint),
    status = 'OPEN',
    settlement_mode = NULL,
    lease_released_at = $5,
    lease_started_at = NULL,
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
SET saved_checkpoint = CASE WHEN $7 THEN 1 ELSE saved_checkpoint END,
    last_activity_at = GREATEST(last_activity_at, $1),
    reported_input_tokens = reported_input_tokens + $2::bigint,
    reported_output_tokens = reported_output_tokens + $3::bigint,
    reported_total_tokens = reported_total_tokens + $4::bigint
WHERE node_id = $5 AND lease_epoch = $6 AND outcome = 'ACTIVE'";

pub(super) const CLOSE_SESSION_ON_CHECKPOINT_RELEASE: &str = "
UPDATE contribution_sessions
SET saved_checkpoint = CASE WHEN $7 THEN 1 ELSE saved_checkpoint END,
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
    model_family, compiler_fact, compiler_digest, count_counterexample
) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13)
RETURNING id";

// #1288: both pending and reviewed evidence retain their failure IDs. The node
// row is locked before checking this separate per-version limit.
pub(super) const COUNT_COUNTEREXAMPLES: &str = "
SELECT count(*) FROM negative_cache
WHERE node_id = $1 AND version = $2 AND count_counterexample IS NOT NULL";

// #410§5: retain the latest 32 ordinary guidance rows per node. Evidence must
// neither consume a guidance slot nor be evicted by later ordinary reports.
pub(super) const EVICT_NEGATIVE_CACHE_OVER_CAP: &str = "
DELETE FROM negative_cache
WHERE node_id = $1 AND count_counterexample IS NULL
  AND id NOT IN (
    SELECT id FROM negative_cache
    WHERE node_id = $1 AND count_counterexample IS NULL
    ORDER BY id DESC
    LIMIT 32
  )";

pub(super) const RELEASE_NODE_ON_FAILURE: &str = "
UPDATE nodes
SET status = $1,
    settlement_mode = NULL,
    lease_released_at = $7,
    lease_started_at = NULL,
    claimed_by = NULL,
    lease_expires_at = NULL,
    initial_activity_deadline_at = NULL,
    session_deadline_at = NULL,
    max_verify_attempts = NULL,
    token_budget = NULL,
    verify_attempts_used = 0,
    first_false_family = $2,
    first_false_version = $3
WHERE node_id = $4 AND lease_epoch = $5 AND version = $6";

pub(super) const UPDATE_NODE_FALSE_CLAIM_KEEP_LEASE: &str = "
UPDATE nodes
SET first_false_family = $1,
    first_false_version = $2
WHERE node_id = $3 AND lease_epoch = $4 AND version = $5";

pub(super) const UPDATE_SESSION_ON_FAILURE: &str = "
UPDATE contribution_sessions
SET last_activity_at = GREATEST(last_activity_at, $1),
    reported_input_tokens = reported_input_tokens + $2::bigint,
    reported_output_tokens = reported_output_tokens + $3::bigint,
    reported_total_tokens = reported_total_tokens + $4::bigint
WHERE node_id = $5 AND lease_epoch = $6 AND outcome = 'ACTIVE'";

pub(super) const CLOSE_SESSION_ON_FAILURE: &str = "
UPDATE contribution_sessions
SET outcome = $1,
    last_activity_at = GREATEST(last_activity_at, $2),
    ended_at = $2,
    active_seconds = GREATEST(0.0, GREATEST(last_activity_at, $2) - started_at),
    reported_input_tokens = reported_input_tokens + $3::bigint,
    reported_output_tokens = reported_output_tokens + $4::bigint,
    reported_total_tokens = reported_total_tokens + $5::bigint
WHERE node_id = $6 AND lease_epoch = $7 AND outcome = 'ACTIVE'";
