use super::*;

#[async_trait]
impl AuthRepository for InMemoryHostRepo {
    async fn member_token(&self, _: &str, _: f64) -> Result<Option<MemberTokenRecord>, DataError> {
        Ok(None)
    }
    async fn github_member(&self, _: &str) -> Result<Option<GitHubMemberRecord>, DataError> {
        Ok(None)
    }
    async fn github_session(
        &self,
        _: &str,
        _: f64,
    ) -> Result<Option<GitHubSessionRecord>, DataError> {
        Ok(None)
    }
    async fn prover_instance(&self, _: &str) -> Result<Option<ProverInstanceRecord>, DataError> {
        Ok(None)
    }
}

#[async_trait]
impl RuntimeSettingsRepository for InMemoryHostRepo {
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
            .filter_map(|&n| map.get(n).cloned().map(|r| (n.to_string(), r)))
            .collect())
    }
    async fn save_runtime_setting_cas(
        &self,
        name: &str,
        expected_version: i64,
        value_json: &str,
    ) -> Result<RuntimeSettingRecord, DataError> {
        let mut map = self.settings.lock().unwrap();
        let current = map.get(name).map_or(0, |r| r.version);
        if current != expected_version {
            return Err(DataError::Conflict("version conflict".into()));
        }
        let rec = RuntimeSettingRecord {
            name: name.to_string(),
            value_json: value_json.to_string(),
            version: current + 1,
        };
        map.insert(name.to_string(), rec.clone());
        Ok(rec)
    }
}

#[async_trait]
impl PlannerWriteRepository for InMemoryHostRepo {
    async fn replan_node(
        &self,
        _: &PlannerActor,
        _: &pm_domain::ResetNodeReplanRequest,
    ) -> Result<pm_domain::ResetNodeReplanResult, DomainError> {
        unused_domain()
    }
    async fn review_count_counterexample(
        &self,
        _: &PlannerActor,
        _: &ReviewCountCounterexampleRequest,
    ) -> Result<ReviewCountCounterexampleResult, DomainError> {
        unused_domain()
    }
    async fn create_root_task(
        &self,
        params: &CreateTaskDbParams,
    ) -> Result<TaskPolicyMetadata, DomainError> {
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
        _: &UpdateTaskPolicyDbParams,
    ) -> Result<TaskPolicyMetadata, DomainError> {
        unused_domain()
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
