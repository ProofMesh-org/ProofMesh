//! Atomic parent -> child proof decomposition (`pm-data::repo::nodes::decomposition`).
//!
//! Enforces the global acyclic lock-ordering invariant (`nodes (asc) -> tasks`):
//! - Reserves new child IDs in advisory key order before locking existing rows.
//! - Locks the parent, shared children and dependency targets in node ID order.
//! - Locks the task before reading its live graph, both before queueing glue
//!   and when committing a completed verification under READ COMMITTED.
//! - Enforces `hole_dependencies` subset validation against parent `depends_on` and
//!   retained-child lease governance (task dispatch, dependencies, global schedule,
//!   `prover_instances` draining/concurrency, `max_active_leases_per_member`, and
//!   `KEEP_TIER_CHANGED`).

mod graph;

use super::{
    capped_expiry, check_receipt_replay, claim, current_schedule_policy, decode_claimed_lease,
    decode_json_vec, insert_receipt_with_kept, schedule_permits_task, ReceiptKey, CAS_CLAIM_NODE,
    CLOSE_SESSION_ON_TERMINAL, INSERT_CONTRIBUTION_SESSION,
};
use crate::{notify::emit_notify, DataError, PgRepositories};
use pm_domain::*;
use serde_json::json;
use sqlx::Row;
use std::collections::{BTreeMap, BTreeSet};
use std::time::Instant;

struct LockedDecompRow {
    task_id: String,
    status: String,
    version: i32,
    lease_epoch: i32,
    claimed_by: Option<String>,
    lease_member_key: Option<String>,
    lease_started_at: Option<f64>,
    lease_expires_at: Option<f64>,
    depends_on: Vec<String>,
    min_tier: Option<String>,
    difficulty: String,
    preferred_tier: Option<String>,
    model_id: String,
    model_family: String,
    harness: String,
    harness_version: String,
}

pub(super) async fn commit_decomposition(
    repo: &PgRepositories,
    req: &CommitDecompositionRequest,
) -> Result<CommitDecompositionOutcome, DataError> {
    let started = Instant::now();
    let mut tx = repo.pool.begin_read_write().await?;
    let outcome = execute_commit_decomposition_in_tx(repo, req, &mut tx, || {
        req.now + started.elapsed().as_secs_f64()
    })
    .await?;
    tx.commit().await?;
    Ok(outcome)
}

