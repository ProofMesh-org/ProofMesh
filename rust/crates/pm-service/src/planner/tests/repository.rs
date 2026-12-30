use async_trait::async_trait;
use pm_data::{
    DataError, McpProverRepository, McpReadRepository, NodeWriteRepository, PlannerWriteRepository,
    RuntimeSettingsRepository,
};
use pm_domain::*;
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

fn unused_data<T>() -> Result<T, DataError> {
    Err(DataError::Unavailable("unused in planner unit test".into()))
}

fn unused_domain<T>() -> Result<T, DomainError> {
    Err(DomainError::ServiceUnavailable(
        "unused in planner unit test".into(),
    ))
}

#[derive(Clone, Default)]
pub(super) struct InMemoryPlannerRepo {
    settings: Arc<Mutex<BTreeMap<String, RuntimeSettingRecord>>>,
    created_tasks: Arc<Mutex<Vec<String>>>,
    policy_updates: Arc<Mutex<Vec<UpdateTaskPolicyDbParams>>>,
}

impl InMemoryPlannerRepo {
    pub(super) fn set_setting(&self, name: &str, value_json: &str, version: i64) {
        self.settings.lock().unwrap().insert(
            name.to_string(),
            RuntimeSettingRecord {
                name: name.to_string(),
                value_json: value_json.to_string(),
                version,
            },
        );
    }

    pub(super) fn clear_setting(&self, name: &str) {
        self.settings.lock().unwrap().remove(name);
    }

    pub(super) fn created_count(&self) -> usize {
        self.created_tasks.lock().unwrap().len()
    }

    pub(super) fn last_policy_update(&self) -> UpdateTaskPolicyDbParams {
        self.policy_updates.lock().unwrap().last().cloned().unwrap()
    }
}

#[async_trait]
impl RuntimeSettingsRepository for InMemoryPlannerRepo {
    async fn read_runtime_setting(
        &self,
        name: &str,
    ) -> Result<Option<RuntimeSettingRecord>, DataError> {
        Ok(self.settings.lock().unwrap().get(name).cloned())
    }

    async fn read_runtime_settings(
        &self,
        names: &[&str],
    ) -> Result<BTreeMap<String, RuntimeSettingRecord>, DataError> {
        let map = self.settings.lock().unwrap();
        Ok(names
            .iter()
            .filter_map(|&name| map.get(name).cloned().map(|rec| (name.to_string(), rec)))
            .collect())
    }

    async fn save_runtime_setting_cas(
        &self,
        name: &str,
        expected_version: i64,
        value_json: &str,
    ) -> Result<RuntimeSettingRecord, DataError> {
        let mut map = self.settings.lock().unwrap();
        let current_version = map.get(name).map_or(0, |r| r.version);
        if current_version != expected_version {
            return Err(DataError::Conflict("version mismatch".into()));
        }
        let rec = RuntimeSettingRecord {
            name: name.to_string(),
            value_json: value_json.to_string(),
            version: current_version + 1,
        };
        map.insert(name.to_string(), rec.clone());
        Ok(rec)
    }
}

#[async_trait]
impl PlannerWriteRepository for InMemoryPlannerRepo {
    async fn replan_node(
        &self,
        _: &PlannerActor,
        _: &ResetNodeReplanRequest,
    ) -> Result<ResetNodeReplanResult, DomainError> {
        unused_domain()
    }

    async fn review_count_counterexample(
        &self,
        _: &PlannerActor,
        req: &ReviewCountCounterexampleRequest,
    ) -> Result<ReviewCountCounterexampleResult, DomainError> {
        assert_eq!(req.review_note, "reproduced n=38");
        Ok(ReviewCountCounterexampleResult {
            node_id: req.node_id.clone(),
            version: 1,
            failure_id: req.failure_id,
            disposition: if req.confirm {
                "CONFIRMED"
            } else {
                "DISMISSED"
            }
            .into(),
            status: if req.confirm { "NEEDS_REPLAN" } else { "OPEN" }.into(),
        })
    }

