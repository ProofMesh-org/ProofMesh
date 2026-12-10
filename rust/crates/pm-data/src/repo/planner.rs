//! Phase 4 Slice 2 PostgreSQL 16 repositories for `runtime_settings` (#336) and
//! Planner control-plane write operations.
//!
//! Uses only `sqlx = "0.8"` via `PgPoolHandle`, respects Python single-source-of-truth DDL,
//! and locks multi-node mutations in ascending `node_id` order (`SELECT ... FOR UPDATE`).

use super::PgRepositories;
use crate::DataError;
use async_trait::async_trait;
use pm_domain::*;
use sqlx::{PgConnection, Row};
use std::collections::BTreeMap;

// ---------------------------------------------------------------------------
// Repository traits
// ---------------------------------------------------------------------------

/// Optimistic-CAS repository for the PG 16 `runtime_settings(name, value, version)` table (#336).
#[async_trait]
pub trait PgRuntimeSettingsRepository: Send + Sync {
    async fn read_runtime_setting(
        &self,
        name: &str,
    ) -> Result<Option<PgRuntimeSettingRecord>, DataError>;

    async fn read_runtime_settings(
        &self,
        names: &[&str],
    ) -> Result<BTreeMap<String, PgRuntimeSettingRecord>, DataError>;

    /// Optimistic CAS write matching `proofmesh/goldbach_policy.py::save_setting`:
    /// - `expected_version == 0`: inserts with `version = 1` (`ON CONFLICT DO NOTHING`)
    /// - `expected_version > 0`: updates where `name = $2 AND version = $3`, bumping `version`
    /// - returns `DataError::Conflict` if `rows_affected != 1`.
    async fn save_runtime_setting_cas(
        &self,
        name: &str,
        expected_version: i64,
        value_json: &str,
    ) -> Result<PgRuntimeSettingRecord, DataError>;
}

/// Planner write control-plane repository (task creation, policy updates, node routing/guidance/
/// dispatch pause, force release, and replan proposal rejection).
#[async_trait]
pub trait PlannerWriteRepository: Send + Sync {
    async fn get_task_ownership(
        &self,
        task_id: &str,
    ) -> Result<Option<TaskOwnershipRecord>, DataError>;

    async fn get_node_ownership(
        &self,
        node_id: &str,
    ) -> Result<Option<NodeOwnershipRecord>, DataError>;

    async fn create_root_task(
        &self,
        params: &CreateTaskDbParams,
    ) -> Result<TaskPolicyMetadata, DataError>;

    async fn update_task_policy(
        &self,
        params: &UpdateTaskPolicyDbParams,
    ) -> Result<TaskPolicyMetadata, DataError>;

    async fn set_node_guidance(
        &self,
        node_id: &str,
        guidance: &str,
    ) -> Result<SetNodeGuidanceResult, DataError>;

    async fn set_node_routing(
        &self,
        params: &SetNodeRoutingDbParams,
    ) -> Result<SetNodeRoutingResult, DataError>;

    async fn set_node_dispatch(
        &self,
        params: &SetNodeDispatchDbParams,
    ) -> Result<SetNodeDispatchResult, DataError>;

    async fn force_release_node(
        &self,
        node_id: &str,
        reason: &str,
        now: f64,
    ) -> Result<ForceReleaseNodeResult, DataError>;

    async fn reject_replan_proposal(
        &self,
        proposal_id: &str,
        reviewer: &str,
        review_note: &str,
        now: f64,
    ) -> Result<RejectReplanProposalResult, DataError>;
}

// ---------------------------------------------------------------------------
// PgRuntimeSettingsRepository for PgRepositories
// ---------------------------------------------------------------------------