/// Executes the parent -> child decomposition commit inside the caller's open
/// PostgreSQL transaction (or savepoint) without committing the outer
/// transaction.
/// Global lock order: `github_members -> member_quota -> prover_instances -> child ID keys (asc) -> nodes (asc) -> tasks -> external_verification_jobs`.
/// Callers settling `external_verification_jobs` must update it AFTER acquiring
/// member quota -> instance -> `nodes` (asc) -> `tasks` here (via savepoint-fenced settlement).
pub(crate) async fn execute_commit_decomposition_in_tx(
    repo: &PgRepositories,
    req: &CommitDecompositionRequest,
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    settlement_time: impl FnOnce() -> f64,
) -> Result<CommitDecompositionOutcome, DataError> {
    let mut request = req.clone();
    for child in &mut request.children {
        // Preserve hypothesis order while removing repeated dependency IDs.
        let mut seen = BTreeSet::new();
        child.depends_on.retain(|id| seen.insert(id.clone()));
    }
    let req = &request;
    let started = Instant::now();

    validate_keep_fallback(req)?;

    // A retained child is a new lease. Fence against removal before locking
    // nodes so its cleanup cannot miss a concurrent parent-to-child transfer.
    let removed = req.keep_child_id.is_some()
        && crate::repo::account::member_removed(tx, &req.member_key).await?;

    let instance_enabled = if req.keep_child_id.is_some() {
        super::member_quota::lock_claim_gates(
            tx,
            &req.member_key,
            &req.agent_id,
            req.max_active_leases_per_member.is_some(),
        )
        .await?
    } else {
        None
    };

    super::lock_new_child_ids(tx, &req.children).await?;

    // 1. Acquire ALL involved node row locks in strictly ascending `node_id` order.
    let mut lock_set = BTreeSet::new();
    lock_set.insert(req.parent_node_id.clone());
    for shared_id in &req.shared_child_ids {
        lock_set.insert(shared_id.clone());
    }
    for child in &req.children {
        lock_set.extend(child.depends_on.iter().cloned());
    }
    let ordered_ids: Vec<String> = lock_set.into_iter().collect();
    let locked_rows = sqlx::query(LOCK_NODES_FOR_DECOMPOSITION)
        .bind(ordered_ids.as_slice())
        .fetch_all(&mut **tx)
        .await?;

    let mut locked_map = BTreeMap::new();
    for row in locked_rows {
        let nid: String = row.try_get("node_id")?;
        let depends_raw: String = row.try_get("depends_on")?;
        locked_map.insert(
            nid,
            LockedDecompRow {
                task_id: row.try_get("task_id")?,
                status: row.try_get("status")?,
                version: row.try_get("version")?,
                lease_epoch: row.try_get("lease_epoch")?,
                claimed_by: row.try_get("claimed_by")?,
                lease_member_key: row.try_get("lease_member_key")?,
                lease_started_at: row.try_get("lease_started_at")?,
                lease_expires_at: row.try_get("lease_expires_at")?,
                depends_on: decode_json_vec(&depends_raw)?,
                min_tier: row.try_get("min_tier")?,
                difficulty: row.try_get("difficulty")?,
                preferred_tier: row.try_get("preferred_tier")?,
                model_id: row.try_get("model_id")?,
                model_family: row
                    .try_get::<Option<String>, _>("model_family")?
                    .unwrap_or_else(|| "unknown".into()),
                harness: row
                    .try_get::<Option<String>, _>("harness")?
                    .unwrap_or_else(|| "unknown".into()),
                harness_version: row.try_get("harness_version")?,
            },
        );
    }

    let Some(parent) = locked_map.get(&req.parent_node_id) else {
        return Err(DataError::NotFound(format!("node {}", req.parent_node_id)));
    };

    // 2. Check disconnect-replay receipt BEFORE lease status check so retries after
    //    DECOMPOSED transition replay cleanly.
    if let (Some(sub_id), Some(digest)) = (&req.submission_id, &req.request_digest) {
        let receipt_key = ReceiptKey {
            operation: &req.operation,
            member_id: &req.member_key,
            agent_id: &req.agent_id,
            node_id: &req.parent_node_id,
            lease_epoch: req.lease_epoch.unwrap_or(parent.lease_epoch),
            submission_id: sub_id,
        };
        if let Some(cached_json) = check_receipt_replay(tx, &receipt_key, digest).await? {
            let mut replayed: CommitDecompositionOutcome = serde_json::from_str(&cached_json)
                .map_err(|e| DataError::Decode(format!("corrupt decomp receipt: {e}")))?;
            replayed.replayed = true;
            return Ok(replayed);
        }
    }

    let now = settlement_time();
    if removed {
        return Err(DataError::Conflict("member removed".into()));
    }

    // 3. Enforce strict parent lease CAS & pending counterexample guard.
    if parent.status != "LEASED"
        || parent.claimed_by.as_deref() != Some(req.agent_id.as_str())
        || !parent.lease_expires_at.is_some_and(|exp| exp > now)
        || req.lease_epoch.is_some_and(|e| e != parent.lease_epoch)
        || req.expected_version.is_some_and(|v| v != parent.version)
    {
        return Err(DataError::Conflict(
            "stale, expired, or mismatched lease for decomposition".into(),
        ));
    }

    let pending_ce: bool = sqlx::query_scalar(HAS_PENDING_COUNT_COUNTEREXAMPLE)
        .bind(&req.parent_node_id)
        .bind(parent.version)
        .fetch_one(&mut **tx)
        .await?;
    if pending_ce {
        return Err(DataError::Conflict(
            "review pending count counterexamples before splitting this node version".into(),
        ));
    }

    // 4. For `submit_skeleton`, hole_dependencies may only reference parent's declared depends_on.
    if req.operation == "submit_skeleton" {
        let allowed_deps: BTreeSet<&str> = parent.depends_on.iter().map(String::as_str).collect();
        for child in &req.children {
            for dep in &child.depends_on {
                if !allowed_deps.contains(dep.as_str()) {
                    return Err(DataError::Conflict(
                        "hole_dependencies may only select the parent's declared depends_on IDs"
                            .into(),
                    ));
                }
            }
        }
    }

    // 5. Validate shared children and serialize DAG topology mutations on `tasks` row
    //    (strict global lock order: `nodes (asc) -> tasks`) to eliminate 4-node cycle races.
    let mut unique_shared: Vec<String> = Vec::new();
    let mut seen_shared = BTreeSet::new();
    for shared_id in &req.shared_child_ids {
        if !seen_shared.insert(shared_id.clone()) {
            continue;
        }
        if shared_id == &req.parent_node_id {
            return Err(DataError::Conflict(
                "cannot reference parent node as its own shared child".into(),
            ));
        }
        let Some(shared_row) = locked_map.get(shared_id) else {
            return Err(DataError::NotFound(format!("shared child {shared_id}")));
        };
        if shared_row.task_id != parent.task_id {
            return Err(DataError::Conflict(format!(
                "shared child {shared_id} belongs to a different task"
            )));
        }
        if shared_row.status == "PRUNED" {
            return Err(DataError::Conflict(format!(
                "shared child {shared_id} is PRUNED"
            )));
        }
        unique_shared.push(shared_id.clone());
    }
    if let Some(ref keep_id) = req.keep_child_id {
        if unique_shared.iter().any(|id| id == keep_id) {
            return Err(DataError::Conflict(
                "keep_child_id must name a newly created child, not a shared child".into(),
            ));
        }
    }

    graph::validate(tx, &parent.task_id, req, &unique_shared).await?;

    let parent_imports = req.parent_imports.clone();

    // 6. Insert new children, shared edges, and transition parent to DECOMPOSED.
    let mut seen_children = BTreeSet::new();
    for child in &req.children {
        if !seen_children.insert(child.node_id.clone()) {
            return Err(DataError::Conflict(format!(
                "duplicate child node_id {}",
                child.node_id
            )));
        }
    }
    let unresolved_shared_count = unique_shared
        .iter()
        .filter(|id| {
            locked_map
                .get(*id)
                .is_some_and(|shared| shared.status != "VERIFIED")
        })
        .count();
    let single_new_obligation =
        has_single_unresolved_new_child(seen_children.len(), unresolved_shared_count, 0);
    let mut kept_child = None;
    let mut child_outcomes = Vec::with_capacity(req.children.len());
    for child in &req.children {
        let (child_difficulty, child_min_tier, child_preferred_tier) = effective_child_routing(
            &parent.difficulty,
            parent.min_tier.as_deref(),
            parent.preferred_tier.as_deref(),
            child,
            single_new_obligation,
        );
        let imports_json = serde_json::to_string(&child.imports)
            .map_err(|e| DataError::Decode(format!("encode child imports: {e}")))?;
        let deps_json = serde_json::to_string(&child.depends_on)
            .map_err(|e| DataError::Decode(format!("encode child depends_on: {e}")))?;
        let hyp_json = serde_json::to_string(&child.hypothesis_changes)
            .map_err(|e| DataError::Decode(format!("encode hypothesis_changes: {e}")))?;

        let inserted: Option<String> = sqlx::query_scalar(INSERT_CHILD_NODE)
            .bind(&child.node_id)
            .bind(&parent.task_id)
            .bind(&req.parent_node_id)
            .bind(&child.statement)
            .bind(&imports_json)
            .bind(&deps_json)
            .bind(&child_difficulty)
            .bind(&child_min_tier)
            .bind(&child_preferred_tier)
            .bind(&hyp_json)
            .bind(&child.planner_guidance)
            .fetch_optional(&mut **tx)
            .await?;
        if inserted.is_none() {
            return Err(DataError::Conflict(format!(
                "child node {} already exists",
                child.node_id
            )));
        }
        if req.keep_child_id.as_ref() == Some(&child.node_id) {
            kept_child = Some((child, child_min_tier));
        }
        child_outcomes.push(DecomposedChildOutcome {
            node_id: child.node_id.clone(),
            hole_name: child.hole_name.clone(),
            leaf_check: "UNVERIFIED".into(),
        });
    }

    for shared_id in &unique_shared {
        sqlx::query(INSERT_SHARED_NODE_EDGE)
            .bind(&parent.task_id)
            .bind(&req.parent_node_id)
            .bind(shared_id)
            .execute(&mut **tx)
            .await?;
    }

    let parent_imports_json = serde_json::to_string(&parent_imports)
        .map_err(|e| DataError::Decode(format!("encode parent imports: {e}")))?;
    let updated_parent = sqlx::query(DECOMPOSE_PARENT_NODE)
        .bind(&parent_imports_json)
        .bind(&req.glue_proof)
        .bind(&req.glue_helpers)
        .bind(&req.agent_id)
        .bind(&req.parent_node_id)
        .bind(parent.lease_epoch)
        .bind(parent.version)
        .execute(&mut **tx)
        .await?;
    if updated_parent.rows_affected() != 1 {
        return Err(DataError::Conflict(
            "concurrent parent mutation during commit_decomposition".into(),
        ));
    }
    sqlx::query(
        "UPDATE replan_proposals
         SET status = 'SUPERSEDED',
             review_note = CASE WHEN review_note = '' THEN 'target node was decomposed' ELSE review_note END,
             reviewed_at = $2
         WHERE target_node_id = $1 AND status = 'PENDING'",
    )
    .bind(&req.parent_node_id)
    .bind(now)
    .execute(&mut **tx)
    .await?;

    let total_tokens =
        super::effective_total_tokens(req.input_tokens, req.output_tokens, req.total_tokens);
    sqlx::query(CLOSE_SESSION_ON_TERMINAL)
        .bind("DECOMPOSED")
        .bind(now)
        .bind(req.input_tokens.max(0))
        .bind(req.output_tokens.max(0))
        .bind(total_tokens)
        .bind(&req.parent_node_id)
        .bind(parent.lease_epoch)
        .execute(&mut **tx)
        .await?;

    // 7. Optional atomic retained-child lease (`keep_hole` for skeletons or
    //    `keep_child_id` for refinements) with full lease governance.
    let mut kept_claim = None;
    let mut keep_status = None;
    let mut keep_reason = None;
    if let Some(ref keep_id) = req.keep_child_id {
        let Some((child, min_tier)) = kept_child else {
            return Err(DataError::Conflict(format!(
                "keep_child_id {keep_id} is not among created children"
            )));
        };
        let policy = current_schedule_policy(tx, now).await?;
        // The task and existing dependencies are locked. Check after all inserts
        // so a newly created sibling counts as an OPEN dependency too.
        let (task_status, dispatch_enabled): (String, i32) =
            sqlx::query_as("SELECT status, dispatch_enabled FROM tasks WHERE task_id = $1")
                .bind(&parent.task_id)
                .fetch_one(&mut **tx)
                .await?;
        let soft_blocker = if task_status == "GOLDBACH_STANDBY" {
            Some("GOLDBACH_STANDBY")
        } else if !schedule_permits_task(&policy, &parent.task_id) {
            Some("GLOBAL_SCHEDULE")
        } else if !claim::task_permits_claim(&task_status, dispatch_enabled, false) {
            Some("TASK_DISPATCH_DISABLED")
        } else if !claim::dependencies_ready(tx, &child.depends_on).await? {
            Some("DEPENDENCIES_NOT_READY")
        } else if !req.allowed_tiers.is_empty()
            && min_tier
                .as_ref()
                .is_some_and(|tier| !req.allowed_tiers.contains(tier))
        {
            Some("KEEP_TIER_CHANGED")
        } else {
            None
        };

        if let Some(reason) = soft_blocker {
            if req.keep_fallback == "rollback" {
                let retry_hint = if req.operation == "submit_skeleton" {
                    "retry without keep_hole or with keep_fallback=open"
                } else {
                    "refinement rolled back; retry without keep_child_id"
                };
                return Err(DataError::Conflict(format!(
                    "{reason}: parent lease retained; {retry_hint}"
                )));
            }
            keep_status = Some("OPEN".into());
            keep_reason = Some(reason.into());
        } else {
            // The instance is still locked. The parent no longer occupies a slot.
            super::member_quota::check_locked_instance(tx, &req.agent_id, instance_enabled, now)
                .await?;
            if let Some(limit) = req.max_active_leases_per_member {
                super::member_quota::check_locked_limit(tx, &req.member_key, limit, now).await?;
            }

            let raw_expiry = now + req.lease_ttl_seconds.max(1.0);
            let lease_expires_at = capped_expiry(&policy, &parent.task_id, raw_expiry);
            let (initial_expiry, init_deadline) = claim::initial_claim_expiries(
                now,
                lease_expires_at,
                req.initial_activity_ttl_seconds,
                false,
            );
            let kept_lease_started_at = kept_child_lease_started_at(
                single_new_obligation,
                parent.lease_started_at,
                parent.lease_member_key.as_deref(),
                &req.member_key,
                now,
            );
            let claimed_row = sqlx::query(CAS_CLAIM_NODE)
                .bind(&req.agent_id)
                .bind(&parent.model_id)
                .bind(&parent.model_family)
                .bind(&parent.harness)
                .bind(&parent.harness_version)
                .bind(initial_expiry)
                .bind(init_deadline)
                .bind(keep_id)
                .bind(1_i32)
                .bind(0_i32)
                .bind(&req.member_key)
                .bind(kept_lease_started_at)
                .bind(None::<&str>)
                .fetch_optional(&mut **tx)
                .await?;
            let Some(claimed_row) = claimed_row else {
                return Err(DataError::Conflict("kept child could not be leased".into()));
            };
            let lease = decode_claimed_lease(&claimed_row)?;
            sqlx::query(INSERT_CONTRIBUTION_SESSION)
                .bind(&lease.task_id)
                .bind(&lease.node_id)
                .bind(lease.version)
                .bind(lease.lease_epoch)
                .bind(&req.agent_id)
                .bind(&req.member_key)
                .bind(&parent.model_id)
                .bind(&parent.model_family)
                .bind(&parent.harness)
                .bind(&parent.harness_version)
                .bind(now)
                .execute(&mut **tx)
                .await?;
            kept_claim = Some(lease);
        }
    }

    // `graph::validate` already holds `tasks FOR UPDATE` in canonical
    // `nodes (asc) -> tasks` lock order. When this decomposition creates no new
    // open children (e.g., pure shared-child decomposition referencing terminal
    // children) and leaves zero non-terminal nodes in the task, bump
    // `tasks.merge_version` so the merge reconciler picks up the task.
    let task_ready_for_merge = req.children.is_empty()
        && !sqlx::query_scalar::<_, bool>(super::verification::HAS_NON_TERMINAL_TASK_NODE)
            .bind(&parent.task_id)
            .fetch_one(&mut **tx)
            .await?;
    let merge_version: Option<i32> = if task_ready_for_merge {
        Some(
            sqlx::query_scalar(
                "UPDATE tasks SET merge_version = merge_version + 1
                 WHERE task_id = $1 RETURNING merge_version",
            )
            .bind(&parent.task_id)
            .fetch_one(&mut **tx)
            .await?,
        )
    } else {
        None
    };

    let outcome = CommitDecompositionOutcome {
        node_id: req.parent_node_id.clone(),
        task_id: parent.task_id.clone(),
        version: parent.version,
        lease_epoch: parent.lease_epoch,
        status: "DECOMPOSED".into(),
        children: child_outcomes,
        shared_child_ids: unique_shared,
        kept_claim,
        keep_status,
        keep_reason,
        replayed: false,
    };

    if let (Some(sub_id), Some(digest)) = (&req.submission_id, &req.request_digest) {
        let encoded = serde_json::to_string(&outcome)
            .map_err(|e| DataError::Decode(format!("encode decomposition receipt: {e}")))?;
        let receipt_key = ReceiptKey {
            operation: &req.operation,
            member_id: &req.member_key,
            agent_id: &req.agent_id,
            node_id: &req.parent_node_id,
            lease_epoch: parent.lease_epoch,
            submission_id: sub_id,
        };
        let kept_meta = outcome
            .kept_claim
            .as_ref()
            .map(|c| (c.node_id.as_str(), c.lease_epoch));
        insert_receipt_with_kept(tx, &receipt_key, digest, &encoded, kept_meta).await?;
    }

    emit_notify(
        tx,
        &repo.notify_channel,
        &format!("node_decomposed:{}", req.parent_node_id),
    )
    .await?;
    if tracing::enabled!(target: CHECKPOINT_TARGET, tracing::Level::INFO) {
        let kept_node_id = outcome.kept_claim.as_ref().map(|c| c.node_id.as_str());
        let ev = CheckpointEvent::new("data", "prover_mcp", "mcp.decompose.done")
            .outcome(CheckpointOutcome::Ok)
            .elapsed_ms(started.elapsed().as_secs_f64() * 1000.0)
            .task_id(Some(outcome.task_id.as_str()))
            .node_id(Some(outcome.node_id.as_str()))
            .lease_epoch(Some(outcome.lease_epoch))
            .submission_id(req.submission_id.as_deref())
            .member_id(Some(req.member_key.as_str()))
            .transition(Some("LEASED"), Some("DECOMPOSED"))
            .detail_kv("operation", json!(req.operation))
            .detail_kv("children_count", json!(outcome.children.len()))
            .detail_kv("shared_count", json!(outcome.shared_child_ids.len()))
            .detail_kv("kept_node_id", json!(kept_node_id))
            .detail_kv("keep_status", json!(outcome.keep_status))
            .detail_kv("keep_reason", json!(outcome.keep_reason))
            .detail_kv("task_ready_for_merge", json!(task_ready_for_merge))
            .detail_kv("merge_version", json!(merge_version));
        tracing::info!(
            target: CHECKPOINT_TARGET,
            checkpoint_json = %ev.to_json_line()
        );
    }
    Ok(outcome)
}

