//! Phase 4 Slice 2 PostgreSQL 16 repositories for `runtime_settings` (#336) and
//! Planner control-plane write operations.
//!
//! Uses only `sqlx = "0.8"` via `PgPoolHandle`, enforces task ownership & partial-field
//! merges atomically inside `FOR UPDATE` write transactions (zero TOCTOU / zero N+1),
//! and locks multi-node mutations in ascending `node_id` order (`ORDER BY node_id ASC FOR UPDATE`).

mod helpers;
pub(crate) mod replanning;
mod runtime_settings;

use helpers::{
    authorize_locked_targets, canonical_node_lock_order, decode_str_list, decode_task_metadata,
    force_release_node_session_tx, locked_release_epoch, map_sqlx,
};
pub use runtime_settings::RuntimeSettingsRepository;

use super::PgRepositories;
use crate::DataError;
use async_trait::async_trait;
use pm_domain::*;
use sqlx::Row;
use std::collections::BTreeSet;

/// Planner write control-plane repository.
///
/// Every mutating method verifies task ownership (`check_can_manage_task`) and merges partial
/// updates atomically inside the same `FOR UPDATE` write transaction, returning `DomainError`
/// directly so 403/400/404/409/503 semantics are preserved without cross-transaction TOCTOU.
#[async_trait]
pub trait PlannerWriteRepository: Send + Sync {
    /// Apply the planner-owned, version-fenced node replan transaction (`C-064`).
    async fn replan_node(
        &self,
        actor: &PlannerActor,
        req: &ResetNodeReplanRequest,
    ) -> Result<ResetNodeReplanResult, DomainError>;

    /// Replay a bare reset by planner, node and operation ID. Check the
    /// expected version only for a new operation. Older backends must never
    /// silently discard either guard.
    async fn replan_node_with_options(
        &self,
        actor: &PlannerActor,
        req: &ResetNodeReplanRequest,
        operation_id: Option<&str>,
        expected_version: Option<i32>,
    ) -> Result<ResetNodeReplanResult, DomainError> {
        if operation_id.is_some() || expected_version.is_some() {
            return Err(DomainError::ServiceUnavailable(
                "guarded replan is not supported by this repository".into(),
            ));
        }
        self.replan_node(actor, req).await
    }

    /// Review a count counterexample attached to the current node version (`C-064`).
    async fn review_count_counterexample(
        &self,
        actor: &PlannerActor,
        req: &ReviewCountCounterexampleRequest,
    ) -> Result<ReviewCountCounterexampleResult, DomainError>;

    async fn create_root_task(
        &self,
        params: &CreateTaskDbParams,
    ) -> Result<TaskPolicyMetadata, DomainError>;

    async fn update_task_policy(
        &self,
        params: &UpdateTaskPolicyDbParams,
    ) -> Result<TaskPolicyMetadata, DomainError>;

    async fn set_node_guidance(
        &self,
        actor: &PlannerActor,
        node_id: &str,
        guidance: &str,
        expected: Option<&pm_domain::GuidanceBaseline>,
    ) -> Result<SetNodeGuidanceResult, DomainError>;

    async fn set_node_routing(
        &self,
        params: &SetNodeRoutingDbParams,
    ) -> Result<SetNodeRoutingResult, DomainError>;

    async fn set_node_dispatch(
        &self,
        params: &SetNodeDispatchDbParams,
    ) -> Result<SetNodeDispatchResult, DomainError>;

    async fn force_release_node(
        &self,
        actor: &PlannerActor,
        node_id: &str,
        reason: &str,
        expected_lease_epoch: Option<i32>,
        now: f64,
    ) -> Result<ForceReleaseNodeResult, DomainError>;

    async fn resolve_failure_aggregate(
        &self,
        actor: &PlannerActor,
        aggregate_id: i64,
        reason: &str,
        now: f64,
    ) -> Result<ResolveFailureAggregateResult, DomainError>;

    async fn node_task_id(&self, node_id: &str) -> Result<Option<String>, DomainError>;

