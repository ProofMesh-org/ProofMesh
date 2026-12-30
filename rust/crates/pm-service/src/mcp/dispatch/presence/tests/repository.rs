use pm_data::{DataError, McpProverRepository, McpReadRepository, NodeWriteRepository};
use pm_domain::*;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

fn unused<T>() -> Result<T, DataError> {
    Err(DataError::Unavailable(
        "unused in dispatch presence test".into(),
    ))
}

#[derive(Clone)]
pub(super) struct RecRepo {
    pub(super) presence_writes: Arc<AtomicUsize>,
    pub(super) reported_failures: Arc<Mutex<Vec<ReportFailureRequest>>>,
    pub(super) renew_ok: Arc<Mutex<bool>>,
    pub(super) claim_next_lease: Arc<Mutex<Option<ClaimedNodeLease>>>,
    pub(super) claim_node_lease: Arc<Mutex<Option<ClaimedNodeLease>>>,
}

impl RecRepo {
    pub(super) fn new() -> Self {
        Self {
            presence_writes: Arc::new(AtomicUsize::new(0)),
            reported_failures: Arc::default(),
            renew_ok: Arc::new(Mutex::new(false)),
            claim_next_lease: Arc::new(Mutex::new(None)),
            claim_node_lease: Arc::new(Mutex::new(None)),
        }
    }
}

#[async_trait::async_trait]
impl McpReadRepository for RecRepo {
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
        Ok(Vec::new())
    }
    async fn lookup_submission_status(
        &self,
        _: &SubmissionReceiptKey,
    ) -> Result<SubmissionStatusSnapshot, DataError> {
        unused()
    }
}

#[async_trait::async_trait]
impl NodeWriteRepository for RecRepo {
    async fn claim_node(
        &self,
        req: &ClaimNodeRequest,
        _eligible: &pm_data::SkeletonEligibility<'_>,
    ) -> Result<ClaimedNodeLease, DataError> {
        match self.claim_node_lease.lock().unwrap().clone() {
            Some(lease) => Ok(lease),
            None => Err(DataError::NotFound(format!("node {}", req.node_id))),
        }
    }
    async fn claim_next_node(
        &self,
        _: &ClaimNextNodeRequest,
    ) -> Result<Option<ClaimedNodeLease>, DataError> {
        Ok(self.claim_next_lease.lock().unwrap().clone())
    }
    async fn renew_lease(&self, req: &RenewLeaseRequest) -> Result<LeaseStatusRecord, DataError> {
        if *self.renew_ok.lock().unwrap() {
            Ok(LeaseStatusRecord {
                node_id: req.node_id.clone(),
                status: "LEASED".into(),
                lease_expires_at: Some(req.now + req.lease_ttl_seconds),
                remaining_seconds: req.lease_ttl_seconds,
                ..Default::default()
            })
        } else {
            Err(DataError::NotFound(format!("node {}", req.node_id)))
        }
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
        req: &ReportFailureRequest,
    ) -> Result<ReportFailureOutcome, DataError> {
        self.reported_failures.lock().unwrap().push(req.clone());
        Ok(ReportFailureOutcome {
            failure_id: 1,
            node_id: req.node_id.clone(),
            status: "FAILED_FALSE".into(),
            released: req.release,
            counterexample_disposition: req.count_counterexample.as_ref().map(|_| "PENDING".into()),
            ..Default::default()
        })
    }
    async fn record_or_replay_submission_receipt(
        &self,
        _: &SubmissionReceiptKey,
        _: &str,
        _: &str,
    ) -> Result<SubmissionReceiptOutcome, DataError> {
        unused()
    }
    async fn post_note(&self, _: &PostNoteRequest) -> Result<TaskNoteRecord, DataError> {
        unused()
    }
    async fn list_notes(&self, _: &ListNotesQuery) -> Result<Vec<TaskNoteRecord>, DataError> {
        unused()
    }
    async fn report_presence(&self, _: &ReportPresenceRequest) -> Result<(), DataError> {
        self.presence_writes.fetch_add(1, Ordering::SeqCst);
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

impl McpProverRepository for RecRepo {}
