//! Phase 3 lock-free-schema proof-graph repository (`pm-data::repo::nodes`).
//!
//! ## Global Acyclic Lock-Ordering Invariant
//!
//! All write transactions in this module abolish the legacy SQLite-inherited
//! schema-wide `pg_advisory_xact_lock(hashtext(current_schema()))` and enforce
//! a strict global lock hierarchy to prevent AB-BA deadlocks.
//!
//! Claims, extensions and final reservations take applicable claim gates
//! before graph locks (member advisory lock, then `prover_instances` row).
//! They retain those gates through commit. Decompositions and structured
//! replans reserve new child IDs in advisory key order after any gates and
//! before taking graph row locks. Graph locks follow this order.
//!
//! 1. **`nodes` rows in strictly ascending `node_id` order**
//!    (`ORDER BY node_id ASC FOR UPDATE`, or `FOR UPDATE OF n SKIP LOCKED` for
//!    `claim_next_node`).
//! 2. **Single `tasks` row second (`SELECT ... FROM tasks WHERE task_id = $1 FOR UPDATE` or `FOR SHARE`)**
//!    — acquired ONLY after the required `nodes` row locks when serializing
//!    task-scoped invariants:
//!    - `claim_node` / `claim_next_node`: `tasks FOR SHARE` re-verification of
//!      `status`, `dispatch_enabled`, and `tags` against concurrent pause/archive;
//!    - `commit_verified_proof`: terminal readiness & `tasks.merge_version` bump;
//!    - `commit_decomposition`: live dependency and child graph validation.
//!
//! No transaction in this repository ever locks `tasks` before `nodes`.
//! Ordinary lease mutations enforce optimistic CAS fencing on `claimed_by`,
//! `lease_epoch`, `version`, and `lease_expires_at > now`, backed by
//! `submission_receipts` disconnect replay and PostgreSQL `gen_random_uuid()`
//! cryptographically random job/submission IDs. A final proof instead owns
//! a VERIFYING lock through its job ID, original holder, epoch and version.

mod child_ids;
mod claim;
mod decomposition;
pub(super) mod member_quota;
mod overview;
mod preemption;
mod proof_quota;
mod prover_rpc;
mod receipts;
mod verification;

pub(super) use child_ids::lock_new_child_ids;
pub(super) use decomposition::{
    effective_child_routing, execute_commit_decomposition_in_tx, has_single_unresolved_new_child,
};
pub use prover_rpc::McpProverRepository;
use receipts::{
    capped_expiry, current_schedule_policy, decode_claimed_lease, decode_json_vec,
    effective_total_tokens, insert_receipt_with_kept, schedule_permits_task, CAS_CLAIM_NODE,
    CLOSE_SESSION_ON_TERMINAL, INSERT_CONTRIBUTION_SESSION, TOUCH_SESSION_ACTIVITY,
};
pub(super) use receipts::{check_receipt_replay, insert_receipt, ReceiptKey};
pub(super) use verification::execute_commit_verified_proof_in_tx;

use super::*;
use async_trait::async_trait;

#[async_trait]
pub trait NodeWriteRepository: McpReadRepository + Send + Sync {
    /// A single authorized job, or only this caller's in-flight finals.
    async fn proof_quota(
        &self,
        _member: Option<&str>,
        _agent: Option<&str>,
        _instance: Option<&str>,
        _job_id: Option<&str>,
    ) -> Result<Vec<ProofQuota>, DataError> {
        Ok(Vec::new())
    }

    async fn release_after_submit(
        &self,
        _member: &str,
        _agent: Option<&str>,
        _instance: Option<&str>,
        _job_id: &str,
        _now: f64,
    ) -> Result<ProofQuota, DataError> {
        Err(DataError::Unavailable("proof quota unavailable".into()))
    }

