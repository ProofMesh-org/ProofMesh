//! Phase 3 lock-free-schema proof-graph repository (`pm-data::repo::nodes`).
//!
//! ## Global Acyclic Lock-Ordering Invariant
//!
//! All write transactions in this module abolish the legacy SQLite-inherited
//! schema-wide `pg_advisory_xact_lock(hashtext(current_schema()))` and enforce
//! a strict global lock hierarchy to mathematically prevent AB-BA deadlocks:
//!
//! 1. **`nodes` rows first — always in strictly ascending `node_id` order**
//!    (`ORDER BY node_id ASC FOR UPDATE`, or `FOR UPDATE OF n SKIP LOCKED` for
//!    `claim_next_node`).
//! 2. **Single `tasks` row second (`SELECT ... FROM tasks WHERE task_id = $1 FOR UPDATE`)**
//!    — acquired ONLY after the required `nodes` row locks when serializing
//!    task-scoped invariants:
//!    - `commit_verified_proof`: terminal readiness & `tasks.merge_version` bump;
//!    - `commit_decomposition`: live dependency and child graph validation.
//!
//! No transaction in this repository ever locks `tasks` before `nodes`.
//! Every lease mutation enforces optimistic CAS fencing on `claimed_by`,
//! `lease_epoch`, `version`, and `lease_expires_at > now`, backed by
//! `submission_receipts` disconnect replay and PostgreSQL `gen_random_uuid()`
//! cryptographically random job/submission IDs.

mod claim;
mod decomposition;
mod member_quota;
mod overview;
mod verification;

pub(super) use decomposition::execute_commit_decomposition_in_tx;
pub(super) use verification::execute_commit_verified_proof_in_tx;

use super::*;
use async_trait::async_trait;
use sqlx::{postgres::PgRow, Row};

pub(super) fn effective_total_tokens(
    input_tokens: i64,
    output_tokens: i64,
    total_tokens: i64,
) -> i64 {
    let subtotal = input_tokens.max(0).saturating_add(output_tokens.max(0));
    total_tokens.max(0).max(subtotal)
}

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
                let glue = args
                    .get("glue_proof")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| DataError::Query("glue_proof is required".into()))?;
                let rationale = args
                    .get("rationale")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| DataError::Query("rationale is required".into()))?;
                let row = sqlx::query(
                    "SELECT task_id, version, status FROM nodes WHERE node_id=$1 FOR UPDATE",
                )
                .bind(node)
                .fetch_optional(&mut *tx)
                .await?
                .ok_or_else(|| DataError::NotFound(node.into()))?;
                let task_id: String = row.try_get("task_id")?;
                let target_version: i32 = row.try_get("version")?;
                if let Some(verified) = args.get("verified_node_version").and_then(|v| v.as_i64()) {
                    if i64::from(target_version) != verified {
                        return Err(DataError::Conflict(
                            "node changed during replan glue verification; retry".into(),
                        ));
                    }
                }
                let status: String = row.try_get("status")?;
                if matches!(status.as_str(), "PRUNED" | "VERIFIED") {
                    return Err(DataError::Conflict(format!(
                        "cannot propose replan for {status} node"
                    )));
                }
                let json_field = |key: &str, default: &str| -> String {
                    match args.get(key) {
                        Some(v) if !v.is_null() => v.to_string(),
                        _ => default.to_string(),
                    }
                };
                let str_field = |key: &str, default: &str| -> String {
                    args.get(key)
                        .and_then(|v| v.as_str())
                        .unwrap_or(default)
                        .to_string()
                };
                let child_specs = json_field("child_specs", "[]");
                let keep_children = json_field("keep_children", "[]");
                let shared_child_ids = json_field("shared_child_ids", "[]");
                let glue_helpers = str_field("glue_helpers", "");
                let proposer_model_id = str_field("model_id", "unknown");
                let proposer_model_family = str_field("model_family", "unknown");
                let proposer_harness = str_field("harness", "unknown");
                let proposer_tier = str_field("proposer_tier", "U");
                let proposal_id: String = sqlx::query_scalar(
                    "INSERT INTO replan_proposals(proposal_id,task_id,target_node_id,proposer_member,proposer_model_id,proposer_model_family,proposer_harness,proposer_tier,status,keep_children,shared_child_ids,child_specs,glue_proof,glue_helpers,rationale,target_version,created_at) VALUES ('prop_' || gen_random_uuid()::text,$1,$2,$3,$4,$5,$6,$7,'PENDING',$8,$9,$10,$11,$12,$13,$14,$15) RETURNING proposal_id",
                )
                .bind(&task_id)
                .bind(node)
                .bind(actor)
                .bind(&proposer_model_id)
                .bind(&proposer_model_family)
                .bind(&proposer_harness)
                .bind(&proposer_tier)
                .bind(&keep_children)
                .bind(&shared_child_ids)
                .bind(&child_specs)
                .bind(glue)
                .bind(&glue_helpers)
                .bind(rationale)
                .bind(target_version)
                .bind(now)
                .fetch_one(&mut *tx)
                .await?;
                serde_json::json!({
                    "proposal_id": proposal_id,
                    "status": "PENDING",
                    "target_node_id": node,
                    "target_version": target_version,
                })
            }
            "list_replan_proposals" => {
                let task = args
                    .get("task_id")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| DataError::Query("task_id is required".into()))?;
                let rows = sqlx::query("SELECT proposal_id, task_id, target_node_id, proposer_member, status, rationale, target_version, created_at FROM replan_proposals WHERE task_id=$1 AND ($2::text IS NULL OR status=$2) ORDER BY created_at DESC").bind(task).bind(args.get("status").and_then(|v| v.as_str())).fetch_all(&mut *tx).await?;
                let mut proposals = Vec::with_capacity(rows.len());
                for r in rows {
                    proposals.push(serde_json::json!({"proposal_id":r.try_get::<String,_>("proposal_id")?,"task_id":r.try_get::<String,_>("task_id")?,"target_node_id":r.try_get::<String,_>("target_node_id")?,"proposer_member":r.try_get::<String,_>("proposer_member")?,"status":r.try_get::<String,_>("status")?,"rationale":r.try_get::<String,_>("rationale")?,"target_version":r.try_get::<i32,_>("target_version")?,"created_at":r.try_get::<f64,_>("created_at")?}));
                }
                serde_json::json!({"task_id":task,"proposals":proposals})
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
}