    async fn create_root_task(
        &self,
        params: &CreateTaskDbParams,
    ) -> Result<TaskPolicyMetadata, DomainError> {
        self.created_tasks
            .lock()
            .unwrap()
            .push(params.task_id.clone());
        Ok(TaskPolicyMetadata {
            task_id: params.task_id.clone(),
            module_name: params.module_name.clone(),
            status: "ACTIVE".into(),
            backend: params.backend.clone(),
            owner_planner: params.owner_planner.clone(),
            co_planners: params.co_planners.clone(),
            priority: params.priority,
            tags: params.tags.clone(),
            dispatch_enabled: params.dispatch_enabled,
            pause_reason: None,
        })
    }

    async fn update_task_policy(
        &self,
        params: &UpdateTaskPolicyDbParams,
    ) -> Result<TaskPolicyMetadata, DomainError> {
        self.policy_updates.lock().unwrap().push(params.clone());
        Ok(TaskPolicyMetadata {
            task_id: params.task_id.clone(),
            module_name: "Demo.Task".into(),
            status: "ACTIVE".into(),
            backend: "lean".into(),
            owner_planner: params.actor.member_id.clone(),
            co_planners: Vec::new(),
            priority: params.priority.unwrap_or(10),
            tags: params.tags.clone().unwrap_or_default(),
            dispatch_enabled: params.dispatch_enabled.unwrap_or(true),
            pause_reason: None,
        })
    }

    async fn set_node_guidance(
        &self,
        _: &PlannerActor,
        _: &str,
        _: &str,
        _: Option<&GuidanceBaseline>,
    ) -> Result<SetNodeGuidanceResult, DomainError> {
        unused_domain()
    }

    async fn set_node_routing(
        &self,
        _: &SetNodeRoutingDbParams,
    ) -> Result<SetNodeRoutingResult, DomainError> {
        unused_domain()
    }

    async fn set_node_dispatch(
        &self,
        _: &SetNodeDispatchDbParams,
    ) -> Result<SetNodeDispatchResult, DomainError> {
        unused_domain()
    }

    async fn force_release_node(
        &self,
        _: &PlannerActor,
        _: &str,
        _: &str,
        _: Option<i32>,
        _: f64,
    ) -> Result<ForceReleaseNodeResult, DomainError> {
        unused_domain()
    }

    async fn resolve_failure_aggregate(
        &self,
        _: &PlannerActor,
        _: i64,
        _: &str,
        _: f64,
    ) -> Result<ResolveFailureAggregateResult, DomainError> {
        unused_domain()
    }

    async fn node_task_id(&self, _: &str) -> Result<Option<String>, DomainError> {
        unused_domain()
    }

    async fn reject_replan_proposal(
        &self,
        _: &PlannerActor,
        _: &str,
        _: &str,
        _: &str,
        _: f64,
    ) -> Result<RejectReplanProposalResult, DomainError> {
        unused_domain()
    }

    async fn insert_replan_proposal(&self, _: &ProposeReplanRequest) -> Result<Value, DomainError> {
        unused_domain()
    }

    async fn get_replan_proposal(
        &self,
        _: &str,
    ) -> Result<Option<ReplanProposalDetail>, DomainError> {
        unused_domain()
    }

    async fn list_replan_proposals_detail(
        &self,
        _: &str,
        _: Option<&str>,
    ) -> Result<Vec<ReplanProposalDetail>, DomainError> {
        unused_domain()
    }

    async fn authorize_task_management(
        &self,
        _: &PlannerActor,
        _: &str,
    ) -> Result<(), DomainError> {
        Ok(())
    }

    async fn apply_replan_decomposition(
        &self,
        _: &PlannerActor,
        _: &ApplyReplanDecompositionRequest,
    ) -> Result<Value, DomainError> {
        unused_domain()
    }

    async fn supersede_stale_replan_proposal(
        &self,
        _: &PlannerActor,
        _: &str,
    ) -> Result<bool, DomainError> {
        unused_domain()
    }
}

#[async_trait]
impl McpReadRepository for InMemoryPlannerRepo {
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
impl NodeWriteRepository for InMemoryPlannerRepo {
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

impl McpProverRepository for InMemoryPlannerRepo {}
