//! Phase 4 Slice 2 PostgreSQL 16 repositories for `runtime_settings` (#336) and
//! Planner control-plane write operations.
//!
//! Uses only `sqlx = "0.8"` via `PgPoolHandle`, enforces task ownership & partial-field
//! merges atomically inside `FOR UPDATE` write transactions (zero TOCTOU / zero N+1),
//! and locks multi-node mutations in ascending `node_id` order (`ORDER BY node_id ASC FOR UPDATE`).

use super::PgRepositories;
use crate::DataError;
use async_trait::async_trait;
use pm_domain::*;
use sqlx::{PgConnection, Row};
use std::collections::BTreeMap;

// ---------------------------------------------------------------------------
// Repository traits
// ---------------------------------------------------------------------------

/// Single canonical optimistic-CAS repository for PG 16 `runtime_settings(name, value, version)` (#336).
#[async_trait]
pub trait RuntimeSettingsRepository: Send + Sync {
    async fn read_runtime_setting(
        &self,
        name: &str,
    ) -> Result<Option<RuntimeSettingRecord>, DataError>;

    async fn read_runtime_settings(
        &self,
        names: &[&str],
    ) -> Result<BTreeMap<String, RuntimeSettingRecord>, DataError>;

    /// Optimistic CAS write matching `proofmesh/goldbach_policy.py::save_setting`:
    /// - `expected_version == 0`: inserts with `version = 1` (`ON CONFLICT DO NOTHING`)
    /// - `expected_version > 0`: updates where `name = $2 AND version = $3`, bumping `version`
    /// - returns `DataError::Conflict` if `rows_affected != 1`.
    async fn save_runtime_setting_cas(
        &self,
        name: &str,
        expected_version: i64,
        value_json: &str,
    ) -> Result<RuntimeSettingRecord, DataError>;
}

/// Planner write control-plane repository and its gateway catalogue projection.
///
/// Every mutating method verifies task ownership (`check_can_manage_task`) and merges partial
/// updates atomically inside the same `FOR UPDATE` write transaction, returning `DomainError`
/// directly so 403/400/404/409/503 semantics are preserved without cross-transaction TOCTOU.
#[async_trait]
pub trait PlannerWriteRepository: Send + Sync {
    /// Apply the planner-owned, version-fenced node replan transaction.
    async fn replan_node(
        &self,
        actor: &PlannerActor,
        args: &serde_json::Value,
        now: f64,
    ) -> Result<serde_json::Value, DomainError>;

    /// Review a count counterexample attached to the current node version.
    async fn review_count_counterexample(
        &self,
        actor: &PlannerActor,
        args: &serde_json::Value,
        now: f64,
    ) -> Result<serde_json::Value, DomainError>;

    async fn goldbach_catalogue(&self) -> Result<GoldbachCatalogue, DomainError>;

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
}

// ---------------------------------------------------------------------------
// RuntimeSettingsRepository for PgRepositories
// ---------------------------------------------------------------------------

#[async_trait]
impl RuntimeSettingsRepository for PgRepositories {
    async fn read_runtime_setting(
        &self,
        name: &str,
    ) -> Result<Option<RuntimeSettingRecord>, DataError> {
        let mut tx = self.pool.begin_read_only().await?;
        let row = sqlx::query("SELECT name, value, version FROM runtime_settings WHERE name = $1")
            .bind(name)
            .fetch_optional(&mut *tx)
            .await?;
        tx.commit().await?;
        row.map(|r| {
            Ok(RuntimeSettingRecord {
                name: r.try_get("name")?,
                value_json: r.try_get("value")?,
                version: r.try_get("version")?,
            })
        })
        .transpose()
    }

    async fn read_runtime_settings(
        &self,
        names: &[&str],
    ) -> Result<BTreeMap<String, RuntimeSettingRecord>, DataError> {
        if names.is_empty() {
            return Ok(BTreeMap::new());
        }
        let owned: Vec<String> = names.iter().map(|s| (*s).to_string()).collect();
        let mut tx = self.pool.begin_read_only().await?;
        let rows =
            sqlx::query("SELECT name, value, version FROM runtime_settings WHERE name = ANY($1)")
                .bind(&owned)
                .fetch_all(&mut *tx)
                .await?;
        tx.commit().await?;
        let mut out = BTreeMap::new();
        for r in rows {
            let rec = RuntimeSettingRecord {
                name: r.try_get("name")?,
                value_json: r.try_get("value")?,
                version: r.try_get("version")?,
            };
            out.insert(rec.name.clone(), rec);
        }
        Ok(out)
    }

