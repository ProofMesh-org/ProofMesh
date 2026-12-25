//! Prover-facing MCP control-plane repository (`pm-data::repo::nodes::prover_rpc`).

use super::super::{cluster, AccountAdminRepository, PgRepositories};
use crate::DataError;
use async_trait::async_trait;
use pm_domain::{DomainError, NoticeFeedQuery, PublishNoticeDbParams};
use sqlx::Row;

/// Storage boundary for the Prover-facing MCP control-plane slice.
///
/// The service layer owns validation and RBAC.  The repository owns the
/// transaction and row-lock details, keeping the MCP dispatcher free of SQL.
#[async_trait]
pub trait McpProverRepository: Send + Sync {
    async fn prover_notice_call(
        &self,
        operation: &str,
        actor: &str,
        args: &serde_json::Value,
        now: f64,
    ) -> Result<serde_json::Value, DataError> {
        let _ = (operation, actor, args, now);
        Err(DataError::Unavailable(
            "MCP prover repository is not wired".into(),
        ))
    }

    async fn prover_replan_call(
        &self,
        operation: &str,
        actor: &str,
        args: &serde_json::Value,
        now: f64,
    ) -> Result<serde_json::Value, DataError> {
        let _ = (operation, actor, args, now);
        Err(DataError::Unavailable(
            "MCP replan repository is not wired".into(),
        ))
    }

    async fn insert_replan_proposal(
        &self,
        req: &pm_domain::ProposeReplanRequest,
    ) -> Result<serde_json::Value, pm_domain::DomainError> {
        let _ = req;
        Err(pm_domain::DomainError::ServiceUnavailable(
            "MCP replan repository is not wired".into(),
        ))
    }
}

