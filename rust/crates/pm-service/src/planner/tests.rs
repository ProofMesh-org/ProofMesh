use super::*;
use crate::auth::AuthContext;
use crate::mcp::{McpConfig, McpOutcome, McpService, McpSession, PlannerToolsBackend};
use async_trait::async_trait;
use pm_data::{
    DataError, McpProverRepository, McpReadRepository, NodeWriteRepository, PlannerWriteRepository,
    RuntimeSettingsRepository,
};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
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
struct InMemoryPlannerRepo {
    settings: Arc<Mutex<BTreeMap<String, RuntimeSettingRecord>>>,
    created_tasks: Arc<Mutex<Vec<String>>>,
    policy_updates: Arc<Mutex<Vec<UpdateTaskPolicyDbParams>>>,
}

impl InMemoryPlannerRepo {
    fn set_setting(&self, name: &str, value_json: &str, version: i64) {
        self.settings.lock().unwrap().insert(
            name.to_string(),
            RuntimeSettingRecord {
                name: name.to_string(),
                value_json: value_json.to_string(),
                version,
            },
        );
    }

    fn clear_setting(&self, name: &str) {
        self.settings.lock().unwrap().remove(name);
    }

    fn created_count(&self) -> usize {
        self.created_tasks.lock().unwrap().len()
    }