const LOCK_NODES_FOR_DECOMPOSITION: &str = "
SELECT node_id, task_id, status, version, lease_epoch, claimed_by, lease_member_key,
       lease_started_at, lease_expires_at, statement,
       depends_on, min_tier, difficulty, preferred_tier, model_id, model_family, harness, harness_version
FROM nodes
WHERE node_id = ANY($1)
ORDER BY node_id ASC
FOR UPDATE";

const HAS_PENDING_COUNT_COUNTEREXAMPLE: &str = "
SELECT EXISTS(
    SELECT 1 FROM negative_cache
    WHERE node_id = $1
      AND version = $2
      AND count_counterexample IS NOT NULL
      AND pm_json_text(count_counterexample, '$.disposition') = 'PENDING'
)";

const INSERT_CHILD_NODE: &str = "
INSERT INTO nodes(
    node_id, task_id, parent_node_id, statement, imports, depends_on,
    difficulty, min_tier, preferred_tier, hypothesis_changes, planner_guidance
) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)
ON CONFLICT (node_id) DO NOTHING
RETURNING node_id";

const INSERT_SHARED_NODE_EDGE: &str = "
INSERT INTO node_edges(task_id, parent_id, child_id)
VALUES ($1, $2, $3)
ON CONFLICT (task_id, parent_id, child_id) DO NOTHING";