pub(super) const PAUSED_TAG: &str = "goldbach:catalogue-paused";

#[async_trait]
pub trait NodeWriteRepository: McpReadRepository + Send + Sync {
    async fn claim_node(&self, req: &ClaimNodeRequest) -> Result<ClaimedNodeLease, DataError>;

    async fn claim_next_node(
        &self,
        req: &ClaimNextNodeRequest,
    ) -> Result<Option<ClaimedNodeLease>, DataError>;

    async fn current_schedule_mode(&self, _now: f64) -> Result<String, DataError> {
        Ok("normal".into())
    }

    async fn renew_lease(&self, req: &RenewLeaseRequest) -> Result<LeaseStatusRecord, DataError>;

    async fn get_lease_status(
        &self,
        node_id: &str,
        agent_id: Option<&str>,
        now: f64,
    ) -> Result<Option<LeaseStatusRecord>, DataError>;

    async fn list_open_nodes(
        &self,
        task_id: &str,
        now: f64,
    ) -> Result<Vec<OpenNodeItem>, DataError>;

    async fn list_active_leases(
        &self,
        member_key: &str,
        now: f64,
    ) -> Result<Vec<MemberLeaseItem>, DataError>;

    async fn save_checkpoint(
        &self,
        req: &SaveCheckpointRequest,
    ) -> Result<SaveCheckpointOutcome, DataError>;

    async fn report_failure(
        &self,
        req: &ReportFailureRequest,
    ) -> Result<ReportFailureOutcome, DataError>;

    async fn record_or_replay_submission_receipt(
        &self,
        key: &SubmissionReceiptKey,
        request_digest: &str,
        result_json: &str,
    ) -> Result<SubmissionReceiptOutcome, DataError>;

    async fn post_note(&self, req: &PostNoteRequest) -> Result<TaskNoteRecord, DataError>;

    async fn list_notes(&self, query: &ListNotesQuery) -> Result<Vec<TaskNoteRecord>, DataError>;

    async fn report_presence(&self, req: &ReportPresenceRequest) -> Result<(), DataError>;