    async fn save_runtime_setting_cas(
        &self,
        name: &str,
        expected_version: i64,
        value_json: &str,
    ) -> Result<RuntimeSettingRecord, DataError> {
        let mut tx = self.pool.begin_read_write().await?;
        let row = if expected_version > 0 {
            sqlx::query(
                "UPDATE runtime_settings SET value = $1, version = version + 1 \
                 WHERE name = $2 AND version = $3 \
                 RETURNING name, value, version",
            )
            .bind(value_json)
            .bind(name)
            .bind(expected_version)
            .fetch_optional(&mut *tx)
            .await?
        } else {
            sqlx::query(
                "INSERT INTO runtime_settings(name, value, version) VALUES($1, $2, 1) \
                 ON CONFLICT(name) DO NOTHING \
                 RETURNING name, value, version",
            )
            .bind(name)
            .bind(value_json)
            .fetch_optional(&mut *tx)
            .await?
        };
        let Some(row) = row else {
            return Err(DataError::Conflict("配置已更新，请重新载入后再保存".into()));
        };
        let rec = RuntimeSettingRecord {
            name: row.try_get("name")?,
            value_json: row.try_get("value")?,
            version: row.try_get("version")?,
        };
        tx.commit().await?;
        Ok(rec)
    }
}

// ---------------------------------------------------------------------------
// Helpers for PlannerWriteRepository
// ---------------------------------------------------------------------------

fn map_sqlx(err: sqlx::Error) -> DomainError {
    DataError::from(err).into_domain()
}

fn decode_str_list(raw: &str) -> Result<Vec<String>, DomainError> {
    serde_json::from_str::<Vec<String>>(raw)
        .map_err(|e| DomainError::Internal(format!("invalid JSON string array: {e}")))
}

// Lock all target nodes (or the proposal) before tasks. FOR SHARE allows
// concurrent writes on unrelated nodes but conflicts with membership updates.
// Read the policy under this lock, including after waiting for a revocation.
async fn authorize_locked_targets(
    tx: &mut PgConnection,
    actor: &PlannerActor,
    targets: &[sqlx::postgres::PgRow],
) -> Result<(), DomainError> {
    let mut task_ids = targets
        .iter()
        .map(|row| row.try_get::<String, _>("task_id"))
        .collect::<Result<Vec<_>, _>>()
        .map_err(map_sqlx)?;
    task_ids.sort();
    task_ids.dedup();
    let tasks = sqlx::query(
        "SELECT owner_planner, co_planners FROM tasks
         WHERE task_id = ANY($1) ORDER BY task_id FOR SHARE",
    )
    .bind(&task_ids)
    .fetch_all(&mut *tx)
    .await
    .map_err(map_sqlx)?;
    if tasks.len() != task_ids.len() {
        return Err(DomainError::NotFound(
            "missing task for planner write".into(),
        ));
    }
    for task in tasks {
        let owner: Option<String> = task.try_get("owner_planner").map_err(map_sqlx)?;
        let co_raw: String = task.try_get("co_planners").map_err(map_sqlx)?;
        let co_planners = decode_str_list(&co_raw)?;
        check_can_manage_task(actor, owner.as_deref(), &co_planners, false)?;
    }
    Ok(())
}

fn decode_task_metadata(r: &sqlx::postgres::PgRow) -> Result<TaskPolicyMetadata, DomainError> {
    let co_raw: String = r.try_get("co_planners").map_err(map_sqlx)?;
    let tags_raw: String = r.try_get("tags").map_err(map_sqlx)?;
    Ok(TaskPolicyMetadata {
        task_id: r.try_get("task_id").map_err(map_sqlx)?,
        module_name: r.try_get("module_name").map_err(map_sqlx)?,
        status: r.try_get("status").map_err(map_sqlx)?,
        backend: r.try_get("backend").map_err(map_sqlx)?,
        owner_planner: r.try_get("owner_planner").map_err(map_sqlx)?,
        co_planners: decode_str_list(&co_raw)?,
        priority: r.try_get("priority").map_err(map_sqlx)?,
        tags: decode_str_list(&tags_raw)?,
        dispatch_enabled: r.try_get::<i32, _>("dispatch_enabled").map_err(map_sqlx)? != 0,
    })
}