    async fn reject_replan_proposal(
        &self,
        actor: &PlannerActor,
        proposal_id: &str,
        reviewer: &str,
        review_note: &str,
        now: f64,
    ) -> Result<RejectReplanProposalResult, DomainError>;

    async fn insert_replan_proposal(
        &self,
        req: &ProposeReplanRequest,
    ) -> Result<serde_json::Value, DomainError>;

    async fn get_replan_proposal(
        &self,
        proposal_id: &str,
    ) -> Result<Option<ReplanProposalDetail>, DomainError>;

    async fn list_replan_proposals_detail(
        &self,
        task_id: &str,
        status: Option<&str>,
    ) -> Result<Vec<ReplanProposalDetail>, DomainError>;

    async fn authorize_task_management(
        &self,
        actor: &PlannerActor,
        task_id: &str,
    ) -> Result<(), DomainError>;

    /// Authorize against the current owner before returning a committed write.
    async fn replay_replan_decomposition(
        &self,
        _actor: &PlannerActor,
        _node_id: &str,
        _operation: &ReplanOperation,
    ) -> Result<Option<serde_json::Value>, DomainError> {
        Err(DomainError::ServiceUnavailable(
            "structured replan receipts are not supported by this repository".into(),
        ))
    }

    async fn apply_replan_decomposition_with_operation(
        &self,
        actor: &PlannerActor,
        req: &ApplyReplanDecompositionRequest,
        operation: Option<&ReplanOperation>,
    ) -> Result<serde_json::Value, DomainError> {
        if operation.is_some() {
            return Err(DomainError::ServiceUnavailable(
                "structured replan receipts are not supported by this repository".into(),
            ));
        }
        self.apply_replan_decomposition(actor, req).await
    }

    async fn apply_replan_decomposition(
        &self,
        actor: &PlannerActor,
        req: &ApplyReplanDecompositionRequest,
    ) -> Result<serde_json::Value, DomainError>;

    async fn supersede_stale_replan_proposal(
        &self,
        actor: &PlannerActor,
        proposal_id: &str,
    ) -> Result<bool, DomainError>;
}

// ---------------------------------------------------------------------------
// PlannerWriteRepository for PgRepositories
// ---------------------------------------------------------------------------

#[async_trait]
impl PlannerWriteRepository for PgRepositories {
    async fn replan_node(
        &self,
        actor: &PlannerActor,
        req: &ResetNodeReplanRequest,
    ) -> Result<ResetNodeReplanResult, DomainError> {
        replanning::replan_node(self, actor, req, None, None).await
    }

    async fn replan_node_with_options(
        &self,
        actor: &PlannerActor,
        req: &ResetNodeReplanRequest,
        operation_id: Option<&str>,
        expected_version: Option<i32>,
    ) -> Result<ResetNodeReplanResult, DomainError> {
        replanning::replan_node(self, actor, req, operation_id, expected_version).await
    }

    async fn review_count_counterexample(
        &self,
        actor: &PlannerActor,
        req: &ReviewCountCounterexampleRequest,
    ) -> Result<ReviewCountCounterexampleResult, DomainError> {
        replanning::review_count_counterexample(self, actor, req).await
    }

