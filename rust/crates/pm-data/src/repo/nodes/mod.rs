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
//!    - `commit_decomposition`: shared-child (`node_edges`) DAG acyclicity checks.
//!
//! No transaction in this repository ever locks `tasks` before `nodes`.
//! Every lease mutation enforces optimistic CAS fencing on `claimed_by`,
//! `lease_epoch`, `version`, and `lease_expires_at > now`, backed by
//! `submission_receipts` disconnect replay and PostgreSQL `gen_random_uuid()`
//! cryptographically random job/submission IDs.

mod claim;
mod decomposition;
mod overview;
mod verification;

pub(crate) use verification::{
    is_awaiting_worker, is_caller_authorized_for_job, is_implicit_recoverable,
    is_resumable_failed_job, merge_settled_worker_verdict, NodeBudgetSnapshot, WorkerJobVerdict,
};

use super::*;
use async_trait::async_trait;
use sqlx::{postgres::PgRow, Row};

pub(super) const PAUSED_TAG: &str = "goldbach:catalogue-paused";

#[async_trait]
pub trait NodeWriteRepository: McpReadRepository + Send + Sync {
    async fn claim_node(&self, req: &ClaimNodeRequest) -> Result<ClaimedNodeLease, DataError>;

    async fn claim_next_node(
        &self,
        req: &ClaimNextNodeRequest,
    ) -> Result<Option<ClaimedNodeLease>, DataError>;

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
/// `get_allowed_import_signatures`, `search_task_imports`, `search_toolkit_catalog`).
#[async_trait]
pub trait McpReadRepository: Send + Sync {
    /// Fetch frozen import scope for a single task (read-only).
    async fn get_task_scope(&self, task_id: &str) -> Result<Option<TaskScopeRecord>, DataError>;

    /// Fetch read-only task overview bundle for `get_task_overview`.
    async fn get_task_overview_bundle(
        &self,
        task_id: &str,
        now: f64,
    ) -> Result<Option<TaskOverviewBundle>, DataError>;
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
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut tx = self.pool.begin_read_only().await?;
        let rows = sqlx::query(
            "SELECT job_id, authenticated_member, instance_session
        FROM public_verification_jobs WHERE job_id = ANY($1)",
        )
        .bind(ids)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        rows.into_iter()
            .map(|row| {
                Ok(VerificationJobOwner {
                    job_id: row.try_get("job_id")?,
                    authenticated_member: row.try_get("authenticated_member")?,
                    instance_session: row.try_get("instance_session")?,
                })
            })
            .collect()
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
WHERE action <> 'inform' AND starts_at <= $1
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
