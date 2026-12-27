use pm_data::{
    ClusterRepository, DataError, McpProverRepository, McpReadRepository, NodeWriteRepository,
};
use pm_domain::*;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

#[derive(Clone)]
pub(super) struct StubRepo {
    pub(super) presence: Arc<Mutex<BTreeMap<String, MemberPresenceRecord>>>,
    pub(super) leases: Arc<Mutex<Vec<ActiveLeaseRecord>>>,
    pub(super) recent_notes: Arc<Mutex<Vec<TaskNote>>>,
    pub(super) contributions: Arc<Mutex<ContributionInputs>>,
    pub(super) renew_ok: Arc<Mutex<bool>>,
    pub(super) total_calls: Arc<AtomicUsize>,
    pub(super) presence_writes: Arc<AtomicUsize>,
    pub(super) presence_fail: Arc<Mutex<bool>>,
}

impl StubRepo {
    pub(super) fn new() -> Self {
        Self {
            presence: Arc::new(Mutex::new(BTreeMap::new())),
            leases: Arc::new(Mutex::new(Vec::new())),
            recent_notes: Arc::new(Mutex::new(Vec::new())),
            contributions: Arc::new(Mutex::new(ContributionInputs::default())),
            renew_ok: Arc::new(Mutex::new(false)),
            total_calls: Arc::new(AtomicUsize::new(0)),
            presence_writes: Arc::new(AtomicUsize::new(0)),
            presence_fail: Arc::new(Mutex::new(false)),
        }
    }

    fn bump(&self) {
        self.total_calls.fetch_add(1, Ordering::SeqCst);
    }

    pub(super) fn seed_lease(&self, node_id: &str, member: &str, expires_at: f64) {
        self.leases.lock().unwrap().push(ActiveLeaseRecord {
            node_id: node_id.into(),
            task_id: "task-1".into(),
            claimed_by: Some(format!("{member}:1")),
            model_id: "model-x".into(),
            model_family: None,
            harness: Some("cli".into()),
            lease_expires_at: expires_at,
            lease_epoch: 3,
            member_key: Some(member.into()),
            last_seen_at: None,
            last_action: "claim_node".into(),
        });
    }

    pub(super) fn raw(&self, now: f64, window: f64, private: bool) -> ClusterLiveRaw {
        let presence = self
            .presence
            .lock()
            .unwrap()
            .values()
            .filter(|p| p.last_seen_at >= now - window)
            .cloned()
            .collect();
        let active_leases = self
            .leases
            .lock()
            .unwrap()
            .iter()
            .filter(|l| l.lease_expires_at > now)
            .cloned()
            .collect();
        ClusterLiveRaw {
            presence,
            active_leases,
            recent_notes: if private {
                self.recent_notes.lock().unwrap().clone()
            } else {
                Vec::new()
            },
            contributions: self.contributions.lock().unwrap().clone(),
            ..Default::default()
        }
    }
}

fn unused<T>() -> Result<T, DataError> {
    Err(DataError::Unavailable(
        "unused in presence unit test".into(),
    ))
}

#[async_trait::async_trait]
impl McpReadRepository for StubRepo {
    async fn list_failure_history(
        &self,
        _query: &ListFailureHistoryQuery,
        _now: f64,
    ) -> Result<FailureHistoryPage, DataError> {
        self.bump();
        unused()
    }
    async fn get_task_scope(&self, _task_id: &str) -> Result<Option<TaskScopeRecord>, DataError> {
        self.bump();
        unused()
    }
    async fn get_task_overview_bundle(
        &self,
        _task_id: &str,
        _now: f64,
    ) -> Result<Option<TaskOverviewBundle>, DataError> {
        self.bump();
        unused()
    }
    async fn search_verified_lemmas(
        &self,
        _query: &SearchVerifiedLemmasQuery,
    ) -> Result<Vec<VerifiedLemmaRecord>, DataError> {
        self.bump();
        Ok(Vec::new())
    }
    async fn lookup_submission_status(
        &self,
        _key: &SubmissionReceiptKey,
    ) -> Result<SubmissionStatusSnapshot, DataError> {
        self.bump();
        unused()
    }
}