const DECOMPOSE_PARENT_NODE: &str = "
UPDATE nodes
SET status = 'DECOMPOSED',
    imports = $1,
    verified_body = NULL,
    verified_helpers = '',
    glue_proof = $2,
    glue_helpers = $3,
    claimed_by = NULL,
    lease_started_at = NULL,
    lease_expires_at = NULL,
    initial_activity_deadline_at = NULL,
    session_deadline_at = NULL,
    max_verify_attempts = NULL,
    token_budget = NULL,
    verify_attempts_used = 0,
    contributor = $4
WHERE node_id = $5 AND lease_epoch = $6 AND version = $7";

// Fail closed on an unrecognized `keep_fallback` instead of treating every
// non-`rollback` value as `open`; `open` is a skeleton-only fallback.
fn validate_keep_fallback(req: &CommitDecompositionRequest) -> Result<(), DataError> {
    if req.keep_child_id.is_some() {
        match req.keep_fallback.as_str() {
            "rollback" => {}
            "open" if req.operation == "submit_skeleton" => {}
            other => {
                return Err(DataError::Conflict(format!(
                    "invalid keep_fallback {other:?} for {}: expected rollback, or open with \
                     submit_skeleton",
                    req.operation
                )));
            }
        }
    }
    Ok(())
}