#[async_trait]
impl McpProverRepository for PgRepositories {
    async fn prover_notice_call(
        &self,
        operation: &str,
        actor: &str,
        args: &serde_json::Value,
        now: f64,
    ) -> Result<serde_json::Value, DataError> {
        match operation {
            "publish_global_notice" => {
                let request_key = args
                    .get("request_key")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && s.chars().count() <= 128)
                    .ok_or_else(|| DataError::Query("request_key is required".into()))?
                    .to_string();
                let body = args
                    .get("body")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && s.chars().count() <= 4096)
                    .ok_or_else(|| DataError::Query("body is required".into()))?
                    .to_string();
                let audience = match args.get("audience") {
                    None | Some(serde_json::Value::Null) => "agent".to_string(),
                    Some(v) => v
                        .as_str()
                        .ok_or_else(|| DataError::Query("audience must be human or agent".into()))?
                        .to_string(),
                };
                if !matches!(audience.as_str(), "human" | "agent") {
                    return Err(DataError::Query("audience must be human or agent".into()));
                }
                let level = match args.get("level") {
                    None | Some(serde_json::Value::Null) => "info".to_string(),
                    Some(v) => v
                        .as_str()
                        .ok_or_else(|| {
                            DataError::Query("level must be info, warning, or critical".into())
                        })?
                        .to_string(),
                };
                if !matches!(level.as_str(), "info" | "warning" | "critical") {
                    return Err(DataError::Query(
                        "level must be info, warning, or critical".into(),
                    ));
                }
                let action = match args.get("action") {
                    None | Some(serde_json::Value::Null) => "inform".to_string(),
                    Some(v) => v
                        .as_str()
                        .ok_or_else(|| {
                            DataError::Query(
                                "action must be inform, normal, pause, or focus".into(),
                            )
                        })?
                        .to_string(),
                };
                if !matches!(action.as_str(), "inform" | "normal" | "pause" | "focus")
                    || (action != "inform" && audience != "agent")
                {
                    return Err(DataError::Query("invalid scheduling action".into()));
                }
                let public = match args.get("public") {
                    None | Some(serde_json::Value::Null) => false,
                    Some(v) => v
                        .as_bool()
                        .ok_or_else(|| DataError::Query("public must be a boolean".into()))?,
                };
                if public && audience != "human" {
                    return Err(DataError::Query(
                        "public notices must target human audience".into(),
                    ));
                }
                let task_id = match args.get("task_id") {
                    None | Some(serde_json::Value::Null) => None,
                    Some(v) => {
                        let raw = v
                            .as_str()
                            .ok_or_else(|| DataError::Query("task_id must be a string".into()))?
                            .trim();
                        (!raw.is_empty()).then(|| raw.to_string())
                    }
                };
                if task_id.is_some() != (action == "focus") {
                    return Err(DataError::Query("focus notice requires task_id".into()));
                }
                if [request_key.as_str(), body.as_str()]
                    .into_iter()
                    .chain(task_id.as_deref())
                    .any(pm_domain::contains_proofmesh_secret)
                {
                    return Err(DataError::Query(
                        "submitted data contains a ProofMesh credential".into(),
                    ));
                }
                let opt_ts = |key: &str| -> Result<Option<f64>, DataError> {
                    match args.get(key) {
                        None | Some(serde_json::Value::Null) => Ok(None),
                        Some(v) => v
                            .as_f64()
                            .filter(|n| n.is_finite() && (-1e15..1e15).contains(n))
                            .map(Some)
                            .ok_or_else(|| {
                                DataError::Query(format!("{key} must be a finite Unix time"))
                            }),
                    }
                };
                let notice = <Self as AccountAdminRepository>::publish_global_notice(
                    self,
                    &PublishNoticeDbParams {
                        publisher: actor.to_string(),
                        request_key,
                        audience,
                        body,
                        level,
                        public,
                        action,
                        task_id,
                        starts_at: opt_ts("starts_at")?,
                        expires_at: opt_ts("expires_at")?,
                        deadline: opt_ts("deadline")?,
                        now,
                    },
                )
                .await?;
                return Ok(serde_json::json!({
                    "id": notice.id,
                    "body": notice.body,
                    "level": notice.level,
                    "action": notice.action,
                    "task_id": notice.task_id,
                    "starts_at": notice.starts_at,
                    "expires_at": notice.expires_at,
                    "deadline": notice.deadline,
                }));
            }
            "revoke_global_notice" => {
                let id = args
                    .get("notice_id")
                    .and_then(|v| v.as_i64())
                    .filter(|id| *id >= 1)
                    .ok_or_else(|| {
                        DataError::Query("notice_id must be a positive integer".into())
                    })?;
                <Self as AccountAdminRepository>::revoke_global_notice(self, id, actor, now)
                    .await?;
                return Ok(serde_json::json!({"revoked": id}));
            }
            _ => {}
        }

        let mut tx = self.pool.begin_read_write().await?;
        let value = match operation {
            "list_global_notices" => {
                let after = args.get("after_id").and_then(|v| v.as_i64()).unwrap_or(0);
                let query = NoticeFeedQuery {
                    audience: "agent".into(),
                    after_id: after,
                    latest: false,
                    public_only: false,
                    unread_only: args
                        .get("unread")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false),
                    member: (!actor.is_empty()).then(|| actor.to_owned()),
                };
                let (rows, schedule) = cluster::notice_page(&mut tx, now, &query).await?;
                let cursor = rows.last().map_or(after, |row| row.id);
                let notices: Vec<_> = rows.iter().map(|n| serde_json::json!({
                    "id": n.id, "body": n.body, "level": n.level, "action": n.action,
                    "task_id": n.task_id, "starts_at": n.starts_at, "expires_at": n.expires_at,
                    "deadline": n.deadline
                })).collect();
                serde_json::json!({"notices": notices, "next_cursor": cursor, "schedule": schedule})
            }
            "acknowledge_global_notice" => {
                let id = args
                    .get("notice_id")
                    .and_then(|v| v.as_i64())
                    .ok_or_else(|| DataError::Query("notice_id must be an integer".into()))?;
                let result = sqlx::query("UPDATE global_receipts SET acknowledged_at=COALESCE(acknowledged_at,$1) WHERE notice_id=$2 AND member=$3")
                    .bind(now).bind(id).bind(actor).execute(&mut *tx).await?;
                if result.rows_affected() == 0 {
                    return Err(DataError::Conflict(
                        "notice has not been delivered to this member".into(),
                    ));
                }
                serde_json::json!({"acknowledged": id})
            }
            _ => return Err(DataError::Query("unknown notice operation".into())),
        };
        tx.commit().await?;
        Ok(value)
    }

    async fn prover_replan_call(
        &self,
        operation: &str,
        actor: &str,
        args: &serde_json::Value,
        now: f64,
    ) -> Result<serde_json::Value, DataError> {
        let mut tx = self.pool.begin_read_write().await?;
        let value = match operation {
            "propose_replan" => {
                let node = args
                    .get("target_node_id")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| DataError::Query("target_node_id is required".into()))?;
                let _glue = args
                    .get("glue_proof")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| DataError::Query("glue_proof is required".into()))?;
                let _rationale = args
                    .get("rationale")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| DataError::Query("rationale is required".into()))?;
                let row = sqlx::query("SELECT status FROM nodes WHERE node_id=$1")
                    .bind(node)
                    .fetch_optional(&mut *tx)
                    .await?
                    .ok_or_else(|| DataError::NotFound(node.into()))?;
                let status: String = row.try_get("status")?;
                if matches!(status.as_str(), "PRUNED" | "VERIFIED") {
                    return Err(DataError::Conflict(format!(
                        "cannot propose replan for {status} node"
                    )));
                }
                return Err(DataError::Unavailable(
                    "native propose_replan requires upstream Lean glue verification".into(),
                ));
            }
            "list_replan_proposals" => {
                tx.rollback().await?;
                let task = args
                    .get("task_id")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| DataError::Query("task_id is required".into()))?;
                let status = match args.get("status") {
                    None | Some(serde_json::Value::Null) => None,
                    Some(serde_json::Value::String(s))
                        if matches!(
                            s.as_str(),
                            "PENDING" | "APPROVED" | "REJECTED" | "SUPERSEDED"
                        ) =>
                    {
                        Some(s.as_str())
                    }
                    Some(_) => {
                        return Err(DataError::Query(
                            "status must be PENDING, APPROVED, REJECTED, or SUPERSEDED".into(),
                        ));
                    }
                };
                let proposals =
                    crate::repo::planner::replanning::proposals::list_replan_proposals_detail(
                        self, task, status,
                    )
                    .await
                    .map_err(|e| match e {
                        DomainError::NotFound(m) => DataError::NotFound(m),
                        DomainError::Conflict(m) => DataError::Conflict(m),
                        DomainError::ServiceUnavailable(m) => DataError::Unavailable(m),
                        other => DataError::Query(other.to_string()),
                    })?;
                return Ok(serde_json::json!({"task_id": task, "proposals": proposals}));
            }
            "review_replan_proposal" => {
                let id = args
                    .get("proposal_id")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| DataError::Query("proposal_id is required".into()))?;
                let decision = args
                    .get("decision")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| DataError::Query("decision is required".into()))?;
                if !matches!(decision, "approve" | "reject") {
                    return Err(DataError::Query(
                        "decision must be approve or reject".into(),
                    ));
                }
                let current: Option<String> = sqlx::query_scalar(
                    "SELECT status FROM replan_proposals WHERE proposal_id=$1 FOR UPDATE",
                )
                .bind(id)
                .fetch_optional(&mut *tx)
                .await?;
                let Some(current_status) = current else {
                    return Err(DataError::NotFound(id.into()));
                };
                if current_status != "PENDING" {
                    return Err(DataError::Conflict(format!(
                        "proposal {id} is already {current_status}"
                    )));
                }
                if decision == "approve" {
                    return Err(DataError::Unavailable(
                        "native review_replan_proposal approval requires upstream Lean verification and transactional apply".into(),
                    ));
                }
                let result = sqlx::query("UPDATE replan_proposals SET status='REJECTED', reviewed_by=$1, review_note=COALESCE($2,''), reviewed_at=$3 WHERE proposal_id=$4 AND status='PENDING'")
                    .bind(actor)
                    .bind(args.get("review_note").and_then(|v| v.as_str()))
                    .bind(now)
                    .bind(id)
                    .execute(&mut *tx)
                    .await?;
                if result.rows_affected() == 0 {
                    return Err(DataError::Conflict(format!(
                        "proposal {id} is no longer pending"
                    )));
                }
                serde_json::json!({"proposal_id":id,"status":"REJECTED","reviewed_by":actor,"reviewed_at":now})
            }
            _ => {
                return Err(DataError::Query(
                    "proposal submission requires planner decomposition gateway".into(),
                ))
            }
        };
        tx.commit().await?;
        Ok(value)
    }

    async fn insert_replan_proposal(
        &self,
        req: &pm_domain::ProposeReplanRequest,
    ) -> Result<serde_json::Value, pm_domain::DomainError> {
        crate::repo::planner::replanning::proposals::insert_replan_proposal(self, req).await
    }
}