    fn last_policy_update(&self) -> UpdateTaskPolicyDbParams {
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

struct PlannerToolsBridge {
    repo: InMemoryPlannerRepo,
}

#[async_trait]
impl PlannerToolsBackend for PlannerToolsBridge {
    async fn call(
        &self,
        session: &McpSession,
        tool: &str,
        args: &Value,
        _now: f64,
    ) -> Result<Value, DomainError> {
        let actor = PlannerActor {
            role: session
                .auth
                .primary_role
                .clone()
                .unwrap_or_else(|| "prover".into()),
            member_id: session.auth.member_id.clone(),
        };
        match tool {
            "create_task" => {
                let input = CreateTaskInput {
                    task_id: args
                        .get("task_id")
                        .and_then(Value::as_str)
                        .unwrap_or("task_test_1")
                        .into(),
                    root_node_id: args
                        .get("root_node_id")
                        .and_then(Value::as_str)
                        .unwrap_or("root_test_1")
                        .into(),
                    module_name: args["module_name"].as_str().unwrap_or("Demo.Task").into(),
                    frozen_statement: args["frozen_statement"]
                        .as_str()
                        .unwrap_or("theorem goal : True")
                        .into(),
                    imports: Vec::new(),
                    backend: "lean".into(),
                    allowed_imports: None,
                    shared_prelude: String::new(),
                    owner_planner: None,
                    co_planners: Vec::new(),
                    priority: 10,
                    tags: Vec::new(),
                    dispatch_enabled: true,
                };
                Ok(json!(
                    PlannerWriteService::new(self.repo.clone())
                        .with_planner_can_create_tasks(session.planner_can_create_tasks)
                        .create_task(&actor, input)
                        .await?
                ))
            }
            "update_task_policy" => Ok(json!({
                "task_id": args["task_id"].as_str().unwrap_or("task_1"),
                "ok": true,
            })),
            other => Err(DomainError::ServiceUnavailable(format!(
                "unsupported test tool {other}"
            ))),
        }
    }
}

fn sample_input(task_id: &str, owner_planner: Option<&str>) -> CreateTaskInput {
    CreateTaskInput {
        task_id: task_id.into(),
        root_node_id: format!("root_{task_id}"),
        module_name: "Demo.Task".into(),
        frozen_statement: "theorem goal : True".into(),
        imports: Vec::new(),
        backend: "lean".into(),
        allowed_imports: None,
        shared_prelude: String::new(),
        owner_planner: owner_planner.map(str::to_string),
        co_planners: Vec::new(),
        priority: 10,
        tags: Vec::new(),
        dispatch_enabled: true,
    }
}

fn session_with(
    member_id: Option<&str>,
    role: Option<&str>,
    planner_can_create_tasks: bool,
) -> McpSession {
    let mut session = McpSession::from_auth(AuthContext {
        member_id: member_id.map(str::to_string),
        primary_role: role.map(str::to_string),
        roles: role
            .map(|r| BTreeSet::from([r.to_string()]))
            .unwrap_or_default(),
        ..Default::default()
    });
    session.planner_can_create_tasks = planner_can_create_tasks;
    session
}

#[test]
fn mcp_session_can_create_tasks_enforces_role_and_flag_matrix() {
    // Named planner strictly follows `planner_can_create_tasks`.
    assert!(!session_with(Some("PlanA"), Some("planner"), false).can_create_tasks());
    assert!(session_with(Some("PlanA"), Some("planner"), true).can_create_tasks());

    // Host token (`planner` with no `member_id`) and `admin` always can create tasks.
    assert!(session_with(None, Some("planner"), false).can_create_tasks());
    assert!(session_with(None, Some("planner"), true).can_create_tasks());
    assert!(session_with(Some("Ops"), Some("admin"), false).can_create_tasks());
    assert!(session_with(None, Some("admin"), false).can_create_tasks());

    // Provers (named or unbound), verifiers, unauthenticated defaults, and instances never can.
    assert!(!session_with(Some("Ada"), Some("prover"), true).can_create_tasks());
    assert!(!session_with(None, Some("prover"), true).can_create_tasks());
    assert!(!session_with(None, None, true).can_create_tasks());
    assert!(!session_with(Some("Vera"), Some("trusted_verifier"), true).can_create_tasks());

    let mut instance_session = session_with(Some("PlanA"), Some("planner"), true);
    instance_session.auth.instance_enabled = Some(true);
    assert!(!instance_session.can_create_tasks());
}

#[tokio::test]
async fn planner_write_create_task_respects_static_and_runtime_permission() {
    let repo = InMemoryPlannerRepo::default();
    let named_planner = PlannerActor {
        role: "planner".into(),
        member_id: Some("PlanA".into()),
    };
    let host_token = PlannerActor {
        role: "planner".into(),
        member_id: None,
    };
    let admin = PlannerActor {
        role: "admin".into(),
        member_id: Some("Ops".into()),
    };
    let prover = PlannerActor {
        role: "prover".into(),
        member_id: Some("Ada".into()),
    };

    // 1. Static default = false, no runtime override.
    let disabled = PlannerWriteService::new(repo.clone()).with_planner_can_create_tasks(false);
    let err = disabled
        .create_task(&named_planner, sample_input("t_disabled_1", None))
        .await
        .expect_err("named planner must be rejected when static default is false");
    assert_eq!(
        err,
        DomainError::Forbidden("planner task creation disabled by host".into())
    );
    assert!(disabled
        .create_task(&admin, sample_input("t_admin_1", None))
        .await
        .is_ok());
    assert!(disabled
        .create_task(&host_token, sample_input("t_host_1", None))
        .await
        .is_ok());
    assert_eq!(
        disabled
            .create_task(&prover, sample_input("t_prover_1", None))
            .await
            .unwrap_err(),
        DomainError::Forbidden("planner role required".into())
    );

    // 2. Runtime override = true overrides static default = false.
    repo.set_setting(PLANNER_CAN_CREATE_TASKS, "true", 1);
    assert!(disabled
        .create_task(&named_planner, sample_input("t_override_true", None))
        .await
        .is_ok());

    // 3. Runtime override = false overrides static default = true.
    let enabled = PlannerWriteService::new(repo.clone()).with_planner_can_create_tasks(true);
    repo.set_setting(PLANNER_CAN_CREATE_TASKS, "false", 2);
    let err = enabled
        .create_task(&named_planner, sample_input("t_override_false", None))
        .await
        .expect_err("named planner must be rejected when runtime override is false");
    assert_eq!(
        err,
        DomainError::Forbidden("planner task creation disabled by host".into())
    );
    assert!(enabled
        .create_task(&admin, sample_input("t_admin_2", None))
        .await
        .is_ok());
    assert!(enabled
        .create_task(&host_token, sample_input("t_host_2", None))
        .await
        .is_ok());

    // 4. Runtime override = null restores startup value.
    repo.set_setting(PLANNER_CAN_CREATE_TASKS, "null", 3);
    assert!(enabled
        .create_task(&named_planner, sample_input("t_reset_true", None))
        .await
        .is_ok());
    assert_eq!(
        disabled
            .create_task(&named_planner, sample_input("t_reset_false", None))
            .await
            .unwrap_err(),
        DomainError::Forbidden("planner task creation disabled by host".into())
    );
    assert_eq!(repo.created_count(), 6);
}

#[tokio::test]
async fn create_task_prevents_named_planner_owner_spoofing() {
    let svc = PlannerWriteService::new(InMemoryPlannerRepo::default())
        .with_planner_can_create_tasks(true);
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
        .create_task(&named_planner, sample_input("t_spoof_1", None))
        .await
        .unwrap();
    assert_eq!(defaulted.owner_planner.as_deref(), Some("Alice"));

    // Named planner specifying self case-insensitively succeeds with canonical member_id.
    let self_ci = svc
        .create_task(&named_planner, sample_input("t_spoof_2", Some("alice")))
        .await
        .unwrap();
    assert_eq!(self_ci.owner_planner.as_deref(), Some("Alice"));

    // Named planner requesting a different owner_planner is rejected with Forbidden.
    assert!(matches!(
        svc.create_task(&named_planner, sample_input("t_spoof_3", Some("Bob")))
            .await,
        Err(DomainError::Forbidden(_))
    ));

    // Named admin and unnamed Host token may assign owner_planner to another member.
    let admin_assigned = svc
        .create_task(&named_admin, sample_input("t_spoof_4", Some("Bob")))
        .await
        .unwrap();
    assert_eq!(admin_assigned.owner_planner.as_deref(), Some("Bob"));

    let host_assigned = svc
        .create_task(&host_token, sample_input("t_spoof_5", Some("Bob")))
        .await
        .unwrap();
    assert_eq!(host_assigned.owner_planner.as_deref(), Some("Bob"));
}

#[tokio::test]
async fn update_task_policy_normalizes_expected_co_planners_and_requires_update() {
    let repo = InMemoryPlannerRepo::default();
    let svc = PlannerWriteService::new(repo.clone());
    let actor = PlannerActor {
        role: "planner".into(),
        member_id: Some("Alice".into()),
    };

    let updated = svc
        .update_task_policy(
            &actor,
            UpdateTaskPolicyInput {
                task_id: "task_1".into(),
                co_planners: Some(vec![" bob ".into(), "bob".into()]),
                expected_co_planners: Some(vec![" lin ".into(), "lin".into()]),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(updated.task_id, "task_1");
    let params = repo.last_policy_update();
    assert_eq!(params.co_planners, Some(vec!["bob".into()]));
    assert_eq!(params.expected_co_planners, Some(vec!["lin".into()]));

    let err = svc
        .update_task_policy(
            &actor,
            UpdateTaskPolicyInput {
                task_id: "task_1".into(),
                expected_co_planners: Some(vec!["lin".into()]),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert_eq!(
        err,
        DomainError::BadRequest("expected_co_planners requires a co_planners update".into())
    );
}

#[tokio::test]
async fn mcp_dispatch_create_task_and_manage_task_respect_planner_permission() {
    let repo = InMemoryPlannerRepo::default();
    let backend = Arc::new(PlannerToolsBridge { repo: repo.clone() });
    let service = McpService::new(
        repo.clone(),
        McpConfig::default().with_planner_tools(backend),
    );

    let call = |session: &McpSession, tool: &str, args: Value| {
        let svc = service.clone();
        let sess = session.clone();
        let req = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": tool,
                "arguments": args,
            }
        });
        async move {
            let McpOutcome::Reply(reply) = svc.dispatch(&sess, &req, 1_700_000_000.0).await else {
                panic!("expected MCP reply");
            };
            reply
        }
    };

    let manage_create_args = json!({
        "action": "create",
        "task_id": "t_mcp_2",
        "root_node_id": "root_mcp_2",
        "module_name": "Demo.Mcp",
        "frozen_statement": "theorem goal : True",
    });

    // 1. Named planner with planner_can_create_tasks = false -> rejected at MCP gate.
    let disabled_planner = session_with(Some("PlanA"), Some("planner"), false);
    for (tool, args) in [("manage_task", manage_create_args.clone())] {
        let reply = call(&disabled_planner, tool, args).await;
        assert_eq!(reply["error"]["code"], -32003, "{tool}: {reply}");
        assert_eq!(
            reply["error"]["message"],
            "planner task creation disabled by host"
        );
    }
    // Non-create manage_task action (`update_policy`) stays allowed for planners.
    let policy_reply = call(
        &disabled_planner,
        "manage_task",
        json!({"action": "update_policy", "task_id": "t_existing", "priority": 20}),
    )
    .await;
    assert_eq!(policy_reply["result"]["isError"], false, "{policy_reply}");

    // 2. Runtime setting = false rejects even if session flag was not refreshed.
    repo.set_setting(PLANNER_CAN_CREATE_TASKS, "false", 1);
    let stale_planner = session_with(Some("PlanA"), Some("planner"), true);
    for (tool, args) in [("manage_task", manage_create_args.clone())] {
        let reply = call(&stale_planner, tool, args).await;
        assert_eq!(reply["result"]["isError"], true, "{tool}: {reply}");
        assert_eq!(
            reply["result"]["content"][0]["text"],
            "planner task creation disabled by host"
        );
    }

    // 3. Admin and Host token succeed even while runtime setting = false and flag = false.
    let admin = session_with(Some("Ops"), Some("admin"), false);
    let host = session_with(None, Some("planner"), false);
    for session in [&admin, &host] {
        for (tool, args) in [("manage_task", manage_create_args.clone())] {
            let reply = call(session, tool, args).await;
            assert_eq!(reply["result"]["isError"], false, "{tool}: {reply}");
        }
    }

    // 4. Prover is rejected regardless of flag.
    let prover = session_with(Some("Ada"), Some("prover"), true);
    for (tool, args) in [("manage_task", manage_create_args.clone())] {
        let reply = call(&prover, tool, args).await;
        assert_eq!(reply["error"]["code"], -32003, "{tool}: {reply}");
    }

    // 5. Runtime setting cleared / enabled + session flag true -> named planner succeeds.
    repo.clear_setting(PLANNER_CAN_CREATE_TASKS);
    let enabled_planner = session_with(Some("PlanA"), Some("planner"), true);
    for (tool, args) in [("manage_task", manage_create_args)] {
        let reply = call(&enabled_planner, tool, args).await;
        assert_eq!(reply["result"]["isError"], false, "{tool}: {reply}");
    }
    assert_eq!(repo.created_count(), 3);
}

#[tokio::test]
async fn review_count_counterexample_validates_actor_and_payload_and_delegates() {
    let svc = PlannerWriteService::new(InMemoryPlannerRepo::default());
    let prover = PlannerActor {
        member_id: Some("Ada".into()),
        role: "prover".into(),
    };
    let planner = PlannerActor {
        member_id: Some("PlanA".into()),
        role: "planner".into(),
    };
    let review = ReviewCountCounterexampleRequest {
        node_id: "n_1".into(),
        failure_id: 42,
        confirm: true,
        review_note: "  reproduced \u{200b}n=38  ".into(),
        now: 10.0,
    };
    assert!(matches!(
        svc.review_count_counterexample(&prover, &review).await,
        Err(DomainError::Forbidden(_))
    ));
    for invalid in [
        ReviewCountCounterexampleRequest {
            failure_id: 0,
            ..review.clone()
        },
        ReviewCountCounterexampleRequest {
            review_note: " \u{200b} ".into(),
            ..review.clone()
        },
        ReviewCountCounterexampleRequest {
            review_note: format!("pmi_{}", "a".repeat(24)),
            ..review.clone()
        },
    ] {
        assert!(matches!(
            svc.review_count_counterexample(&planner, &invalid).await,
            Err(DomainError::BadRequest(_))
        ));
    }
    let res = svc
        .review_count_counterexample(&planner, &review)
        .await
        .unwrap();
    assert_eq!(res.node_id, review.node_id);
    assert_eq!(res.failure_id, review.failure_id);
    assert_eq!(res.version, 1);
    assert_eq!(res.disposition, "CONFIRMED");
    assert_eq!(res.status, "NEEDS_REPLAN");
}