fn difficulty_rank(value: &str) -> u8 {
    match value {
        "hard" => 2,
        "normal" => 1,
        _ => 0,
    }
}

/// Apply the routing inheritance shared by skeletons, refinements, and replans.
/// An explicit child minimum or preference remains an authorized planner choice.
/// With one remaining new obligation, the child keeps at least the parent's
/// difficulty. A parent minimum is inherited whenever the child leaves it unset.
pub(crate) fn effective_child_routing(
    parent_difficulty: &str,
    parent_min_tier: Option<&str>,
    parent_preferred_tier: Option<&str>,
    child: &ChildNodeSpec,
    single_new_obligation: bool,
) -> (String, Option<String>, Option<String>) {
    let difficulty = if single_new_obligation
        && difficulty_rank(parent_difficulty) > difficulty_rank(&child.difficulty)
    {
        parent_difficulty.to_owned()
    } else {
        child.difficulty.clone()
    };
    let min_tier = child
        .min_tier
        .clone()
        .or_else(|| parent_min_tier.map(str::to_owned));
    let preferred_tier = child
        .preferred_tier
        .clone()
        .or_else(|| parent_preferred_tier.map(str::to_owned));
    (difficulty, min_tier, preferred_tier)
}

/// Return whether the deduplicated final obligation set contains exactly one
/// unresolved obligation and that obligation is the new child.
pub(crate) fn has_single_unresolved_new_child(
    new_child_count: usize,
    unresolved_shared_count: usize,
    unresolved_retained_count: usize,
) -> bool {
    new_child_count == 1 && unresolved_shared_count == 0 && unresolved_retained_count == 0
}