    /// Acquire row-level `FOR UPDATE` locks in strictly ascending `node_id` order
    /// to eliminate AB-BA deadlocks across concurrent parent/child mutations.
    async fn lock_nodes_ascending(
        &self,
        node_ids: &[String],
    ) -> Result<Vec<LockedNodeSnapshot>, DataError>;

    /// Enqueue or replay a durable public verification job (`verify_draft` / `submit_proof`).
    async fn enqueue_verification_job(
        &self,
        req: &EnqueueVerificationJobRequest,
    ) -> Result<PublicVerificationJobRecord, DataError>;

    /// Fetch a public verification job by `job_id` for `get_verification_job`,
    /// synchronizing any settled terminal worker verdict onto parked receipts.
    /// One read-only batch. Do not reconcile pending worker jobs on this path.
    async fn verification_job_owners(
        &self,
        ids: &[String],
    ) -> Result<Vec<VerificationJobOwner>, DataError>;

    async fn get_verification_job(
        &self,
        job_id: &str,
        now: f64,
    ) -> Result<Option<PublicVerificationJobRecord>, DataError>;

    /// Atomically commit a verified leaf proof under row-level CAS fencing.
    async fn commit_verified_proof(
        &self,
        req: &CommitVerifiedProofRequest,
    ) -> Result<CommitVerifiedProofOutcome, DataError>;

    /// Atomically decompose a parent node into child subgoals and optional shared edges
    /// under `nodes (asc) -> tasks` row-level locking (zero global schema lock).
    async fn commit_decomposition(
        &self,
        req: &CommitDecompositionRequest,
    ) -> Result<CommitDecompositionOutcome, DataError>;
}

/// Read-only repository boundary for Phase 4 MCP read tools (`get_task_overview`,
/// `get_allowed_import_signatures`, `search_task_imports`, `search_toolkit_catalog`,
/// `search_verified_lemmas`, `list_failure_history`).
#[async_trait]
pub trait McpReadRepository: Send + Sync {
    async fn list_failure_history(
        &self,
        query: &ListFailureHistoryQuery,
        now: f64,
    ) -> Result<FailureHistoryPage, DataError>;

    /// Fetch frozen import scope for a single task (read-only).
    async fn get_task_scope(&self, task_id: &str) -> Result<Option<TaskScopeRecord>, DataError>;

    /// Fetch read-only task overview bundle for `get_task_overview`.
    async fn get_task_overview_bundle(
        &self,
        task_id: &str,
        now: f64,
    ) -> Result<Option<TaskOverviewBundle>, DataError>;

    /// Search Lean-verified nodes across non-archived tasks so Provers and Planners
    /// can discover and reuse cluster-verified lemmas and `tool-kit` artifacts.
    async fn search_verified_lemmas(
        &self,
        query: &SearchVerifiedLemmasQuery,
    ) -> Result<Vec<VerifiedLemmaRecord>, DataError>;

    /// Read-only lookup by the six-field receipt correlation key (`#870`).
    /// Must run read-only SELECTs only: never poll external verifiers, touch job
    /// timestamps, settle jobs, create leases, or mutate contribution counts.
    async fn lookup_submission_status(
        &self,
        key: &SubmissionReceiptKey,
    ) -> Result<SubmissionStatusSnapshot, DataError>;
}

#[async_trait]
impl NodeWriteRepository for PgRepositories {
    async fn claim_node(&self, req: &ClaimNodeRequest) -> Result<ClaimedNodeLease, DataError> {
        claim::claim_node(self, req).await
    }

    async fn claim_next_node(
        &self,
        req: &ClaimNextNodeRequest,
    ) -> Result<Option<ClaimedNodeLease>, DataError> {
        claim::claim_next_node(self, req).await
    }

    async fn current_schedule_mode(&self, now: f64) -> Result<String, DataError> {
        let mut tx = self.pool.begin_read_only().await?;
        let policy = super::cluster::policy(&mut tx, now).await?;
        tx.commit().await?;
        Ok(policy.mode)
    }

    async fn renew_lease(&self, req: &RenewLeaseRequest) -> Result<LeaseStatusRecord, DataError> {
        claim::renew_lease(self, req).await
    }

