use super::*;

#[async_trait]
impl McpReadRepository for InMemoryHostRepo {
    async fn list_failure_history(
        &self,
        _: &ListFailureHistoryQuery,
        _: f64,
    ) -> Result<FailureHistoryPage, DataError> {
        unused_data()
    }
    async fn get_task_scope(&self, _: &str) -> Result<Option<TaskScopeRecord>, DataError> {
        unused_data()
    }
    async fn get_task_overview_bundle(
        &self,
        _: &str,
        _: f64,
    ) -> Result<Option<TaskOverviewBundle>, DataError> {
        unused_data()
    }
    async fn search_verified_lemmas(
        &self,
        _: &SearchVerifiedLemmasQuery,
    ) -> Result<Vec<VerifiedLemmaRecord>, DataError> {
        Ok(Vec::new())
    }
    async fn lookup_submission_status(
        &self,
        _: &SubmissionReceiptKey,
    ) -> Result<SubmissionStatusSnapshot, DataError> {
        unused_data()
    }
}

#[async_trait]
impl NodeWriteRepository for InMemoryHostRepo {
    async fn claim_node(
        &self,
        _: &ClaimNodeRequest,
        _: &pm_data::SkeletonEligibility<'_>,
    ) -> Result<ClaimedNodeLease, DataError> {
        unused_data()
    }
    async fn claim_next_node(
        &self,
        _: &ClaimNextNodeRequest,
    ) -> Result<Option<ClaimedNodeLease>, DataError> {
        unused_data()
    }
    async fn renew_lease(&self, _: &RenewLeaseRequest) -> Result<LeaseStatusRecord, DataError> {
        unused_data()
    }
    async fn get_lease_status(
        &self,
        _: &str,
        _: Option<&str>,
        _: f64,
    ) -> Result<Option<LeaseStatusRecord>, DataError> {
        unused_data()
    }
    async fn list_open_nodes_page(
        &self,
        _: &str,
        _: f64,
        _: Option<&str>,
        _: Option<i64>,
    ) -> Result<Vec<OpenNodeItem>, DataError> {
        unused_data()
    }
    async fn list_active_leases(&self, _: &str, _: f64) -> Result<Vec<MemberLeaseItem>, DataError> {
        unused_data()
    }
    async fn save_checkpoint(
        &self,
        _: &SaveCheckpointRequest,
    ) -> Result<SaveCheckpointOutcome, DataError> {
        unused_data()
    }
    async fn report_failure(
        &self,
        _: &ReportFailureRequest,
    ) -> Result<ReportFailureOutcome, DataError> {
        unused_data()
    }
    async fn record_or_replay_submission_receipt(
        &self,
        _: &SubmissionReceiptKey,
        _: &str,
        _: &str,
    ) -> Result<SubmissionReceiptOutcome, DataError> {
        unused_data()
    }
    async fn post_note(&self, _: &PostNoteRequest) -> Result<TaskNoteRecord, DataError> {
        unused_data()
    }
    async fn list_notes(&self, _: &ListNotesQuery) -> Result<Vec<TaskNoteRecord>, DataError> {
        unused_data()
    }
    async fn report_presence(&self, _: &ReportPresenceRequest) -> Result<(), DataError> {
        Ok(())
    }
    async fn lock_nodes_ascending(
        &self,
        _: &[String],
    ) -> Result<Vec<LockedNodeSnapshot>, DataError> {
        unused_data()
    }
    async fn enqueue_verification_job(
        &self,
        _: &EnqueueVerificationJobRequest,
    ) -> Result<PublicVerificationJobRecord, DataError> {
        unused_data()
    }
    async fn verification_job_owners(
        &self,
        _: &[String],
    ) -> Result<Vec<VerificationJobOwner>, DataError> {
        unused_data()
    }
    async fn get_verification_job(
        &self,
        _: &str,
        _: f64,
    ) -> Result<Option<PublicVerificationJobRecord>, DataError> {
        unused_data()
    }
    async fn commit_verified_proof(
        &self,
        _: &CommitVerifiedProofRequest,
    ) -> Result<CommitVerifiedProofOutcome, DataError> {
        unused_data()
    }
    async fn commit_decomposition(
        &self,
        _: &CommitDecompositionRequest,
    ) -> Result<CommitDecompositionOutcome, DataError> {
        unused_data()
    }
}

impl McpProverRepository for InMemoryHostRepo {}

#[async_trait]
impl TaskRepository for InMemoryHostRepo {
    async fn task_summaries(
        &self,
        _: f64,
        _: &TaskListFilter,
    ) -> Result<Vec<TaskSummaryRecord>, DataError> {
        unused_data()
    }
    async fn get_task(&self, _: &str) -> Result<Option<TaskRecord>, DataError> {
        unused_data()
    }
    async fn task_failure_history(
        &self,
        _: &str,
        _: f64,
    ) -> Result<Vec<TaskFailureClassRecord>, DataError> {
        unused_data()
    }
    async fn task_catalogue(
        &self,
        _: f64,
        _: &TaskListFilter,
    ) -> Result<
        (
            Vec<TaskSummaryRecord>,
            BTreeMap<String, Vec<NodeSummaryRecord>>,
            BTreeMap<String, Vec<TaskFailureClassRecord>>,
        ),
        DataError,
    > {
        unused_data()
    }
    async fn list_task_nodes(&self, _: &str, _: f64) -> Result<Vec<NodeSummaryRecord>, DataError> {
        unused_data()
    }
    async fn node_detail(&self, _: &str, _: &str) -> Result<Option<NodeDetailRecord>, DataError> {
        unused_data()
    }
    async fn list_task_notes(
        &self,
        _: &str,
        _: i64,
        _: Option<i64>,
        _: Option<&str>,
        _: Option<&str>,
    ) -> Result<(Vec<TaskNote>, i64), DataError> {
        unused_data()
    }
    async fn note_node_task(&self, _: &str) -> Result<Option<String>, DataError> {
        unused_data()
    }
}