/// Preserve the continuous-hold preemption clock across a parent -> child
/// decomposition only when the same member retains the sole unresolved new
/// obligation. Multi-obligation splits (including retaining a locally proved
/// sibling alongside another open obligation) start a fresh hold clock.
fn kept_child_lease_started_at(
    single_new_obligation: bool,
    parent_lease_started_at: Option<f64>,
    parent_lease_member_key: Option<&str>,
    member_key: &str,
    now: f64,
) -> f64 {
    // Match `preemption.rs`: only inherit when the parent lease has a confirmed,
    // exact-match member identity. Missing legacy identity fails closed to `now`.
    if !single_new_obligation || parent_lease_member_key != Some(member_key) {
        return now;
    }
    match parent_lease_started_at {
        Some(started_at) if started_at.is_finite() => started_at.min(now),
        _ => now,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(
        operation: &str,
        fallback: &str,
        keep_child_id: Option<&str>,
    ) -> CommitDecompositionRequest {
        CommitDecompositionRequest {
            operation: operation.into(),
            keep_child_id: keep_child_id.map(str::to_string),
            keep_fallback: fallback.into(),
            ..Default::default()
        }
    }

    #[test]
    fn keep_fallback_fails_closed_except_skeleton_open() {
        for (operation, fallback, keep_child_id, ok) in [
            ("submit_skeleton", "rollback", Some("c1"), true),
            ("submit_skeleton", "open", Some("c1"), true),
            ("submit_refinement", "rollback", Some("c1"), true),
            ("submit_refinement", "open", Some("c1"), false),
            ("submit_refinement", "bogus", Some("c1"), false),
            ("submit_skeleton", "bogus", Some("c1"), false),
            ("submit_refinement", "", Some("c1"), false),
            ("submit_refinement", "bogus", None, true),
        ] {
            let req = request(operation, fallback, keep_child_id);
            let result = validate_keep_fallback(&req);
            assert_eq!(
                result.is_ok(),
                ok,
                "{operation} {fallback} {keep_child_id:?} => {result:?}"
            );
            if !ok {
                let message = result.unwrap_err().to_string();
                assert!(message.contains("invalid keep_fallback"), "{message}");
            }
        }
    }

    #[test]
    fn single_child_inherits_parent_routing_without_promoting_preference_to_minimum() {
        let child = ChildNodeSpec {
            node_id: "child".into(),
            difficulty: "chore".into(),
            ..Default::default()
        };
        let (difficulty, min_tier, preferred_tier) =
            effective_child_routing("hard", Some("B"), Some("S"), &child, true);
        assert_eq!(difficulty, "hard");
        assert_eq!(min_tier.as_deref(), Some("B"));
        assert_eq!(preferred_tier.as_deref(), Some("S"));
    }

    #[test]
    fn multiple_children_can_lower_difficulty_but_keep_parent_minimum() {
        let child = ChildNodeSpec {
            node_id: "child".into(),
            difficulty: "chore".into(),
            ..Default::default()
        };
        let (difficulty, min_tier, preferred_tier) =
            effective_child_routing("hard", Some("A"), Some("S"), &child, false);
        assert_eq!(difficulty, "chore");
        assert_eq!(min_tier.as_deref(), Some("A"));
        assert_eq!(preferred_tier.as_deref(), Some("S"));
    }

    #[test]
    fn explicit_child_routing_remains_an_override() {
        let child = ChildNodeSpec {
            node_id: "child".into(),
            difficulty: "normal".into(),
            min_tier: Some("C".into()),
            preferred_tier: Some("A".into()),
            ..Default::default()
        };
        let routing = effective_child_routing("hard", Some("B"), Some("S"), &child, true);
        assert_eq!(routing, ("hard".into(), Some("C".into()), Some("A".into())));
    }

    #[test]
    fn final_unresolved_obligations_gate_hard_inheritance_for_decomposition() {
        let child = ChildNodeSpec {
            node_id: "new-child".into(),
            difficulty: "normal".into(),
            ..Default::default()
        };

        // A: the VERIFIED shared child is terminal, so the new child is the
        // only unresolved obligation and keeps the Hard parent difficulty.
        let only_new = has_single_unresolved_new_child(1, 0, 0);
        assert_eq!(
            effective_child_routing("hard", None, None, &child, only_new).0,
            "hard"
        );

        // B: an unfinished shared child remains in the final obligation set.
        let shared_unfinished = has_single_unresolved_new_child(1, 1, 0);
        assert!(!shared_unfinished);
        assert_eq!(
            effective_child_routing("hard", None, None, &child, shared_unfinished).0,
            "normal"
        );
    }

    #[test]
    fn final_unresolved_obligations_gate_hard_inheritance_for_replan() {
        let child = ChildNodeSpec {
            node_id: "new-child".into(),
            difficulty: "normal".into(),
            ..Default::default()
        };

        // C: an unfinished retained child prevents a new child from being
        // promoted, while a VERIFIED retained child does not.
        let retained_unfinished = has_single_unresolved_new_child(1, 0, 1);
        assert!(!retained_unfinished);
        assert_eq!(
            effective_child_routing("hard", None, None, &child, retained_unfinished).0,
            "normal"
        );

        let retained_verified = has_single_unresolved_new_child(1, 0, 0);
        assert!(retained_verified);
        assert_eq!(
            effective_child_routing("hard", None, None, &child, retained_verified).0,
            "hard"
        );
    }

    #[test]
    fn kept_child_hold_clock_inherits_only_for_same_member_single_obligation() {
        assert_eq!(
            kept_child_lease_started_at(true, Some(100.0), Some("Ada"), "Ada", 3720.0),
            100.0
        );
        assert_eq!(
            kept_child_lease_started_at(true, Some(100.0), None, "Ada", 3720.0),
            3720.0
        );
        assert_eq!(
            kept_child_lease_started_at(true, Some(100.0), Some("ada"), "Ada", 3720.0),
            3720.0
        );
        assert_eq!(
            kept_child_lease_started_at(false, Some(100.0), Some("Ada"), "Ada", 3720.0),
            3720.0
        );
        assert_eq!(
            kept_child_lease_started_at(true, Some(100.0), Some("Bob"), "Ada", 3720.0),
            3720.0
        );
        assert_eq!(
            kept_child_lease_started_at(true, None, Some("Ada"), "Ada", 3720.0),
            3720.0
        );
        assert_eq!(
            kept_child_lease_started_at(true, Some(5000.0), Some("Ada"), "Ada", 3720.0),
            3720.0
        );
        assert_eq!(
            kept_child_lease_started_at(true, Some(f64::NAN), Some("Ada"), "Ada", 3720.0),
            3720.0
        );
        assert_eq!(
            kept_child_lease_started_at(true, Some(f64::INFINITY), Some("Ada"), "Ada", 3720.0),
            3720.0
        );
    }
}
