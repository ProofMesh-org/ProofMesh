use super::*;
use std::sync::Mutex;

#[derive(Clone, Default)]
struct StubPlannerRepo {
    setting: Arc<Mutex<Option<RuntimeSettingRecord>>>,
}

impl StubPlannerRepo {
    fn with_setting(value_json: &str, version: i64) -> Self {
        Self {
            setting: Arc::new(Mutex::new(Some(RuntimeSettingRecord {
                name: PLANNER_CAN_CREATE_TASKS.into(),
                value_json: value_json.into(),
                version,
            }))),
        }
    }
}

fn stub_unimplemented<T>() -> Result<T, DomainError> {
    Err(DomainError::Internal("unused in test".into()))
}

#[async_trait::async_trait]
impl RuntimeSettingsRepository for StubPlannerRepo {
    async fn read_runtime_setting(
        &self,
        name: &str,
    ) -> Result<Option<RuntimeSettingRecord>, DataError> {
        let guard = self.setting.lock().unwrap();
        Ok(guard.as_ref().filter(|row| row.name == name).cloned())
    }

    async fn read_runtime_settings(
        &self,
        names: &[&str],
    ) -> Result<BTreeMap<String, RuntimeSettingRecord>, DataError> {
        let guard = self.setting.lock().unwrap();
        let mut out = BTreeMap::new();
        if let Some(row) = guard.as_ref() {
            if names.contains(&row.name.as_str()) {
                out.insert(row.name.clone(), row.clone());
            }
        }
        Ok(out)
    }

    async fn save_runtime_setting_cas(
        &self,
        name: &str,
        expected_version: i64,
        value_json: &str,
    ) -> Result<RuntimeSettingRecord, DataError> {
        let mut guard = self.setting.lock().unwrap();
        let current_ver = guard.as_ref().map(|r| r.version).unwrap_or(0);
        if current_ver != expected_version {
            return Err(DataError::Conflict("version mismatch".into()));
        }
        let rec = RuntimeSettingRecord {
            name: name.into(),
            value_json: value_json.into(),
            version: expected_version + 1,
        };
        *guard = Some(rec.clone());
        Ok(rec)
    }
}

#[async_trait::async_trait]
impl PlannerWriteRepository for StubPlannerRepo {
    async fn replan_node(
        &self,
        _actor: &PlannerActor,
        _args: &serde_json::Value,
        _now: f64,
    ) -> Result<serde_json::Value, DomainError> {
        stub_unimplemented()
    }

    async fn review_count_counterexample(
        &self,
        _actor: &PlannerActor,
        _args: &serde_json::Value,
        _now: f64,
    ) -> Result<serde_json::Value, DomainError> {
        stub_unimplemented()
    }

    async fn goldbach_catalogue(&self) -> Result<GoldbachCatalogue, DomainError> {
        stub_unimplemented()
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
        })
    }

    async fn update_task_policy(
        &self,
        _params: &UpdateTaskPolicyDbParams,
    ) -> Result<TaskPolicyMetadata, DomainError> {
        stub_unimplemented()
    }

    async fn set_node_guidance(
        &self,
        _actor: &PlannerActor,
        _node_id: &str,
        _guidance: &str,
    ) -> Result<SetNodeGuidanceResult, DomainError> {
        stub_unimplemented()
    }

    async fn set_node_routing(
        &self,
        _params: &SetNodeRoutingDbParams,
    ) -> Result<SetNodeRoutingResult, DomainError> {
        stub_unimplemented()
    }

    async fn set_node_dispatch(
        &self,
        _params: &SetNodeDispatchDbParams,
    ) -> Result<SetNodeDispatchResult, DomainError> {
        stub_unimplemented()
    }

    async fn force_release_node(
        &self,
        _actor: &PlannerActor,
        _node_id: &str,
        _reason: &str,
        _now: f64,
    ) -> Result<ForceReleaseNodeResult, DomainError> {
        stub_unimplemented()
    }

    async fn resolve_failure_aggregate(
        &self,
        _actor: &PlannerActor,
        _aggregate_id: i64,
        _reason: &str,
        _now: f64,
    ) -> Result<ResolveFailureAggregateResult, DomainError> {
        stub_unimplemented()
    }

    async fn node_task_id(&self, _node_id: &str) -> Result<Option<String>, DomainError> {
        stub_unimplemented()
    }

    async fn reject_replan_proposal(
        &self,
        _actor: &PlannerActor,
        _proposal_id: &str,
        _reviewer: &str,
        _review_note: &str,
        _now: f64,
    ) -> Result<RejectReplanProposalResult, DomainError> {
        stub_unimplemented()
    }

    async fn insert_replan_proposal(
        &self,
        _req: &ProposeReplanRequest,
    ) -> Result<serde_json::Value, DomainError> {
        stub_unimplemented()
    }

    async fn get_replan_proposal(
        &self,
        _proposal_id: &str,
    ) -> Result<Option<ReplanProposalDetail>, DomainError> {
        stub_unimplemented()
    }

    async fn list_replan_proposals_detail(
        &self,
        _task_id: &str,
        _status: Option<&str>,
    ) -> Result<Vec<ReplanProposalDetail>, DomainError> {
        stub_unimplemented()
    }

    async fn authorize_task_management(
        &self,
        _actor: &PlannerActor,
        _task_id: &str,
    ) -> Result<(), DomainError> {
        stub_unimplemented()
    }

    async fn apply_replan_decomposition(
        &self,
        _actor: &PlannerActor,
        _req: &ApplyReplanDecompositionRequest,
    ) -> Result<serde_json::Value, DomainError> {
        stub_unimplemented()
    }

    async fn supersede_stale_replan_proposal(
        &self,
        _actor: &PlannerActor,
        _proposal_id: &str,
    ) -> Result<bool, DomainError> {
        stub_unimplemented()
    }
}