    async fn get_lease_status(
        &self,
        node_id: &str,
        agent_id: Option<&str>,
        now: f64,
    ) -> Result<Option<LeaseStatusRecord>, DataError> {
        claim::get_lease_status(self, node_id, agent_id, now).await
    }

    async fn list_open_nodes(
        &self,
        task_id: &str,
        now: f64,
    ) -> Result<Vec<OpenNodeItem>, DataError> {
        claim::list_open_nodes(self, task_id, now).await
    }

    async fn list_active_leases(
        &self,
        member_key: &str,
        now: f64,
    ) -> Result<Vec<MemberLeaseItem>, DataError> {
        claim::list_active_leases(self, member_key, now).await
    }

    async fn save_checkpoint(
        &self,
        req: &SaveCheckpointRequest,
    ) -> Result<SaveCheckpointOutcome, DataError> {
        claim::save_checkpoint(self, req).await
    }

    async fn report_failure(
        &self,
        req: &ReportFailureRequest,
    ) -> Result<ReportFailureOutcome, DataError> {
        claim::report_failure(self, req).await
    }

    async fn record_or_replay_submission_receipt(
        &self,
        key: &SubmissionReceiptKey,
        request_digest: &str,
        result_json: &str,
    ) -> Result<SubmissionReceiptOutcome, DataError> {
        claim::record_or_replay_submission_receipt(self, key, request_digest, result_json).await
    }

    async fn post_note(&self, req: &PostNoteRequest) -> Result<TaskNoteRecord, DataError> {
        claim::post_note(self, req).await
    }

    async fn list_notes(&self, query: &ListNotesQuery) -> Result<Vec<TaskNoteRecord>, DataError> {
        claim::list_notes(self, query).await
    }

    async fn report_presence(&self, req: &ReportPresenceRequest) -> Result<(), DataError> {
        claim::report_presence(self, req).await
    }

    async fn lock_nodes_ascending(
        &self,
        node_ids: &[String],
    ) -> Result<Vec<LockedNodeSnapshot>, DataError> {
        claim::lock_nodes_ascending(self, node_ids).await
    }

    async fn enqueue_verification_job(
        &self,
        req: &EnqueueVerificationJobRequest,
    ) -> Result<PublicVerificationJobRecord, DataError> {
        verification::enqueue_verification_job(self, req).await
    }

    async fn verification_job_owners(
        &self,
        ids: &[String],
    ) -> Result<Vec<VerificationJobOwner>, DataError> {
        verification::verification_job_owners(self, ids).await
    }

    async fn get_verification_job(
        &self,
        job_id: &str,
        now: f64,
    ) -> Result<Option<PublicVerificationJobRecord>, DataError> {
        verification::get_verification_job(self, job_id, now).await
    }

    async fn commit_verified_proof(
        &self,
        req: &CommitVerifiedProofRequest,
    ) -> Result<CommitVerifiedProofOutcome, DataError> {
        verification::commit_verified_proof(self, req).await
    }

    async fn commit_decomposition(
        &self,
        req: &CommitDecompositionRequest,
    ) -> Result<CommitDecompositionOutcome, DataError> {
        decomposition::commit_decomposition(self, req).await
    }
}

#[async_trait]
impl McpReadRepository for PgRepositories {
    async fn list_failure_history(
        &self,
        query: &ListFailureHistoryQuery,
        now: f64,
    ) -> Result<FailureHistoryPage, DataError> {
        overview::list_failure_history(self, query, now).await
    }

    async fn get_task_scope(&self, task_id: &str) -> Result<Option<TaskScopeRecord>, DataError> {
        overview::get_task_scope(self, task_id).await
    }

    async fn get_task_overview_bundle(
        &self,
        task_id: &str,
        now: f64,
    ) -> Result<Option<TaskOverviewBundle>, DataError> {
        overview::get_task_overview_bundle(self, task_id, now).await
    }

    async fn search_verified_lemmas(
        &self,
        query: &SearchVerifiedLemmasQuery,
    ) -> Result<Vec<VerifiedLemmaRecord>, DataError> {
        overview::search_verified_lemmas(self, query).await
    }

    async fn lookup_submission_status(
        &self,
        key: &SubmissionReceiptKey,
    ) -> Result<SubmissionStatusSnapshot, DataError> {
        verification::lookup_submission_status(self, key).await
    }
}