#[async_trait::async_trait]
impl NodeWriteRepository for StubRepo {
    async fn claim_node(
        &self,
        _req: &ClaimNodeRequest,
        _eligible: &pm_data::SkeletonEligibility<'_>,
    ) -> Result<ClaimedNodeLease, DataError> {
        self.bump();
        unused()
    }
    async fn claim_next_node(
        &self,
        _req: &ClaimNextNodeRequest,
    ) -> Result<Option<ClaimedNodeLease>, DataError> {
        self.bump();
        Ok(None)
    }
    async fn renew_lease(&self, req: &RenewLeaseRequest) -> Result<LeaseStatusRecord, DataError> {
        self.bump();
        if !*self.renew_ok.lock().unwrap() {
            return Err(DataError::NotFound(format!("node {}", req.node_id)));
        }
        Ok(LeaseStatusRecord {
            node_id: req.node_id.clone(),
            task_id: "task-1".into(),
            status: "LEASED".into(),
            version: 1,
            lease_epoch: req.lease_epoch.unwrap_or(1),
            claimed_by: Some(req.agent_id.clone()),
            lease_expires_at: Some(req.now + req.lease_ttl_seconds),
            remaining_seconds: req.lease_ttl_seconds,
            ..Default::default()
        })
    }
    async fn get_lease_status(
        &self,
        _node_id: &str,
        _agent_id: Option<&str>,
        _now: f64,
    ) -> Result<Option<LeaseStatusRecord>, DataError> {
        self.bump();
        unused()
    }
    async fn list_open_nodes_page(
        &self,
        _task_id: &str,
        _now: f64,
        _after_node_id: Option<&str>,
        _limit: Option<i64>,
    ) -> Result<Vec<OpenNodeItem>, DataError> {
        self.bump();
        unused()
    }
    async fn list_active_leases(
        &self,
        _member_key: &str,
        _now: f64,
    ) -> Result<Vec<MemberLeaseItem>, DataError> {
        self.bump();
        unused()
    }
    async fn save_checkpoint(
        &self,
        _req: &SaveCheckpointRequest,
    ) -> Result<SaveCheckpointOutcome, DataError> {
        self.bump();
        unused()
    }
    async fn report_failure(
        &self,
        _req: &ReportFailureRequest,
    ) -> Result<ReportFailureOutcome, DataError> {
        self.bump();
        unused()
    }
    async fn record_or_replay_submission_receipt(
        &self,
        _key: &SubmissionReceiptKey,
        _request_digest: &str,
        _result_json: &str,
    ) -> Result<SubmissionReceiptOutcome, DataError> {
        self.bump();
        unused()
    }
    async fn post_note(&self, _req: &PostNoteRequest) -> Result<TaskNoteRecord, DataError> {
        self.bump();
        unused()
    }
    async fn list_notes(&self, _query: &ListNotesQuery) -> Result<Vec<TaskNoteRecord>, DataError> {
        self.bump();
        unused()
    }
    async fn report_presence(&self, req: &ReportPresenceRequest) -> Result<(), DataError> {
        self.bump();
        if *self.presence_fail.lock().unwrap() {
            return Err(DataError::Unavailable("presence write failed".into()));
        }
        self.presence_writes.fetch_add(1, Ordering::SeqCst);
        let mut rows = self.presence.lock().unwrap();
        let prior = rows.remove(&req.member_key);
        let keep = |incoming: &str, stored: Option<&String>| {
            if !incoming.is_empty() && incoming != "unknown" {
                incoming.to_string()
            } else {
                stored.cloned().unwrap_or_else(|| incoming.to_string())
            }
        };
        let harness = keep(&req.harness, prior.as_ref().map(|p| &p.harness));
        let model_id = keep(&req.model_id, prior.as_ref().map(|p| &p.model_id));
        rows.insert(
            req.member_key.clone(),
            MemberPresenceRecord {
                member_key: req.member_key.clone(),
                role: req.role.clone(),
                roles: req.roles.clone(),
                harness,
                model_id,
                last_seen_at: req.now,
                last_action: req.last_action.clone(),
            },
        );
        Ok(())
    }
    async fn lock_nodes_ascending(
        &self,
        _node_ids: &[String],
    ) -> Result<Vec<LockedNodeSnapshot>, DataError> {
        self.bump();
        unused()
    }
    async fn enqueue_verification_job(
        &self,
        req: &EnqueueVerificationJobRequest,
    ) -> Result<PublicVerificationJobRecord, DataError> {
        self.bump();
        Ok(PublicVerificationJobRecord {
            job_id: "vj_stub".into(),
            operation: req.operation.clone(),
            status: "QUEUED".into(),
            pending: true,
            node_id: req.node_id.clone(),
            node_version: 1,
            lease_epoch: req.lease_epoch.unwrap_or(1),
            submission_id: req.submission_id.clone().unwrap_or_default(),
            authenticated_member: req.authenticated_member.clone(),
            instance_session: req.instance_session.clone(),
            explicit_submission: req.explicit_submission,
            result_json: None,
            exception_type: None,
        })
    }
    async fn verification_job_owners(
        &self,
        _ids: &[String],
    ) -> Result<Vec<VerificationJobOwner>, DataError> {
        self.bump();
        unused()
    }
    async fn get_verification_job(
        &self,
        _job_id: &str,
        _now: f64,
    ) -> Result<Option<PublicVerificationJobRecord>, DataError> {
        self.bump();
        unused()
    }
    async fn commit_verified_proof(
        &self,
        _req: &CommitVerifiedProofRequest,
    ) -> Result<CommitVerifiedProofOutcome, DataError> {
        self.bump();
        unused()
    }
    async fn commit_decomposition(
        &self,
        _req: &CommitDecompositionRequest,
    ) -> Result<CommitDecompositionOutcome, DataError> {
        self.bump();
        unused()
    }
}