    async fn claim_node(
        &self,
        req: &ClaimNodeRequest,
        eligible: &SkeletonEligibility<'_>,
    ) -> Result<ClaimedNodeLease, DataError>;

    async fn claim_next_node(
        &self,
        req: &ClaimNextNodeRequest,
    ) -> Result<Option<ClaimedNodeLease>, DataError>;

    async fn current_schedule_mode(&self, _now: f64) -> Result<String, DataError> {
        Ok("normal".into())
    }

    async fn renew_lease(&self, req: &RenewLeaseRequest) -> Result<LeaseStatusRecord, DataError>;

    async fn request_preemption(
        &self,
        req: &RequestPreemption,
        eligible: &SkeletonEligibility<'_>,
    ) -> Result<PreemptionRecord, DataError> {
        let _ = (req, eligible);
        Err(DataError::Unavailable(
            "lease preemption is not wired".into(),
        ))
    }

    async fn execute_preemption(
        &self,
        req: &ClaimNodeRequest,
        eligible: &SkeletonEligibility<'_>,
    ) -> Result<PreemptionRecord, DataError> {
        let _ = (req, eligible);
        Err(DataError::Unavailable(
            "lease preemption is not wired".into(),
        ))
    }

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
    ) -> Result<Vec<OpenNodeItem>, DataError> {
        self.list_open_nodes_page(task_id, now, None, None).await
    }

    async fn list_open_nodes_page(
        &self,
        task_id: &str,
        now: f64,
        after_node_id: Option<&str>,
        limit: Option<i64>,
    ) -> Result<Vec<OpenNodeItem>, DataError>;

    /// Stored bytes and current merge mode for a task already visible to the caller.
    async fn lean_fragment_usage(
        &self,
        _task_id: &str,
    ) -> Result<Option<(usize, String)>, DataError> {
        Ok(None)
    }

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
    async fn proof_quota(
        &self,
        member: Option<&str>,
        agent: Option<&str>,
        instance: Option<&str>,
        job_id: Option<&str>,
    ) -> Result<Vec<ProofQuota>, DataError> {
        proof_quota::read(self, member, agent, instance, job_id).await
    }

    async fn release_after_submit(
        &self,
        member: &str,
        agent: Option<&str>,
        instance: Option<&str>,
        job_id: &str,
        now: f64,
    ) -> Result<ProofQuota, DataError> {
        proof_quota::release(self, member, agent, instance, job_id, now).await
    }

    async fn claim_node(
        &self,
        req: &ClaimNodeRequest,
        eligible: &SkeletonEligibility<'_>,
    ) -> Result<ClaimedNodeLease, DataError> {
        claim::claim_node(self, req, eligible).await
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

    async fn request_preemption(
        &self,
        req: &RequestPreemption,
        eligible: &SkeletonEligibility<'_>,
    ) -> Result<PreemptionRecord, DataError> {
        preemption::request_preemption(self, req, eligible).await
    }

    async fn execute_preemption(
        &self,
        req: &ClaimNodeRequest,
        eligible: &SkeletonEligibility<'_>,
    ) -> Result<PreemptionRecord, DataError> {
        preemption::execute_preemption(self, req, eligible).await
    }

    async fn get_lease_status(
        &self,
        node_id: &str,
        agent_id: Option<&str>,
        now: f64,
    ) -> Result<Option<LeaseStatusRecord>, DataError> {
        claim::get_lease_status(self, node_id, agent_id, now).await
    }

    async fn list_open_nodes_page(
        &self,
        task_id: &str,
        now: f64,
        after_node_id: Option<&str>,
        limit: Option<i64>,
    ) -> Result<Vec<OpenNodeItem>, DataError> {
        claim::list_open_nodes(self, task_id, now, after_node_id, limit).await
    }

    async fn lean_fragment_usage(
        &self,
        task_id: &str,
    ) -> Result<Option<(usize, String)>, DataError> {
        overview::lean_fragment_usage(self, task_id).await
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