pub(super) fn decode_json_vec(raw: &str) -> Result<Vec<String>, DataError> {
    if raw.trim().is_empty() {
        return Ok(Vec::new());
    }
    serde_json::from_str(raw)
        .map_err(|e| DataError::Decode(format!("invalid JSON string list: {e}")))
}

pub(super) fn decode_claimed_lease(row: &PgRow) -> Result<ClaimedNodeLease, DataError> {
    let imports_raw: String = row.try_get("imports")?;
    let depends_raw: String = row.try_get("depends_on")?;
    Ok(ClaimedNodeLease {
        node_id: row.try_get("node_id")?,
        task_id: row.try_get("task_id")?,
        version: row.try_get("version")?,
        lease_epoch: row.try_get("lease_epoch")?,
        status: row.try_get("status")?,
        claimed_by: row.try_get("claimed_by")?,
        lease_expires_at: row.try_get("lease_expires_at")?,
        initial_activity_deadline_at: row.try_get("initial_activity_deadline_at")?,
        statement: row.try_get("statement")?,
        imports: decode_json_vec(&imports_raw)?,
        depends_on: decode_json_vec(&depends_raw)?,
        draft_checkpoint: row.try_get("draft_checkpoint")?,
        planner_guidance: row.try_get("planner_guidance")?,
        difficulty: row.try_get("difficulty")?,
        min_tier: row.try_get("min_tier")?,
        preferred_tier: row.try_get("preferred_tier")?,
    })
}

pub(super) async fn current_schedule_policy(
    db: &mut PgConnection,
    now: f64,
) -> Result<SchedulePolicyRecord, DataError> {
    let row = sqlx::query(SELECT_SCHEDULE_NOTICE)
        .bind(now)
        .fetch_optional(db)
        .await?;
    let latest = match row {
        Some(r) => Some(SiteNoticeRecord {
            id: r.try_get("id")?,
            action: r.try_get("action")?,
            task_id: r.try_get("task_id")?,
            deadline: r.try_get("deadline")?,
            expires_at: r.try_get("expires_at")?,
            body: r.try_get("body")?,
            starts_at: r.try_get("starts_at")?,
            ..Default::default()
        }),
        None => None,
    };
    Ok(schedule(latest.as_ref(), now))
}

pub(super) fn schedule_permits_task(policy: &SchedulePolicyRecord, task_id: &str) -> bool {
    policy.mode == "normal"
        || (policy.mode == "focus" && policy.task_id.as_deref() == Some(task_id))
}

pub(super) fn capped_expiry(policy: &SchedulePolicyRecord, task_id: &str, raw_expiry: f64) -> f64 {
    match policy.deadline {
        Some(deadline) if !schedule_permits_task(policy, task_id) => raw_expiry.min(deadline),
        _ => raw_expiry,
    }
}

pub(super) struct ReceiptKey<'a> {
    pub operation: &'a str,
    pub member_id: &'a str,
    pub agent_id: &'a str,
    pub node_id: &'a str,
    pub lease_epoch: i32,
    pub submission_id: &'a str,
}

pub(super) async fn check_receipt_replay(
    db: &mut PgConnection,
    key: &ReceiptKey<'_>,
    request_digest: &str,
) -> Result<Option<String>, DataError> {
    let row = sqlx::query(SELECT_SUBMISSION_RECEIPT)
        .bind(key.operation)
        .bind(key.member_id)
        .bind(key.agent_id)
        .bind(key.node_id)
        .bind(key.lease_epoch)
        .bind(key.submission_id)
        .fetch_optional(db)
        .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let stored_digest: String = row.try_get("request_digest")?;
    if stored_digest != request_digest {
        return Err(DataError::Conflict(
            "submission_id already used with a different request digest".into(),
        ));
    }
    let result_json: String = row.try_get("result_json")?;
    Ok(Some(result_json))
}

pub(super) async fn insert_receipt(
    db: &mut PgConnection,
    key: &ReceiptKey<'_>,
    request_digest: &str,
    result_json: &str,
) -> Result<(), DataError> {
    insert_receipt_with_kept(db, key, request_digest, result_json, None).await
}