#[async_trait]
impl PgRuntimeSettingsRepository for PgRepositories {
    async fn read_runtime_setting(
        &self,
        name: &str,
    ) -> Result<Option<PgRuntimeSettingRecord>, DataError> {
        let mut tx = self.pool.begin_read_only().await?;
        let row = sqlx::query("SELECT name, value, version FROM runtime_settings WHERE name = $1")
            .bind(name)
            .fetch_optional(&mut *tx)
            .await?;
        tx.commit().await?;
        row.map(|r| {
            Ok(PgRuntimeSettingRecord {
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
    ) -> Result<BTreeMap<String, PgRuntimeSettingRecord>, DataError> {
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
            let rec = PgRuntimeSettingRecord {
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
    ) -> Result<PgRuntimeSettingRecord, DataError> {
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
        let rec = PgRuntimeSettingRecord {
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

fn decode_str_list(raw: &str) -> Result<Vec<String>, DataError> {
    serde_json::from_str::<Vec<String>>(raw)
        .map_err(|e| DataError::Decode(format!("invalid JSON string array: {e}")))
}

fn decode_task_metadata(r: &sqlx::postgres::PgRow) -> Result<TaskPolicyMetadata, DataError> {
    let co_raw: String = r.try_get("co_planners")?;
    let tags_raw: String = r.try_get("tags")?;
    Ok(TaskPolicyMetadata {
        task_id: r.try_get("task_id")?,
        module_name: r.try_get("module_name")?,
        status: r.try_get("status")?,
        backend: r.try_get("backend")?,
        owner_planner: r.try_get("owner_planner")?,
        co_planners: decode_str_list(&co_raw)?,
        priority: r.try_get("priority")?,
        tags: decode_str_list(&tags_raw)?,
        dispatch_enabled: r.try_get::<i32, _>("dispatch_enabled")? != 0,
    })
}

async fn release_node_session_tx(
    tx: &mut PgConnection,
    node_id: &str,
    lease_epoch: i32,
    now: f64,
) -> Result<(), DataError> {
    sqlx::query(
        "UPDATE contribution_sessions \
         SET outcome = 'RELEASED', ended_at = $1, \
             active_seconds = GREATEST(0.0, last_activity_at - started_at) \
         WHERE node_id = $2 AND lease_epoch = $3 AND outcome = 'ACTIVE'",
    )
    .bind(now)
    .bind(node_id)
    .bind(lease_epoch)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "UPDATE nodes SET status = 'OPEN', claimed_by = NULL, lease_expires_at = NULL \
         WHERE node_id = $1",
    )
    .bind(node_id)
    .execute(&mut *tx)
    .await?;
    Ok(())
}

// ---------------------------------------------------------------------------
// PlannerWriteRepository for PgRepositories
// ---------------------------------------------------------------------------

#[async_trait]
impl PlannerWriteRepository for PgRepositories {
    async fn get_task_ownership(
        &self,
        task_id: &str,
    ) -> Result<Option<TaskOwnershipRecord>, DataError> {
        let mut tx = self.pool.begin_read_only().await?;
        let row = sqlx::query(
            "SELECT task_id, owner_planner, co_planners, tags FROM tasks WHERE task_id = $1",
        )
        .bind(task_id)
        .fetch_optional(&mut *tx)
        .await?;
        tx.commit().await?;
        row.map(|r| {
            let co_raw: String = r.try_get("co_planners")?;
            let tags_raw: String = r.try_get("tags")?;
            Ok(TaskOwnershipRecord {
                task_id: r.try_get("task_id")?,
                owner_planner: r.try_get("owner_planner")?,
                co_planners: decode_str_list(&co_raw)?,
                tags: decode_str_list(&tags_raw)?,
            })
        })
        .transpose()
    }

    async fn get_node_ownership(
        &self,
        node_id: &str,
    ) -> Result<Option<NodeOwnershipRecord>, DataError> {
        let mut tx = self.pool.begin_read_only().await?;
        let row = sqlx::query(
            "SELECT n.node_id, n.task_id, n.status, n.difficulty, n.min_tier, n.preferred_tier, \
                    t.owner_planner, t.co_planners \
             FROM nodes n JOIN tasks t ON t.task_id = n.task_id \
             WHERE n.node_id = $1",
        )
        .bind(node_id)
        .fetch_optional(&mut *tx)
        .await?;
        tx.commit().await?;
        row.map(|r| {
            let co_raw: String = r.try_get("co_planners")?;
            Ok(NodeOwnershipRecord {
                node_id: r.try_get("node_id")?,
                task_id: r.try_get("task_id")?,
                status: r.try_get("status")?,
                difficulty: r.try_get("difficulty")?,
                min_tier: r.try_get("min_tier")?,
                preferred_tier: r.try_get("preferred_tier")?,
                owner_planner: r.try_get("owner_planner")?,
                co_planners: decode_str_list(&co_raw)?,
            })
        })
        .transpose()
    }

    async fn create_root_task(
        &self,
        params: &CreateTaskDbParams,
    ) -> Result<TaskPolicyMetadata, DataError> {
        let mut tx = self.pool.begin_read_write().await?;
        let imports_json = serde_json::to_string(&params.imports)
            .map_err(|e| DataError::Query(format!("serialize imports: {e}")))?;
        let allowed_json = serde_json::to_string(&params.allowed_imports)
            .map_err(|e| DataError::Query(format!("serialize allowed_imports: {e}")))?;
        let co_json = serde_json::to_string(&params.co_planners)
            .map_err(|e| DataError::Query(format!("serialize co_planners: {e}")))?;
        let tags_json = serde_json::to_string(&params.tags)
            .map_err(|e| DataError::Query(format!("serialize tags: {e}")))?;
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
        .await?;

        sqlx::query(
            "INSERT INTO nodes(node_id, task_id, parent_node_id, statement, imports, status) \
             VALUES($1, $2, NULL, $3, $4, 'OPEN')",
        )
        .bind(&params.root_node_id)
        .bind(&params.task_id)
        .bind(&params.frozen_statement)
        .bind(&imports_json)
        .execute(&mut *tx)
        .await?;

        let meta = decode_task_metadata(&row)?;
        tx.commit().await?;
        Ok(meta)
    }

    async fn update_task_policy(
        &self,
        params: &UpdateTaskPolicyDbParams,
    ) -> Result<TaskPolicyMetadata, DataError> {
        let mut tx = self.pool.begin_read_write().await?;
        let existing = sqlx::query(
            "SELECT task_id, module_name, status, backend, owner_planner, \
                    co_planners, priority, tags, dispatch_enabled \
             FROM tasks WHERE task_id = $1 FOR UPDATE",
        )
        .bind(&params.task_id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(existing) = existing else {
            return Err(DataError::NotFound(params.task_id.clone()));
        };
        let mut current = decode_task_metadata(&existing)?;

        if let Some(expected_tags) = &params.expected_tags {
            let current_non_pause: Vec<String> = current
                .tags
                .iter()
                .filter(|t| t.as_str() != CATALOGUE_PAUSE_TAG)
                .cloned()
                .collect();
            if &current_non_pause != expected_tags {
                return Err(DataError::Conflict(
                    "task tags changed during catalogue sync".into(),
                ));
            }
        }

        if let Some(priority) = params.priority {
            current.priority = priority;
        }
        if let Some(tags) = &params.tags {
            current.tags = tags.clone();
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
            .map_err(|e| DataError::Query(format!("serialize co_planners: {e}")))?;
        let tags_json = serde_json::to_string(&current.tags)
            .map_err(|e| DataError::Query(format!("serialize tags: {e}")))?;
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
        .await?;

        let meta = decode_task_metadata(&updated)?;
        tx.commit().await?;
        Ok(meta)
    }

    async fn set_node_guidance(
        &self,
        node_id: &str,
        guidance: &str,
    ) -> Result<SetNodeGuidanceResult, DataError> {
        let mut tx = self.pool.begin_read_write().await?;
        let res = sqlx::query("UPDATE nodes SET planner_guidance = $1 WHERE node_id = $2")
            .bind(guidance)
            .bind(node_id)
            .execute(&mut *tx)
            .await?;
        if res.rows_affected() == 0 {
            return Err(DataError::NotFound(node_id.to_string()));
        }
        tx.commit().await?;
        Ok(SetNodeGuidanceResult {
            node_id: node_id.to_string(),
            planner_guidance: guidance.to_string(),
        })
    }

    async fn set_node_routing(
        &self,
        params: &SetNodeRoutingDbParams,
    ) -> Result<SetNodeRoutingResult, DataError> {
        let mut tx = self.pool.begin_read_write().await?;
        let res = sqlx::query(
            "UPDATE nodes SET difficulty = $1, min_tier = $2, preferred_tier = $3 \
             WHERE node_id = $4",
        )
        .bind(&params.difficulty)
        .bind(&params.min_tier)
        .bind(&params.preferred_tier)
        .bind(&params.node_id)
        .execute(&mut *tx)
        .await?;
        if res.rows_affected() == 0 {
            return Err(DataError::NotFound(params.node_id.clone()));
        }
        tx.commit().await?;
        Ok(SetNodeRoutingResult {
            node_id: params.node_id.clone(),
            difficulty: params.difficulty.clone(),
            min_tier: params.min_tier.clone(),
            preferred_tier: params.preferred_tier.clone(),
        })
    }

    async fn set_node_dispatch(
        &self,
        params: &SetNodeDispatchDbParams,
    ) -> Result<SetNodeDispatchResult, DataError> {
        let mut tx = self.pool.begin_read_write().await?;
        // Lock in ascending node_id order to prevent AB-BA deadlocks across concurrent planners.
        let mut sorted_ids = params.node_ids.clone();
        sorted_ids.sort();
        let rows = sqlx::query(
            "SELECT node_id, status, lease_epoch FROM nodes \
             WHERE node_id = ANY($1) ORDER BY node_id ASC FOR UPDATE",
        )
        .bind(&sorted_ids)
        .fetch_all(&mut *tx)
        .await?;
        if rows.len() != sorted_ids.len() {
            return Err(DataError::NotFound("one or more node_ids not found".into()));
        }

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
            let nid: String = r.try_get("node_id")?;
            let status: String = r.try_get("status")?;
            let lease_epoch: i32 = r.try_get("lease_epoch")?;
            if params.paused && params.force_release && status == "LEASED" {
                release_node_session_tx(&mut tx, &nid, lease_epoch, params.now).await?;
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
            .await?;
            sqlx::query(
                "INSERT INTO dispatch_events(node_id, actor, paused, category, reason, created_at) \
                 VALUES($1, $2, $3, $4, $5, $6)",
            )
            .bind(&nid)
            .bind(&params.actor)
            .bind(paused_flag)
            .bind(&params.category)
            .bind(&params.reason)
            .bind(params.now)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(SetNodeDispatchResult {
            node_ids: params.node_ids.clone(),
            paused: params.paused,
            force_released: !released.is_empty(),
            released_node_ids: released,
        })
    }

    async fn force_release_node(
        &self,
        node_id: &str,
        reason: &str,
        now: f64,
    ) -> Result<ForceReleaseNodeResult, DataError> {
        let mut tx = self.pool.begin_read_write().await?;
        let row =
            sqlx::query("SELECT status, lease_epoch FROM nodes WHERE node_id = $1 FOR UPDATE")
                .bind(node_id)
                .fetch_optional(&mut *tx)
                .await?;
        let Some(row) = row else {
            return Err(DataError::NotFound(node_id.to_string()));
        };
        let status: String = row.try_get("status")?;
        if status != "LEASED" {
            return Err(DataError::Conflict("node is not leased".into()));
        }
        let lease_epoch: i32 = row.try_get("lease_epoch")?;
        release_node_session_tx(&mut tx, node_id, lease_epoch, now).await?;
        tx.commit().await?;
        Ok(ForceReleaseNodeResult {
            node_id: node_id.to_string(),
            status: "OPEN".into(),
            released: true,
            reason: reason.to_string(),
        })
    }

    async fn reject_replan_proposal(
        &self,
        proposal_id: &str,
        reviewer: &str,
        review_note: &str,
        now: f64,
    ) -> Result<RejectReplanProposalResult, DataError> {
        let mut tx = self.pool.begin_read_write().await?;
        let row = sqlx::query(
            "UPDATE replan_proposals \
             SET status = 'REJECTED', reviewed_by = $1, review_note = $2, reviewed_at = $3 \
             WHERE proposal_id = $4 AND status = 'PENDING' \
             RETURNING proposal_id, task_id, target_node_id",
        )
        .bind(reviewer)
        .bind(review_note)
        .bind(now)
        .bind(proposal_id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(row) = row else {
            return Err(DataError::NotFound(format!(
                "pending replan proposal not found: {proposal_id}"
            )));
        };
        let res = RejectReplanProposalResult {
            proposal_id: row.try_get("proposal_id")?,
            task_id: row.try_get("task_id")?,
            target_node_id: row.try_get("target_node_id")?,
            status: "REJECTED".into(),
            reviewed_by: reviewer.to_string(),
            review_note: review_note.to_string(),
            reviewed_at: now,
        };
        tx.commit().await?;
        Ok(res)
    }
}
