use crate::repo::SkeletonEligibility;
use crate::DataError;
use async_trait::async_trait;
use pm_domain::*;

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