pub(super) async fn insert_receipt_with_kept(
    db: &mut PgConnection,
    key: &ReceiptKey<'_>,
    request_digest: &str,
    result_json: &str,
    kept: Option<(&str, i32)>,
) -> Result<(), DataError> {
    let (kept_node_id, kept_epoch) = match kept {
        Some((nid, ep)) => (Some(nid), Some(ep)),
        None => (None, None),
    };
    sqlx::query(INSERT_SUBMISSION_RECEIPT_WITH_KEPT)
        .bind(key.operation)
        .bind(key.member_id)
        .bind(key.agent_id)
        .bind(key.node_id)
        .bind(key.lease_epoch)
        .bind(key.submission_id)
        .bind(request_digest)
        .bind(result_json)
        .bind(kept_node_id)
        .bind(kept_epoch)
        .execute(db)
        .await?;
    Ok(())
}

/// Shared SQL constants used across claim, verification, and decomposition submodules.
const SELECT_SCHEDULE_NOTICE: &str = "
SELECT id, action, task_id, deadline, expires_at, body, starts_at
FROM global_notices
WHERE action <> 'inform' AND revoked_at IS NULL AND starts_at <= $1
ORDER BY id DESC
LIMIT 1";

const SELECT_SUBMISSION_RECEIPT: &str = "
SELECT request_digest, result_json
FROM submission_receipts
WHERE operation = $1
  AND member_id = $2
  AND agent_id = $3
  AND node_id = $4
  AND lease_epoch = $5
  AND submission_id = $6";

const INSERT_SUBMISSION_RECEIPT_WITH_KEPT: &str = "
INSERT INTO submission_receipts(
    operation, member_id, agent_id, node_id, lease_epoch, submission_id,
    request_digest, result_json, kept_node_id, kept_epoch
) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)
ON CONFLICT (operation, member_id, agent_id, node_id, lease_epoch, submission_id) DO NOTHING";

// SET expressions see the previous row. A LEASED -> LEASED takeover skips
// clear_participant_budget, while an OPEN node (including a kept child)
// must retain any preconfigured budget. Renewal uses a separate UPDATE.
pub(super) const CAS_CLAIM_NODE: &str = "
UPDATE nodes
SET status = 'LEASED',
    claimed_by = $1,
    model_id = $2,
    model_family = $3,
    harness = $4,
    harness_version = $5,
    lease_expires_at = $6,
    initial_activity_deadline_at = $7,
    session_deadline_at = CASE WHEN status = 'LEASED' THEN NULL ELSE session_deadline_at END,
    max_verify_attempts = CASE WHEN status = 'LEASED' THEN NULL ELSE max_verify_attempts END,
    token_budget = CASE WHEN status = 'LEASED' THEN NULL ELSE token_budget END,
    verify_attempts_used = CASE WHEN status = 'LEASED' THEN 0 ELSE verify_attempts_used END,
    lease_epoch = lease_epoch + 1
WHERE node_id = $8
  AND version = $9
  AND lease_epoch = $10
RETURNING node_id, task_id, version, lease_epoch, status, claimed_by,
          lease_expires_at, initial_activity_deadline_at, statement, imports,
          depends_on, draft_checkpoint, planner_guidance, difficulty,
          min_tier, preferred_tier";

pub(super) const INSERT_CONTRIBUTION_SESSION: &str = "
INSERT INTO contribution_sessions(
    task_id, node_id, node_version, lease_epoch, agent_id, member_key,
    model_id, model_family, harness, harness_version, started_at, last_activity_at, outcome
) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $11, 'ACTIVE')";

pub(super) const TOUCH_SESSION_ACTIVITY: &str = "
UPDATE contribution_sessions
SET last_activity_at = GREATEST(last_activity_at, $1)
WHERE node_id = $2 AND lease_epoch = $3 AND outcome = 'ACTIVE'";

pub(super) const CLOSE_SESSION_ON_TERMINAL: &str = "
UPDATE contribution_sessions
SET outcome = $1,
    last_activity_at = GREATEST(last_activity_at, $2),
    ended_at = $2,
    active_seconds = GREATEST(0.0, GREATEST(last_activity_at, $2) - started_at),
    reported_input_tokens = reported_input_tokens + $3::bigint,
    reported_output_tokens = reported_output_tokens + $4::bigint,
    reported_total_tokens = reported_total_tokens + $5::bigint
WHERE node_id = $6 AND lease_epoch = $7 AND outcome = 'ACTIVE'";