    async fn create_root_task(
        &self,
        params: &CreateTaskDbParams,
    ) -> Result<TaskPolicyMetadata, DomainError> {
        let mut tx = self
            .pool
            .begin_read_write()
            .await
            .map_err(DataError::into_domain)?;
        let imports_json = serde_json::to_string(&params.imports)
            .map_err(|e| DomainError::Internal(format!("serialize imports: {e}")))?;
        let allowed_json = serde_json::to_string(&params.allowed_imports)
            .map_err(|e| DomainError::Internal(format!("serialize allowed_imports: {e}")))?;
        let co_json = serde_json::to_string(&params.co_planners)
            .map_err(|e| DomainError::Internal(format!("serialize co_planners: {e}")))?;
        let tags_json = serde_json::to_string(&params.tags)
            .map_err(|e| DomainError::Internal(format!("serialize tags: {e}")))?;
        let dispatch_flag = if params.dispatch_enabled {
            1_i32
        } else {
            0_i32
        };

        let row = sqlx::query(
            "INSERT INTO tasks \
             (task_id, module_name, frozen_statement, imports, backend, status, \
              allowed_imports, shared_prelude, owner_planner, co_planners, priority, tags, dispatch_enabled) \
             VALUES ($1, $2, $3, $4, $5, 'ACTIVE', $6, $7, $8, $9, $10, $11, $12) \
             RETURNING task_id, module_name, status, backend, owner_planner, \
                       co_planners, priority, tags, dispatch_enabled, pause_reason",
        )
        .bind(&params.task_id)
        .bind(&params.module_name)
        .bind(&params.frozen_statement)
        .bind(&imports_json)
        .bind(&params.backend)
        .bind(&allowed_json)
        .bind(&params.shared_prelude)
        .bind(&params.owner_planner)
        .bind(&co_json)
        .bind(params.priority)
        .bind(&tags_json)
        .bind(dispatch_flag)
        .fetch_one(&mut *tx)
        .await
        .map_err(map_sqlx)?;

        sqlx::query(
            "INSERT INTO nodes(node_id, task_id, parent_node_id, statement, imports, status) \
             VALUES($1, $2, NULL, $3, $4, 'OPEN')",
        )
        .bind(&params.root_node_id)
        .bind(&params.task_id)
        .bind(&params.frozen_statement)
        .bind(&imports_json)
        .execute(&mut *tx)
        .await
        .map_err(map_sqlx)?;

        let meta = decode_task_metadata(&row)?;
        tx.commit().await.map_err(map_sqlx)?;
        Ok(meta)
    }

