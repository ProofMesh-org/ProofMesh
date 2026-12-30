use pm_data::{DataError, McpProverRepository, McpReadRepository, NodeWriteRepository};
use pm_domain::{
    ClaimNextNodeRequest, ClaimNodeRequest, ClaimedNodeLease, CommitDecompositionOutcome,
    CommitDecompositionRequest, CommitVerifiedProofOutcome, CommitVerifiedProofRequest,
    EnqueueVerificationJobRequest, FailureHistoryPage, LeaseStatusRecord, ListFailureHistoryQuery,
    ListNotesQuery, LockedNodeSnapshot, MemberLeaseItem, OpenNodeItem, PostNoteRequest,
    PublicVerificationJobRecord, RenewLeaseRequest, ReportFailureOutcome, ReportFailureRequest,
    ReportPresenceRequest, SaveCheckpointOutcome, SaveCheckpointRequest, SearchVerifiedLemmasQuery,
    SubmissionReceiptKey, SubmissionReceiptOutcome, SubmissionStatusSnapshot, TaskNoteRecord,
    TaskOverviewBundle, TaskScopeRecord, VerificationJobOwner, VerifiedLemmaRecord,
};
use std::sync::{Arc, Mutex};

fn unused<T>() -> Result<T, DataError> {
    Err(DataError::Unavailable("unused in notes unit test".into()))
}

#[derive(Clone, Default)]
pub(super) struct NoteTestRepo {
    pub(super) notes: Arc<Mutex<Vec<TaskNoteRecord>>>,
    pub(super) posted: Arc<Mutex<Vec<PostNoteRequest>>>,
}

#[async_trait::async_trait]
impl McpReadRepository for NoteTestRepo {
    async fn list_failure_history(
        &self,
        _: &ListFailureHistoryQuery,
        _: f64,
    ) -> Result<FailureHistoryPage, DataError> {
        unused()
    }
    async fn get_task_scope(&self, _: &str) -> Result<Option<TaskScopeRecord>, DataError> {
        unused()
    }
    async fn get_task_overview_bundle(
        &self,
        _: &str,
        _: f64,
    ) -> Result<Option<TaskOverviewBundle>, DataError> {
        unused()
    }
    async fn search_verified_lemmas(
        &self,
        _: &SearchVerifiedLemmasQuery,
    ) -> Result<Vec<VerifiedLemmaRecord>, DataError> {
        unused()
    }
    async fn lookup_submission_status(
        &self,
        _: &SubmissionReceiptKey,
    ) -> Result<SubmissionStatusSnapshot, DataError> {
        unused()
    }
}

#[async_trait::async_trait]
impl NodeWriteRepository for NoteTestRepo {
    async fn claim_node(
        &self,
        _: &ClaimNodeRequest,
        _: &pm_data::SkeletonEligibility<'_>,
    ) -> Result<ClaimedNodeLease, DataError> {
        unused()
    }
    async fn claim_next_node(
        &self,
        _: &ClaimNextNodeRequest,
    ) -> Result<Option<ClaimedNodeLease>, DataError> {
        unused()
    }
    async fn renew_lease(&self, _: &RenewLeaseRequest) -> Result<LeaseStatusRecord, DataError> {
        unused()
    }
    async fn get_lease_status(
        &self,
        _: &str,
        _: Option<&str>,
        _: f64,
    ) -> Result<Option<LeaseStatusRecord>, DataError> {
        unused()
    }
    async fn list_open_nodes_page(
        &self,
        _: &str,
        _: f64,
        _: Option<&str>,
        _: Option<i64>,
    ) -> Result<Vec<OpenNodeItem>, DataError> {
        unused()
    }
    async fn list_active_leases(&self, _: &str, _: f64) -> Result<Vec<MemberLeaseItem>, DataError> {
        unused()
    }
    async fn save_checkpoint(
        &self,
        _: &SaveCheckpointRequest,
    ) -> Result<SaveCheckpointOutcome, DataError> {
        unused()
    }
    async fn report_failure(
        &self,
        _: &ReportFailureRequest,
    ) -> Result<ReportFailureOutcome, DataError> {
        unused()
    }
    async fn record_or_replay_submission_receipt(
        &self,
        _: &SubmissionReceiptKey,
        _: &str,
        _: &str,
    ) -> Result<SubmissionReceiptOutcome, DataError> {
        unused()
    }
    async fn post_note(&self, req: &PostNoteRequest) -> Result<TaskNoteRecord, DataError> {
        let mut posted = self.posted.lock().unwrap();
        let note_id = (posted.len() + 1) as i64;
        posted.push(req.clone());
        Ok(TaskNoteRecord {
            note_id,
            task_id: req.task_id.clone(),
            node_id: req.node_id.clone(),
            author_member: req.author_member.clone(),
            author_role: req.author_role.clone(),
            kind: req.kind.clone(),
            authority: req.authority.clone(),
            content: req.content.clone(),
            created_at: req.now,
        })
    }
    async fn list_notes(&self, query: &ListNotesQuery) -> Result<Vec<TaskNoteRecord>, DataError> {
        let notes = self.notes.lock().unwrap();
        Ok(notes
            .iter()
            .filter(|n| n.task_id == query.task_id && n.note_id > query.after_note_id)
            .take(query.limit as usize)
            .cloned()
            .collect())
    }
    async fn report_presence(&self, _: &ReportPresenceRequest) -> Result<(), DataError> {
        Ok(())
    }
    async fn lock_nodes_ascending(
        &self,
        _: &[String],
    ) -> Result<Vec<LockedNodeSnapshot>, DataError> {
        unused()
    }
    async fn enqueue_verification_job(
        &self,
        _: &EnqueueVerificationJobRequest,
    ) -> Result<PublicVerificationJobRecord, DataError> {
        unused()
    }
    async fn verification_job_owners(
        &self,
        _: &[String],
    ) -> Result<Vec<VerificationJobOwner>, DataError> {
        unused()
    }
    async fn get_verification_job(
        &self,
        _: &str,
        _: f64,
    ) -> Result<Option<PublicVerificationJobRecord>, DataError> {
        unused()
    }
    async fn commit_verified_proof(
        &self,
        _: &CommitVerifiedProofRequest,
    ) -> Result<CommitVerifiedProofOutcome, DataError> {
        unused()
    }
    async fn commit_decomposition(
        &self,
        _: &CommitDecompositionRequest,
    ) -> Result<CommitDecompositionOutcome, DataError> {
        unused()
    }
}

impl McpProverRepository for NoteTestRepo {}