fn sample_input(owner_planner: Option<&str>) -> CreateTaskInput {
    CreateTaskInput {
        task_id: "task-001".into(),
        root_node_id: "root-001".into(),
        module_name: "Demo.Main".into(),
        frozen_statement: "theorem t : True".into(),
        imports: vec!["Init".into()],
        backend: "lean".into(),
        allowed_imports: None,
        shared_prelude: String::new(),
        owner_planner: owner_planner.map(str::to_string),
        co_planners: Vec::new(),
        priority: 10,
        tags: Vec::new(),
        dispatch_enabled: true,
        catalogue_paused: None,
    }
}

#[tokio::test]
async fn create_task_enforces_planner_kill_switch_via_startup_and_runtime_override() {
    let named_planner = PlannerActor {
        role: "planner".into(),
        member_id: Some("Alice".into()),
    };
    let named_admin = PlannerActor {
        role: "admin".into(),
        member_id: Some("Ops".into()),
    };
    let host_token = PlannerActor {
        role: "planner".into(),
        member_id: None,
    };

    // 1. Startup default `false` (no runtime_settings row) blocks named planners
    //    while still permitting named admins and unnamed Host tokens.
    let svc_startup_off =
        PlannerWriteService::new(StubPlannerRepo::default()).with_planner_can_create_tasks(false);
    assert!(matches!(
        svc_startup_off
            .create_task(&named_planner, sample_input(None))
            .await,
        Err(DomainError::Forbidden(_))
    ));
    assert!(svc_startup_off
        .create_task(&named_admin, sample_input(None))
        .await
        .is_ok());
    assert!(svc_startup_off
        .create_task(&host_token, sample_input(None))
        .await
        .is_ok());

    // 2. Persisted runtime_settings override `false` overrides startup `true`.
    let svc_override_off = PlannerWriteService::new(StubPlannerRepo::with_setting("false", 1))
        .with_planner_can_create_tasks(true);
    assert!(matches!(
        svc_override_off
            .create_task(&named_planner, sample_input(None))
            .await,
        Err(DomainError::Forbidden(_))
    ));
    assert!(svc_override_off
        .create_task(&named_admin, sample_input(None))
        .await
        .is_ok());
    assert!(svc_override_off
        .create_task(&host_token, sample_input(None))
        .await
        .is_ok());

    // 3. Persisted runtime_settings override `true` re-enables named planners.
    let svc_override_on = PlannerWriteService::new(StubPlannerRepo::with_setting("true", 2))
        .with_planner_can_create_tasks(false);
    assert!(svc_override_on
        .create_task(&named_planner, sample_input(None))
        .await
        .is_ok());
}

#[tokio::test]
async fn create_task_prevents_named_planner_owner_spoofing() {
    let svc =
        PlannerWriteService::new(StubPlannerRepo::default()).with_planner_can_create_tasks(true);
    let named_planner = PlannerActor {
        role: "planner".into(),
        member_id: Some("Alice".into()),
    };
    let named_admin = PlannerActor {
        role: "admin".into(),
        member_id: Some("Ops".into()),
    };
    let host_token = PlannerActor {
        role: "planner".into(),
        member_id: None,
    };

    // Named planner omitting owner_planner defaults to own canonical member_id.
    let defaulted = svc
        .create_task(&named_planner, sample_input(None))
        .await
        .unwrap();
    assert_eq!(defaulted.owner_planner.as_deref(), Some("Alice"));

    // Named planner specifying self case-insensitively succeeds with canonical member_id.
    let self_ci = svc
        .create_task(&named_planner, sample_input(Some("alice")))
        .await
        .unwrap();
    assert_eq!(self_ci.owner_planner.as_deref(), Some("Alice"));

    // Named planner requesting a different owner_planner is rejected with Forbidden.
    assert!(matches!(
        svc.create_task(&named_planner, sample_input(Some("Bob")))
            .await,
        Err(DomainError::Forbidden(_))
    ));

    // Named admin and unnamed Host token may assign owner_planner to another member.
    let admin_assigned = svc
        .create_task(&named_admin, sample_input(Some("Bob")))
        .await
        .unwrap();
    assert_eq!(admin_assigned.owner_planner.as_deref(), Some("Bob"));

    let host_assigned = svc
        .create_task(&host_token, sample_input(Some("Bob")))
        .await
        .unwrap();
    assert_eq!(host_assigned.owner_planner.as_deref(), Some("Bob"));
}