    async fn update_task_policy(
        &self,
        params: &UpdateTaskPolicyDbParams,
    ) -> Result<TaskPolicyMetadata, DomainError> {
        let mut tx = self
            .pool
            .begin_read_write()
            .await
            .map_err(DataError::into_domain)?;
        let existing = sqlx::query(
            "SELECT task_id, module_name, status, backend, owner_planner, \
                    co_planners, priority, tags, dispatch_enabled, pause_reason \
             FROM tasks WHERE task_id = $1 FOR UPDATE",
        )
        .bind(&params.task_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(map_sqlx)?;
        let Some(existing) = existing else {
            return Err(DomainError::NotFound(params.task_id.clone()));
        };
        let mut current = decode_task_metadata(&existing)?;

        let change_members = params.owner_planner.is_some() || params.co_planners.is_some();
        check_can_manage_task(
            &params.actor,
            current.owner_planner.as_deref(),
            &current.co_planners,
            change_members,
        )?;

        if let Some(expected_tags) = &params.expected_tags {
            if &current.tags != expected_tags {
                return Err(DomainError::Conflict(
                    "task tags changed during policy update".into(),
                ));
            }
        }
        if let Some(expected_co_planners) = &params.expected_co_planners {
            let current_members = current.co_planners.iter().collect::<BTreeSet<_>>();
            let expected_members = expected_co_planners.iter().collect::<BTreeSet<_>>();
            if current_members != expected_members {
                return Err(DomainError::Conflict(
                    "task co_planners changed during policy update".into(),
                ));
            }
        }

        if let Some(priority) = params.priority {
            current.priority = priority;
        }
        if let Some(new_tags) = params.tags.as_deref() {
            current.tags = compute_updated_task_tags(&current.tags, Some(new_tags))?;
        }
        if let Some(co) = &params.co_planners {
            current.co_planners = co.clone();
        }
        if let Some(dispatch) = params.dispatch_enabled {
            current.dispatch_enabled = dispatch;
        }
        if let Some(owner) = &params.owner_planner {
            current.owner_planner = owner.clone();
        }

        let co_json = serde_json::to_string(&current.co_planners)
            .map_err(|e| DomainError::Internal(format!("serialize co_planners: {e}")))?;
        let tags_json = serde_json::to_string(&current.tags)
            .map_err(|e| DomainError::Internal(format!("serialize tags: {e}")))?;
        let dispatch_flag = if current.dispatch_enabled {
            1_i32
        } else {
            0_i32
        };

        let updated = sqlx::query(
            "UPDATE tasks \
             SET priority = $1, tags = $2, co_planners = $3, dispatch_enabled = $4, owner_planner = $5, \
                 pause_reason = CASE WHEN $4 = 1 THEN NULL ELSE pause_reason END \
             WHERE task_id = $6 \
             RETURNING task_id, module_name, status, backend, owner_planner, \
                       co_planners, priority, tags, dispatch_enabled, pause_reason",
        )
        .bind(current.priority)
        .bind(&tags_json)
        .bind(&co_json)
        .bind(dispatch_flag)
        .bind(&current.owner_planner)
        .bind(&params.task_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(map_sqlx)?;

        let meta = decode_task_metadata(&updated)?;
        tx.commit().await.map_err(map_sqlx)?;
        Ok(meta)
    }

    async fn set_node_guidance(
        &self,
        actor: &PlannerActor,
        node_id: &str,
        guidance: &str,
        expected: Option<&pm_domain::GuidanceBaseline>,
    ) -> Result<SetNodeGuidanceResult, DomainError> {
        let mut tx = self
            .pool
            .begin_read_write()
            .await
            .map_err(DataError::into_domain)?;
        let row = sqlx::query(
            "SELECT n.task_id, n.version, n.planner_guidance FROM nodes n WHERE n.node_id = $1 FOR UPDATE OF n",
        )
        .bind(node_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(map_sqlx)?;
        let Some(row) = row else {
            return Err(DomainError::NotFound(node_id.to_string()));
        };
        authorize_locked_targets(&mut tx, actor, std::slice::from_ref(&row)).await?;

        // Guidance edits do not increment the proof version. Check both under the node lock.
        if let Some(base) = expected {
            if row.try_get::<i32, _>("version").map_err(map_sqlx)? != base.version
                || row
                    .try_get::<String, _>("planner_guidance")
                    .map_err(map_sqlx)?
                    != base.planner_guidance
            {
                return Err(DomainError::Conflict("node guidance changed".into()));
            }
        }
        sqlx::query("UPDATE nodes SET planner_guidance = $1 WHERE node_id = $2")
            .bind(guidance)
            .bind(node_id)
            .execute(&mut *tx)
            .await
            .map_err(map_sqlx)?;
        tx.commit().await.map_err(map_sqlx)?;
        Ok(SetNodeGuidanceResult {
            node_id: node_id.to_string(),
            planner_guidance: guidance.to_string(),
        })
    }

    async fn set_node_routing(
        &self,
        params: &SetNodeRoutingDbParams,
    ) -> Result<SetNodeRoutingResult, DomainError> {
        let mut tx = self
            .pool
            .begin_read_write()
            .await
            .map_err(DataError::into_domain)?;
        let row = sqlx::query(
            "SELECT n.difficulty, n.min_tier, n.preferred_tier, n.task_id \
             FROM nodes n \
             WHERE n.node_id = $1 FOR UPDATE OF n",
        )
        .bind(&params.node_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(map_sqlx)?;
        let Some(row) = row else {
            return Err(DomainError::NotFound(params.node_id.clone()));
        };
        authorize_locked_targets(&mut tx, &params.actor, std::slice::from_ref(&row)).await?;

        let current_diff: String = row.try_get("difficulty").map_err(map_sqlx)?;
        let current_min: Option<String> = row.try_get("min_tier").map_err(map_sqlx)?;
        let current_pref: Option<String> = row.try_get("preferred_tier").map_err(map_sqlx)?;

        let difficulty = params.difficulty.clone().unwrap_or(current_diff);
        let min_tier = match &params.min_tier {
            None => current_min,
            Some(opt) => opt.clone(),
        };
        let preferred_tier = match &params.preferred_tier {
            None => current_pref,
            Some(opt) => opt.clone(),
        };

        sqlx::query(
            "UPDATE nodes SET difficulty = $1, min_tier = $2, preferred_tier = $3 \
             WHERE node_id = $4",
        )
        .bind(&difficulty)
        .bind(&min_tier)
        .bind(&preferred_tier)
        .bind(&params.node_id)
        .execute(&mut *tx)
        .await
        .map_err(map_sqlx)?;
        tx.commit().await.map_err(map_sqlx)?;
        Ok(SetNodeRoutingResult {
            node_id: params.node_id.clone(),
            difficulty,
            min_tier,
            preferred_tier,
        })
    }

    async fn set_node_dispatch(
        &self,
        params: &SetNodeDispatchDbParams,
    ) -> Result<SetNodeDispatchResult, DomainError> {
        let started = std::time::Instant::now();
        let mut tx = self
            .pool
            .begin_read_write()
            .await
            .map_err(DataError::into_domain)?;
        // Deduplicate & lock in ascending node_id order to prevent AB-BA deadlocks and N+1 queries.
        let mut sorted_ids = params.node_ids.clone();
        sorted_ids.sort();
        sorted_ids.dedup();
        if params.expected_lease_epoch.is_some()
            && (!params.paused || !params.force_release || sorted_ids.len() != 1)
        {
            return Err(DomainError::BadRequest(
                "expected_lease_epoch requires a single-node pause with force_release".into(),
            ));
        }
        let rows = sqlx::query(
            "SELECT n.node_id, n.status, n.lease_epoch, n.lease_expires_at, n.task_id \
             FROM nodes n \
             WHERE n.node_id = ANY($1) ORDER BY n.node_id ASC FOR UPDATE OF n",
        )
        .bind(&sorted_ids)
        .fetch_all(&mut *tx)
        .await
        .map_err(map_sqlx)?;
        if rows.len() != sorted_ids.len() {
            return Err(DomainError::NotFound(
                "one or more node_ids not found".into(),
            ));
        }

        authorize_locked_targets(&mut tx, &params.actor, &rows).await?;

        // Advance the caller's clock by the time spent waiting for the
        // connection and locks. A renewal under the same epoch remains valid.
        let checked_at = params.now + started.elapsed().as_secs_f64();
        let mut released = Vec::new();
        let paused_flag = if params.paused { 1_i32 } else { 0_i32 };
        let pause_reason = if params.paused {
            params.reason.as_str()
        } else {
            ""
        };
        let pause_category = if params.paused {
            params.category.as_str()
        } else {
            ""
        };
        let pause_origin = if params.paused { "MANUAL" } else { "" };

        for r in &rows {
            let nid: String = r.try_get("node_id").map_err(map_sqlx)?;
            if params.paused && params.force_release {
                if let Some(epoch) =
                    locked_release_epoch(r, params.expected_lease_epoch, checked_at)?
                {
                    force_release_node_session_tx(&mut tx, &nid, epoch, params.now).await?;
                    released.push(nid.clone());
                }
            }
            sqlx::query(
                "UPDATE nodes \
                 SET dispatch_paused = $1, pause_reason = $2, pause_category = $3, \
                     dispatch_pause_origin = $4 \
                 WHERE node_id = $5",
            )
            .bind(paused_flag)
            .bind(pause_reason)
            .bind(pause_category)
            .bind(pause_origin)
            .bind(&nid)
            .execute(&mut *tx)
            .await
            .map_err(map_sqlx)?;
            sqlx::query(
                "INSERT INTO dispatch_events(node_id, actor, paused, category, reason, created_at) \
                 VALUES($1, $2, $3, $4, $5, $6)",
            )
            .bind(&nid)
            .bind(&params.actor_label)
            .bind(paused_flag)
            .bind(&params.category)
            .bind(&params.reason)
            .bind(params.now)
            .execute(&mut *tx)
            .await
            .map_err(map_sqlx)?;
        }
        tx.commit().await.map_err(map_sqlx)?;
        Ok(SetNodeDispatchResult {
            node_ids: sorted_ids,
            paused: params.paused,
            force_released: !released.is_empty(),
            released_node_ids: released,
        })
    }

    async fn force_release_node(
        &self,
        actor: &PlannerActor,
        node_id: &str,
        reason: &str,
        expected_lease_epoch: Option<i32>,
        now: f64,
    ) -> Result<ForceReleaseNodeResult, DomainError> {
        let started = std::time::Instant::now();
        let mut tx = self
            .pool
            .begin_read_write()
            .await
            .map_err(DataError::into_domain)?;
        let row = sqlx::query(
            "SELECT n.status, n.lease_epoch, n.lease_expires_at, n.task_id \
             FROM nodes n \
             WHERE n.node_id = $1 FOR UPDATE OF n",
        )
        .bind(node_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(map_sqlx)?;
        let Some(row) = row else {
            return Err(DomainError::NotFound(node_id.to_string()));
        };
        authorize_locked_targets(&mut tx, actor, std::slice::from_ref(&row)).await?;

        let checked_at = now + started.elapsed().as_secs_f64();
        let lease_epoch = locked_release_epoch(&row, expected_lease_epoch, checked_at)?
            .ok_or_else(|| DomainError::BadRequest("node is not leased".into()))?;
        force_release_node_session_tx(&mut tx, node_id, lease_epoch, now).await?;
        tx.commit().await.map_err(map_sqlx)?;
        Ok(ForceReleaseNodeResult {
            node_id: node_id.to_string(),
            status: "OPEN".into(),
            released: true,
            reason: reason.to_string(),
        })
    }

    async fn resolve_failure_aggregate(
        &self,
        actor: &PlannerActor,
        aggregate_id: i64,
        reason: &str,
        now: f64,
    ) -> Result<ResolveFailureAggregateResult, DomainError> {
        let mut tx = self
            .pool
            .begin_read_write()
            .await
            .map_err(DataError::into_domain)?;
        let row = sqlx::query(
            "SELECT aggregate_id, task_id, status, paused_node_ids FROM failure_aggregates
             WHERE aggregate_id=$1 FOR UPDATE",
        )
        .bind(aggregate_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(map_sqlx)?
        .ok_or_else(|| DomainError::NotFound(aggregate_id.to_string()))?;
        let task_id: String = row.try_get("task_id").map_err(map_sqlx)?;
        let status: String = row.try_get("status").map_err(map_sqlx)?;
        let paused: Vec<String> = if status == "RESOLVED" {
            Vec::new()
        } else {
            let parsed: Vec<String> = serde_json::from_str(
                row.try_get::<String, _>("paused_node_ids")
                    .map_err(map_sqlx)?
                    .as_str(),
            )
            .map_err(|_| DomainError::Internal("invalid stored paused_node_ids".into()))?;
            // Canonicalize and lock `nodes` in strictly ascending `node_id` order
            // BEFORE locking `tasks FOR SHARE` so this path follows the global
            // `nodes (ASC) -> tasks` lock hierarchy and cannot deadlock with
            // `set_node_dispatch` + `update_task_policy`.
            canonical_node_lock_order(parsed)
        };
        let locked_nodes = if !paused.is_empty() {
            sqlx::query(
                "SELECT node_id, dispatch_paused, dispatch_pause_origin
                 FROM nodes
                 WHERE node_id = ANY($1)
                 ORDER BY node_id ASC
                 FOR UPDATE",
            )
            .bind(&paused)
            .fetch_all(&mut *tx)
            .await
            .map_err(map_sqlx)?
        } else {
            Vec::new()
        };
        let task = sqlx::query(
            "SELECT owner_planner, co_planners FROM tasks WHERE task_id = $1 FOR SHARE",
        )
        .bind(&task_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(map_sqlx)?;
        let owner: Option<String> = task.try_get("owner_planner").map_err(map_sqlx)?;
        let co_planners: Vec<String> = serde_json::from_str(
            task.try_get::<String, _>("co_planners")
                .map_err(map_sqlx)?
                .as_str(),
        )
        .map_err(|_| DomainError::Internal("invalid stored co_planners".into()))?;
        check_can_manage_task(actor, owner.as_deref(), &co_planners, false)?;
        if status == "RESOLVED" {
            tx.commit().await.map_err(map_sqlx)?;
            return Ok(ResolveFailureAggregateResult {
                aggregate_id,
                status,
                reason: reason.to_string(),
                resumed_node_ids: Vec::new(),
                skipped_manual_pause_ids: Vec::new(),
            });
        }
        let origin = format!("AUTO_FAILURE_AGGREGATE_{aggregate_id}");
        let mut resumed = Vec::new();
        let mut skipped = Vec::new();
        for node in locked_nodes {
            let node_id: String = node.try_get("node_id").map_err(map_sqlx)?;
            let paused_now: i32 = node.try_get("dispatch_paused").map_err(map_sqlx)?;
            let node_origin: String = node.try_get("dispatch_pause_origin").map_err(map_sqlx)?;
            if paused_now != 0 && node_origin == origin {
                sqlx::query("UPDATE nodes SET dispatch_paused=0, pause_reason='', pause_category='', dispatch_pause_origin='' WHERE node_id=$1")
                    .bind(&node_id).execute(&mut *tx).await.map_err(map_sqlx)?;
                sqlx::query("INSERT INTO dispatch_events(node_id,actor,paused,category,reason,created_at) VALUES($1,$2,0,'MANUAL',$3,$4)")
                    .bind(&node_id).bind(actor.member_id.as_deref().unwrap_or(&actor.role))
                    .bind(format!("Resolved failure aggregate {aggregate_id}: {reason}").chars().take(512).collect::<String>())
                    .bind(now).execute(&mut *tx).await.map_err(map_sqlx)?;
                resumed.push(node_id);
            } else if paused_now != 0 {
                skipped.push(node_id);
            }
        }
        sqlx::query("UPDATE failure_aggregates SET status='RESOLVED', paused_node_ids='[]', resolved_at=$1, resolution_reason=$2, updated_at=$1 WHERE aggregate_id=$3")
            .bind(now).bind(reason).bind(aggregate_id).execute(&mut *tx).await.map_err(map_sqlx)?;
        tx.commit().await.map_err(map_sqlx)?;
        Ok(ResolveFailureAggregateResult {
            aggregate_id,
            status: "RESOLVED".into(),
            reason: reason.into(),
            resumed_node_ids: resumed,
            skipped_manual_pause_ids: skipped,
        })
    }

    async fn node_task_id(&self, node_id: &str) -> Result<Option<String>, DomainError> {
        let mut tx = self
            .pool
            .begin_read_only()
            .await
            .map_err(DataError::into_domain)?;
        let row = sqlx::query("SELECT task_id FROM nodes WHERE node_id = $1")
            .bind(node_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(map_sqlx)?;
        tx.commit().await.map_err(map_sqlx)?;
        row.map(|r| r.try_get("task_id").map_err(map_sqlx))
            .transpose()
    }

    async fn reject_replan_proposal(
        &self,
        actor: &PlannerActor,
        proposal_id: &str,
        reviewer: &str,
        review_note: &str,
        now: f64,
    ) -> Result<RejectReplanProposalResult, DomainError> {
        let mut tx = self
            .pool
            .begin_read_write()
            .await
            .map_err(DataError::into_domain)?;
        // Global lock order `nodes -> tasks -> replan_proposals`:
        // resolve `task_id` unlocked, lock `tasks` FOR SHARE and authorize,
        // then lock `replan_proposals` FOR UPDATE so concurrent approve/replan
        // and reject never invert lock order (`40P01`).
        let task_id: Option<String> =
            sqlx::query_scalar("SELECT task_id FROM replan_proposals WHERE proposal_id = $1")
                .bind(proposal_id)
                .fetch_optional(&mut *tx)
                .await
                .map_err(map_sqlx)?;
        let Some(task_id) = task_id else {
            return Err(DomainError::NotFound(proposal_id.to_string()));
        };
        let task_row = sqlx::query(
            "SELECT task_id, owner_planner, co_planners FROM tasks WHERE task_id = $1 FOR SHARE",
        )
        .bind(&task_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(map_sqlx)?
        .ok_or_else(|| DomainError::NotFound(task_id.clone()))?;
        let owner: Option<String> = task_row.try_get("owner_planner").map_err(map_sqlx)?;
        let co_raw: String = task_row.try_get("co_planners").map_err(map_sqlx)?;
        check_can_manage_task(actor, owner.as_deref(), &decode_str_list(&co_raw)?, false)?;

        let row = sqlx::query(
            "SELECT p.proposal_id, p.task_id, p.target_node_id, p.status, p.proposer_member \
             FROM replan_proposals p \
             WHERE p.proposal_id = $1 FOR UPDATE OF p",
        )
        .bind(proposal_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(map_sqlx)?;
        let Some(row) = row else {
            return Err(DomainError::NotFound(proposal_id.to_string()));
        };

        actor.check_independent_review(row.try_get("proposer_member").map_err(map_sqlx)?)?;
        let status: String = row.try_get("status").map_err(map_sqlx)?;
        if status != "PENDING" {
            return Err(DomainError::Conflict(format!(
                "replan proposal is no longer pending (current status: {status})"
            )));
        }

        sqlx::query(
            "UPDATE replan_proposals \
             SET status = 'REJECTED', reviewed_by = $1, review_note = $2, reviewed_at = $3 \
             WHERE proposal_id = $4",
        )
        .bind(reviewer)
        .bind(review_note)
        .bind(now)
        .bind(proposal_id)
        .execute(&mut *tx)
        .await
        .map_err(map_sqlx)?;

        let res = RejectReplanProposalResult {
            proposal_id: row.try_get("proposal_id").map_err(map_sqlx)?,
            task_id: row.try_get("task_id").map_err(map_sqlx)?,
            target_node_id: row.try_get("target_node_id").map_err(map_sqlx)?,
            status: "REJECTED".into(),
            reviewed_by: reviewer.to_string(),
            review_note: review_note.to_string(),
            reviewed_at: now,
        };
        tx.commit().await.map_err(map_sqlx)?;
        Ok(res)
    }

    async fn insert_replan_proposal(
        &self,
        req: &ProposeReplanRequest,
    ) -> Result<serde_json::Value, DomainError> {
        replanning::proposals::insert_replan_proposal(self, req).await
    }

    async fn get_replan_proposal(
        &self,
        proposal_id: &str,
    ) -> Result<Option<ReplanProposalDetail>, DomainError> {
        replanning::proposals::get_replan_proposal(self, proposal_id).await
    }

    async fn list_replan_proposals_detail(
        &self,
        task_id: &str,
        status: Option<&str>,
    ) -> Result<Vec<ReplanProposalDetail>, DomainError> {
        replanning::proposals::list_replan_proposals_detail(self, task_id, status).await
    }

    async fn authorize_task_management(
        &self,
        actor: &PlannerActor,
        task_id: &str,
    ) -> Result<(), DomainError> {
        replanning::proposals::authorize_task_management(self, actor, task_id).await
    }

    async fn apply_replan_decomposition(
        &self,
        actor: &PlannerActor,
        req: &ApplyReplanDecompositionRequest,
    ) -> Result<serde_json::Value, DomainError> {
        self.apply_replan_decomposition_with_operation(actor, req, None)
            .await
    }

    async fn replay_replan_decomposition(
        &self,
        actor: &PlannerActor,
        node_id: &str,
        operation: &ReplanOperation,
    ) -> Result<Option<serde_json::Value>, DomainError> {
        replanning::apply::replay_replan_decomposition(self, actor, node_id, operation).await
    }

    async fn apply_replan_decomposition_with_operation(
        &self,
        actor: &PlannerActor,
        req: &ApplyReplanDecompositionRequest,
        operation: Option<&ReplanOperation>,
    ) -> Result<serde_json::Value, DomainError> {
        replanning::apply::apply_replan_decomposition(self, actor, req, operation).await
    }

    async fn supersede_stale_replan_proposal(
        &self,
        actor: &PlannerActor,
        proposal_id: &str,
    ) -> Result<bool, DomainError> {
        replanning::dag::supersede_stale_replan_proposal(self, actor, proposal_id).await
    }
}

#[cfg(test)]
mod tests;