/// Mirror `proofmesh/service.py::release_session` (`outcome = 'FORCE_RELEASED'`).
async fn force_release_node_session_tx(
    tx: &mut PgConnection,
    node_id: &str,
    lease_epoch: i32,
    now: f64,
) -> Result<(), DomainError> {
    sqlx::query(
        "UPDATE contribution_sessions \
         SET outcome = 'FORCE_RELEASED', ended_at = $1, \
             active_seconds = GREATEST(0.0, last_activity_at - started_at) \
         WHERE node_id = $2 AND lease_epoch = $3 AND outcome = 'ACTIVE'",
    )
    .bind(now)
    .bind(node_id)
    .bind(lease_epoch)
    .execute(&mut *tx)
    .await
    .map_err(map_sqlx)?;
    sqlx::query(
        "UPDATE nodes SET status = 'OPEN', claimed_by = NULL, lease_expires_at = NULL \
         WHERE node_id = $1",
    )
    .bind(node_id)
    .execute(&mut *tx)
    .await
    .map_err(map_sqlx)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// PlannerWriteRepository for PgRepositories
// ---------------------------------------------------------------------------

#[async_trait]
impl PlannerWriteRepository for PgRepositories {
    async fn replan_node(
        &self,
        actor: &PlannerActor,
        args: &serde_json::Value,
        now: f64,
    ) -> Result<serde_json::Value, DomainError> {
        let node_id = args
            .get("node_id")
            .and_then(|v| v.as_str())
            .filter(|v| !v.trim().is_empty())
            .ok_or_else(|| DomainError::BadRequest("node_id is required".into()))?;
        let mut tx = self
            .pool
            .begin_read_write()
            .await
            .map_err(DataError::into_domain)?;
        // Collect and lock target + all descendants in strictly ascending node_id
        // order BEFORE locking the task row (preserving the global nodes -> tasks
        // lock hierarchy and preventing AB-BA deadlocks).
        let subtree_ids: Vec<String> = sqlx::query_scalar(
            "WITH RECURSIVE descendants AS (
                 SELECT node_id FROM nodes WHERE node_id = $1
                 UNION
                 SELECT n.node_id FROM nodes n JOIN descendants d ON n.parent_node_id = d.node_id
             )
             SELECT node_id FROM nodes
             WHERE node_id IN (SELECT node_id FROM descendants)
             ORDER BY node_id ASC
             FOR UPDATE",
        )
        .bind(node_id)
        .fetch_all(&mut *tx)
        .await
        .map_err(map_sqlx)?;
        // A concurrent decomposition could have committed while we waited for
        // the parent. Abort instead of extending the lock set out of order.
        let grew: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM nodes WHERE parent_node_id = ANY($1) AND NOT (node_id = ANY($1)))")
            .bind(&subtree_ids).fetch_one(&mut *tx).await.map_err(map_sqlx)?;
        if subtree_ids.is_empty() {
            return Err(DomainError::NotFound(node_id.into()));
        }
        if grew || !subtree_ids.iter().any(|id| id == node_id) {
            return Err(DomainError::Conflict(
                "replan subtree changed or missing".into(),
            ));
        }
        let target = sqlx::query(
            "SELECT task_id, status, version, replan_count, parent_node_id
             FROM nodes
             WHERE node_id = $1",
        )
        .bind(node_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(map_sqlx)?
        .ok_or_else(|| DomainError::NotFound(node_id.into()))?;
        let task_id: String = target.try_get("task_id").map_err(map_sqlx)?;
        let status: String = target.try_get("status").map_err(map_sqlx)?;
        let version: i32 = target.try_get("version").map_err(map_sqlx)?;
        let replan_count: i32 = target.try_get("replan_count").map_err(map_sqlx)?;
        let parent: Option<String> = target.try_get("parent_node_id").map_err(map_sqlx)?;

        let descendant_ids: Vec<String> = subtree_ids
            .iter()
            .filter(|id| id.as_str() != node_id)
            .cloned()
            .collect();

        let task_row = sqlx::query(
            "SELECT owner_planner, co_planners FROM tasks WHERE task_id = $1 FOR NO KEY UPDATE",
        )
        .bind(&task_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(map_sqlx)?
        .ok_or_else(|| DomainError::NotFound(task_id.clone()))?;
        let owner: Option<String> = task_row.try_get("owner_planner").map_err(map_sqlx)?;
        let co_raw: String = task_row.try_get("co_planners").map_err(map_sqlx)?;
        check_can_manage_task(actor, owner.as_deref(), &decode_str_list(&co_raw)?, false)?;
        if status == "PRUNED" {
            return Err(DomainError::Conflict("cannot replan a pruned node".into()));
        }
        if replan_count >= 5 {
            return Err(DomainError::Conflict("node replan limit reached".into()));
        }
        let has_unsupported_payload = args.get("proof_body").is_some_and(|v| !v.is_null())
            || args.get("child_specs").is_some_and(|v| !v.is_null())
            || args.get("glue_proof").is_some_and(|v| !v.is_null());
        if has_unsupported_payload {
            return Err(DomainError::ServiceUnavailable(
                "native replan proof and decomposition verification requires the upstream Lean verifier".into(),
            ));
        }
        if args.get("new_statement").is_some_and(|v| !v.is_null()) {
            if parent.is_none() {
                return Err(DomainError::BadRequest(
                    "the root statement is frozen and cannot be changed".into(),
                ));
            }
            return Err(DomainError::ServiceUnavailable(
                "native statement changes require upstream Lean revalidation".into(),
            ));
        }

        // Close any active contribution sessions on the target node and all pruned descendants.
        sqlx::query(
            "UPDATE contribution_sessions
             SET outcome = 'FORCE_RELEASED', ended_at = $1,
                 active_seconds = GREATEST(0.0, last_activity_at - started_at)
             WHERE node_id = ANY($2) AND outcome = 'ACTIVE'",
        )
        .bind(now)
        .bind(&subtree_ids)
        .execute(&mut *tx)
        .await
        .map_err(map_sqlx)?;

        // Remove outgoing shared-child edges so the replanned node does not stay
        // permanently blocked by HAS_ACTIVE_CHILD.
        sqlx::query("DELETE FROM node_edges WHERE parent_id = ANY($1)")
            .bind(&subtree_ids)
            .execute(&mut *tx)
            .await
            .map_err(map_sqlx)?;

        if !descendant_ids.is_empty() {
            sqlx::query(
                "UPDATE nodes SET status='PRUNED',claimed_by=NULL,lease_expires_at=NULL
                 WHERE node_id = ANY($1) AND status <> 'PRUNED'",
            )
            .bind(&descendant_ids)
            .execute(&mut *tx)
            .await
            .map_err(map_sqlx)?;
        }
        let updated = sqlx::query(
            "UPDATE nodes SET version=version+1,replan_count=replan_count+1,status='OPEN',
                    claimed_by=NULL,lease_expires_at=NULL,glue_proof=NULL,glue_helpers='',
                    verified_body=NULL,verified_helpers='',draft_checkpoint=NULL,
                    first_false_family=NULL,first_false_version=NULL
             WHERE node_id=$1 AND version=$2
             RETURNING version",
        )
        .bind(node_id)
        .bind(version)
        .fetch_one(&mut *tx)
        .await
        .map_err(map_sqlx)?;
        sqlx::query("UPDATE tasks SET merged_source=NULL,merge_error=NULL WHERE task_id=$1")
            .bind(&task_id)
            .execute(&mut *tx)
            .await
            .map_err(map_sqlx)?;
        tx.commit().await.map_err(map_sqlx)?;
        Ok(
            serde_json::json!({"node_id": node_id, "version": updated.try_get::<i32,_>("version").map_err(map_sqlx)?, "status": "OPEN", "replanned_at": now}),
        )
    }

    async fn review_count_counterexample(
        &self,
        actor: &PlannerActor,
        args: &serde_json::Value,
        now: f64,
    ) -> Result<serde_json::Value, DomainError> {
        let node_id = args
            .get("node_id")
            .and_then(|v| v.as_str())
            .filter(|v| !v.trim().is_empty())
            .ok_or_else(|| DomainError::BadRequest("node_id is required".into()))?;
        let failure_id = args
            .get("failure_id")
            .and_then(|v| v.as_i64())
            .filter(|v| *v > 0)
            .ok_or_else(|| {
                DomainError::BadRequest("failure_id must be a positive integer".into())
            })?;
        let decision = args
            .get("decision")
            .and_then(|v| v.as_str())
            .ok_or_else(|| DomainError::BadRequest("decision is required".into()))?;
        if !matches!(decision, "confirm" | "dismiss") {
            return Err(DomainError::BadRequest(
                "decision must be confirm or dismiss".into(),
            ));
        }
        let note = args
            .get("review_note")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|v| !v.is_empty() && v.len() <= 2048)
            .ok_or_else(|| {
                DomainError::BadRequest(
                    "review_note must be non-empty and at most 2048 bytes".into(),
                )
            })?;
        let reviewer = actor.member_id.as_deref().unwrap_or(actor.role.as_str());
        let mut tx = self
            .pool
            .begin_read_write()
            .await
            .map_err(DataError::into_domain)?;
        let node =
            sqlx::query("SELECT task_id,version,status FROM nodes WHERE node_id=$1 FOR UPDATE")
                .bind(node_id)
                .fetch_optional(&mut *tx)
                .await
                .map_err(map_sqlx)?
                .ok_or_else(|| DomainError::NotFound(node_id.into()))?;
        authorize_locked_targets(&mut tx, actor, std::slice::from_ref(&node)).await?;
        let version: i32 = node.try_get("version").map_err(map_sqlx)?;
        let status: String = node.try_get("status").map_err(map_sqlx)?;
        let raw: String = sqlx::query_scalar("SELECT count_counterexample FROM negative_cache WHERE id=$1 AND node_id=$2 AND version=$3 AND count_counterexample IS NOT NULL FOR UPDATE")
            .bind(failure_id).bind(node_id).bind(version).fetch_optional(&mut *tx).await.map_err(map_sqlx)?
            .ok_or_else(|| DomainError::Conflict("counterexample is not for the current active node version".into()))?;
        let mut evidence: serde_json::Value = serde_json::from_str(&raw)
            .map_err(|e| DomainError::Internal(format!("invalid counterexample: {e}")))?;
        let disposition = if decision == "confirm" {
            "CONFIRMED"
        } else {
            "DISMISSED"
        };
        let was_pending = {
            let prior = evidence
                .get("disposition")
                .and_then(|v| v.as_str())
                .unwrap_or("PENDING");
            if prior != "PENDING" && prior != disposition {
                return Err(DomainError::Conflict(
                    "counterexample was already reviewed".into(),
                ));
            }
            prior == "PENDING"
        };
        if was_pending && decision == "confirm" {
            if !matches!(status.as_str(), "OPEN" | "LEASED" | "NEEDS_REPLAN") {
                return Err(DomainError::Conflict(
                    "confirmation requires an unresolved leaf".into(),
                ));
            }
            if status == "LEASED" {
                sqlx::query(
                    "UPDATE contribution_sessions
                     SET outcome = 'FORCE_RELEASED', ended_at = $1,
                         active_seconds = GREATEST(0.0, last_activity_at - started_at)
                     WHERE node_id = $2 AND outcome = 'ACTIVE'",
                )
                .bind(now)
                .bind(node_id)
                .execute(&mut *tx)
                .await
                .map_err(map_sqlx)?;
            }
            sqlx::query("UPDATE nodes SET status='NEEDS_REPLAN',claimed_by=NULL,lease_expires_at=NULL WHERE node_id=$1").bind(node_id).execute(&mut *tx).await.map_err(map_sqlx)?;
        }
        if was_pending {
            evidence["disposition"] = serde_json::json!(disposition);
            evidence["review_note"] = serde_json::json!(note);
            evidence["reviewed_by"] = serde_json::json!(reviewer);
            evidence["reviewed_at"] = serde_json::json!(now);
            sqlx::query("UPDATE negative_cache SET count_counterexample=$1 WHERE id=$2")
                .bind(evidence.to_string())
                .bind(failure_id)
                .execute(&mut *tx)
                .await
                .map_err(map_sqlx)?;
        }
        tx.commit().await.map_err(map_sqlx)?;
        let resulting_status = if was_pending && decision == "confirm" {
            "NEEDS_REPLAN"
        } else {
            status.as_str()
        };
        Ok(
            serde_json::json!({"node_id":node_id,"version":version,"failure_id":failure_id,"disposition":disposition,"status":resulting_status}),
        )
    }

    async fn goldbach_catalogue(&self) -> Result<GoldbachCatalogue, DomainError> {
        let mut tx = self
            .pool
            .begin_read_only()
            .await
            .map_err(DataError::into_domain)?;
        let rows = sqlx::query(
            "SELECT t.task_id, n.node_id, t.dispatch_enabled, t.priority, t.tags
             FROM tasks t JOIN nodes n USING (task_id)
             WHERE t.task_id LIKE 'L-%' AND n.parent_node_id IS NULL",
        )
        .fetch_all(&mut *tx)
        .await
        .map_err(map_sqlx)?;
        tx.commit().await.map_err(map_sqlx)?;
        rows.iter()
            .map(|row| {
                let entry = GoldbachCatalogueEntry::from_task(
                    row.try_get("node_id").map_err(map_sqlx)?,
                    row.try_get::<i32, _>("dispatch_enabled")
                        .map_err(map_sqlx)?
                        != 0,
                    row.try_get("priority").map_err(map_sqlx)?,
                    decode_str_list(row.try_get("tags").map_err(map_sqlx)?)?,
                );
                Ok((row.try_get("task_id").map_err(map_sqlx)?, entry))
            })
            .collect()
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
                       co_planners, priority, tags, dispatch_enabled",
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
                    co_planners, priority, tags, dispatch_enabled \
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
            let current_non_pause: Vec<String> = current
                .tags
                .iter()
                .filter(|t| t.as_str() != CATALOGUE_PAUSE_TAG)
                .cloned()
                .collect();
            if &current_non_pause != expected_tags {
                return Err(DomainError::Conflict(
                    "task tags changed during catalogue sync".into(),
                ));
            }
        }

        if let Some(priority) = params.priority {
            current.priority = priority;
        }
        if params.tags.is_some() || params.catalogue_paused.is_some() {
            let resuming = params.catalogue_paused == Some(false)
                && current.tags.iter().any(|tag| tag == CATALOGUE_PAUSE_TAG);
            current.tags = compute_updated_task_tags(
                &params.actor.role,
                &params.task_id,
                &current.tags,
                params.tags.as_deref(),
                params.catalogue_paused,
            )?;
            if resuming {
                crate::task_breaker::acknowledge_task_failures(&mut tx, &params.task_id)
                    .await
                    .map_err(DataError::into_domain)?;
            }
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
             SET priority = $1, tags = $2, co_planners = $3, dispatch_enabled = $4, owner_planner = $5 \
             WHERE task_id = $6 \
             RETURNING task_id, module_name, status, backend, owner_planner, \
                       co_planners, priority, tags, dispatch_enabled",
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
    ) -> Result<SetNodeGuidanceResult, DomainError> {
        let mut tx = self
            .pool
            .begin_read_write()
            .await
            .map_err(DataError::into_domain)?;
        let row = sqlx::query(
            "SELECT n.task_id \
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
        let mut tx = self
            .pool
            .begin_read_write()
            .await
            .map_err(DataError::into_domain)?;
        // Deduplicate & lock in ascending node_id order to prevent AB-BA deadlocks and N+1 queries.
        let mut sorted_ids = params.node_ids.clone();
        sorted_ids.sort();
        sorted_ids.dedup();
        let rows = sqlx::query(
            "SELECT n.node_id, n.status, n.lease_epoch, n.task_id \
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
            let status: String = r.try_get("status").map_err(map_sqlx)?;
            let lease_epoch: i32 = r.try_get("lease_epoch").map_err(map_sqlx)?;
            if params.paused && params.force_release && status == "LEASED" {
                force_release_node_session_tx(&mut tx, &nid, lease_epoch, params.now).await?;
                released.push(nid.clone());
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
        now: f64,
    ) -> Result<ForceReleaseNodeResult, DomainError> {
        let mut tx = self
            .pool
            .begin_read_write()
            .await
            .map_err(DataError::into_domain)?;
        let row = sqlx::query(
            "SELECT n.status, n.lease_epoch, n.task_id \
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

        let status: String = row.try_get("status").map_err(map_sqlx)?;
        if status != "LEASED" {
            return Err(DomainError::BadRequest("node is not leased".into()));
        }
        let lease_epoch: i32 = row.try_get("lease_epoch").map_err(map_sqlx)?;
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
        let task = sqlx::query("SELECT owner_planner, co_planners FROM tasks WHERE task_id=$1")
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
        let status: String = row.try_get("status").map_err(map_sqlx)?;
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
        let paused: Vec<String> = serde_json::from_str(
            row.try_get::<String, _>("paused_node_ids")
                .map_err(map_sqlx)?
                .as_str(),
        )
        .map_err(|_| DomainError::Internal("invalid stored paused_node_ids".into()))?;
        let origin = format!("AUTO_FAILURE_AGGREGATE_{aggregate_id}");
        let mut resumed = Vec::new();
        let mut skipped = Vec::new();
        for node_id in paused {
            let node = sqlx::query(
                "SELECT dispatch_paused, dispatch_pause_origin FROM nodes WHERE node_id=$1 FOR UPDATE",
            )
            .bind(&node_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(map_sqlx)?;
            let Some(node) = node else { continue };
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
        let row = sqlx::query(
            "SELECT p.proposal_id, p.task_id, p.target_node_id, p.status \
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
        authorize_locked_targets(&mut tx, actor, std::slice::from_ref(&row)).await?;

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
}