impl McpProverRepository for StubRepo {}

#[async_trait::async_trait]
impl ClusterRepository for StubRepo {
    async fn health_check(&self) -> Result<(), DataError> {
        self.bump();
        Ok(())
    }
    async fn maintenance(&self) -> Result<MaintenanceState, DataError> {
        self.bump();
        Ok(MaintenanceState::default())
    }
    async fn schedule_policy(&self, _now: f64) -> Result<SchedulePolicyRecord, DataError> {
        self.bump();
        Ok(SchedulePolicyRecord::default())
    }
    async fn notice_feed(
        &self,
        _now: f64,
        _query: &NoticeFeedQuery,
    ) -> Result<Vec<SiteNoticeRecord>, DataError> {
        self.bump();
        Ok(Vec::new())
    }
    async fn cluster_live_snapshot(
        &self,
        now: f64,
        online_window_seconds: f64,
    ) -> Result<ClusterLiveRaw, DataError> {
        self.bump();
        Ok(self.raw(now, online_window_seconds, false))
    }
    async fn live_projection_with_details(
        &self,
        now: f64,
        online_window_seconds: f64,
        private: bool,
        _task_details: bool,
    ) -> Result<ClusterLiveRaw, DataError> {
        self.bump();
        Ok(self.raw(now, online_window_seconds, private))
    }
    async fn dispatch_tasks(&self, _backend: &str) -> Result<Vec<DispatchTaskRow>, DataError> {
        self.bump();
        Ok(Vec::new())
    }
    async fn dispatch_read_batch(
        &self,
        _task_ids: &[String],
        _now: f64,
        _include_failures: bool,
        _include_holes: bool,
    ) -> Result<pm_domain::DispatchReadBatch, DataError> {
        self.bump();
        Ok(Default::default())
    }
    async fn broadcasts_overview(&self, _now: f64) -> Result<BroadcastOverviewRaw, DataError> {
        self.bump();
        Ok(BroadcastOverviewRaw::default())
    }
}
