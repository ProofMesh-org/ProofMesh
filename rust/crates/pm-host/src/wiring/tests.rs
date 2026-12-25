use super::*;

#[tokio::test]
async fn stopped_prover_keeps_committed_result_if_broadcasts_fail_or_stall() {
    let pulse = ProverPulseResult {
        agent_id: "test-agent".into(),
        stop: true,
        enabled: true,
        node_id: None,
        broadcasts: None,
    };
    let error = DomainError::ServiceUnavailable("broadcast query timed out".into());
    assert_eq!(
        attach_prover_broadcasts(pulse.clone(), std::future::ready(Err(error.clone())))
            .await
            .unwrap(),
        pulse,
    );
    assert_eq!(
        attach_prover_broadcasts(pulse.clone(), std::future::pending())
            .await
            .unwrap(),
        pulse,
    );
    let feed = serde_json::json!({"notices": [], "schedule": {"generation": 1}});
    let stopped_pulse =
        attach_prover_broadcasts(pulse.clone(), std::future::ready(Ok(feed.clone())))
            .await
            .unwrap();
    assert_eq!(stopped_pulse.broadcasts, Some(feed.clone()));

    let running_pulse = ProverPulseResult {
        stop: false,
        ..pulse
    };
    assert_eq!(
        attach_prover_broadcasts(
            running_pulse.clone(),
            std::future::ready(Err(error.clone()))
        )
        .await
        .unwrap_err(),
        error,
    );
    let running_pulse = attach_prover_broadcasts(running_pulse, async {
        tokio::time::sleep(STOP_BROADCAST_BUDGET * 2).await;
        Ok(feed.clone())
    })
    .await
    .unwrap();
    assert_eq!(running_pulse.broadcasts, Some(feed));
}

mod planner_permission_wiring_tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{header, Request, StatusCode};
    use http_body_util::BodyExt;
    use pm_data::{DataError, McpReadRepository};
    use pm_domain::*;
    use pm_router::RouteGroup;
    use pm_service::auth::{StaticMember, StaticTokenConfig};
    use pm_service::mcp::PlannerToolsBackend;
    use serde_json::json;
    use std::collections::BTreeSet;
    use std::sync::Mutex;
    use tower::ServiceExt;

    fn unused_data<T>() -> Result<T, DataError> {
        Err(DataError::Unavailable("unused in wiring test".into()))
    }

    fn unused_domain<T>() -> Result<T, DomainError> {
        Err(DomainError::ServiceUnavailable(
            "unused in wiring test".into(),
        ))
    }

    #[derive(Clone, Default)]
    struct InMemoryHostRepo {
        settings: Arc<Mutex<BTreeMap<String, RuntimeSettingRecord>>>,
    }

    impl InMemoryHostRepo {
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
    }

    #[async_trait]
    impl AuthRepository for InMemoryHostRepo {
        async fn member_token(
            &self,
            _: &str,
            _: f64,
        ) -> Result<Option<MemberTokenRecord>, DataError> {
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
        async fn prover_instance(
            &self,
            _: &str,
        ) -> Result<Option<ProverInstanceRecord>, DataError> {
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
            _: &Value,
            _: f64,
        ) -> Result<Value, DomainError> {
            unused_domain()
        }
        async fn review_count_counterexample(
            &self,
            _: &PlannerActor,
            _: &Value,
            _: f64,
        ) -> Result<Value, DomainError> {
            unused_domain()
        }
        async fn goldbach_catalogue(&self) -> Result<GoldbachCatalogue, DomainError> {
            Ok(GoldbachCatalogue::default())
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
        async fn insert_replan_proposal(
            &self,
            _: &ProposeReplanRequest,
        ) -> Result<Value, DomainError> {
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
        async fn list_open_nodes(&self, _: &str, _: f64) -> Result<Vec<OpenNodeItem>, DataError> {
            unused_data()
        }
        async fn list_active_leases(
            &self,
            _: &str,
            _: f64,
        ) -> Result<Vec<MemberLeaseItem>, DataError> {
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
        async fn list_task_nodes(
            &self,
            _: &str,
            _: f64,
        ) -> Result<Vec<NodeSummaryRecord>, DataError> {
            unused_data()
        }
        async fn node_detail(
            &self,
            _: &str,
            _: &str,
        ) -> Result<Option<NodeDetailRecord>, DataError> {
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

    struct StubGateway;

    #[async_trait]
    impl GoldbachGatewaySurface for StubGateway {
        async fn goldbach_plan(&self) -> Result<Value, DomainError> {
            unused_domain()
        }
        async fn goldbach_gap(&self, _: &str, _: Option<&str>) -> Result<Value, DomainError> {
            unused_domain()
        }
        async fn goldbach_report(&self, _: Value) -> Result<Value, DomainError> {
            unused_domain()
        }
        async fn goldbach_certificate(
            &self,
            _: &str,
            _: bool,
            _: &CertificateViewer,
        ) -> Result<Value, DomainError> {
            unused_domain()
        }
        async fn goldbach_credits(&self, _: &str) -> Result<Value, DomainError> {
            unused_domain()
        }
    }

    struct WiringPlannerTools {
        repo: InMemoryHostRepo,
    }

    #[async_trait]
    impl PlannerToolsBackend for WiringPlannerTools {
        async fn call(
            &self,
            session: &McpSession,
            tool: &str,
            args: &Value,
            _now: f64,
        ) -> Result<Value, DomainError> {
            if tool != "create_task" {
                return unused_domain();
            }
            let actor = PlannerActor {
                role: session
                    .auth
                    .primary_role
                    .clone()
                    .unwrap_or_else(|| "prover".into()),
                member_id: session.auth.member_id.clone(),
            };
            let input = CreateTaskInput {
                task_id: args["task_id"].as_str().unwrap_or("t_mcp").into(),
                root_node_id: args["root_node_id"].as_str().unwrap_or("root_mcp").into(),
                module_name: args["module_name"].as_str().unwrap_or("Demo.Wiring").into(),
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
                catalogue_paused: None,
            };
            Ok(json!(
                PlannerWriteService::new(self.repo.clone())
                    .with_planner_can_create_tasks(session.planner_can_create_tasks)
                    .create_task(&actor, input)
                    .await?
            ))
        }
    }

    fn build_test_app(repo: InMemoryHostRepo, startup_planner_can_create_tasks: bool) -> Router {
        let mut members = BTreeMap::new();
        members.insert(
            "planner-secret".into(),
            StaticMember {
                member_id: "PlanA".into(),
                roles: vec!["planner".into()],
            },
        );
        members.insert(
            "admin-secret".into(),
            StaticMember {
                member_id: "Ops".into(),
                roles: vec!["admin".into()],
            },
        );
        members.insert(
            "prover-secret".into(),
            StaticMember {
                member_id: "Ada".into(),
                roles: vec!["prover".into()],
            },
        );
        let auth = Arc::new(AuthService::new(
            repo.clone(),
            StaticTokenConfig {
                host_token: Some("host-secret".into()),
                members,
                public_dashboard: true,
                github_login: false,
            },
        ));
        let settings = Arc::new(AdminSettingsService::new(
            repo.clone(),
            startup_planner_can_create_tasks,
        ));
        let planner_svc = Arc::new(
            PlannerWriteService::new(repo.clone())
                .with_planner_can_create_tasks(startup_planner_can_create_tasks),
        );
        let planner: Arc<dyn PlannerControlService> = Arc::new(adapters::HostPlannerService::new(
            auth.clone(),
            planner_svc,
            Arc::new(StubGateway),
            "lean",
        ));
        let mcp_svc = Arc::new(McpService::new(
            repo.clone(),
            McpConfig::default().with_planner_tools(Arc::new(WiringPlannerTools { repo })),
        ));
        let mcp: Arc<dyn McpControlService> =
            Arc::new(adapters::HostMcpService::new(auth, mcp_svc, settings));
        let state = AppState::new(Arc::new(UnwiredReadService))
            .with_routes(BTreeSet::from([RouteGroup::Mcp, RouteGroup::Planner]))
            .with_mcp_service(Some(mcp))
            .with_planner_service(Some(planner));
        build_router(state)
    }

    async fn post_json(app: &Router, uri: &str, token: &str, body: Value) -> (StatusCode, Value) {
        let req = Request::builder()
            .method("POST")
            .uri(uri)
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let json: Value = serde_json::from_slice(&bytes).unwrap();
        (status, json)
    }

    #[tokio::test]
    async fn planner_can_create_tasks_enforced_across_http_and_mcp_wiring() {
        let http_body = |id: &str| {
            json!({
                "task_id": id,
                "root_node_id": format!("root_{id}"),
                "module_name": "Demo.Wiring",
                "frozen_statement": "theorem goal : True",
            })
        };
        let mcp_legacy = |id: &str| {
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": {
                    "name": "create_task",
                    "arguments": http_body(id),
                }
            })
        };
        let mcp_manage = |id: &str| {
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {
                    "name": "manage_task",
                    "arguments": {
                        "action": "create",
                        "task_id": id,
                        "root_node_id": format!("root_{id}"),
                        "module_name": "Demo.Wiring",
                        "frozen_statement": "theorem goal : True",
                    }
                }
            })
        };

        // Case A: static startup = false (no runtime setting).
        let repo = InMemoryHostRepo::default();
        let app_disabled = build_test_app(repo.clone(), false);

        for uri in ["/api/tasks", "/api/admin/goldbach/catalogue"] {
            let (status, body) =
                post_json(&app_disabled, uri, "planner-secret", http_body("t_a1")).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{uri}: {body}");
            assert_eq!(body["error"], "planner task creation disabled by host");

            for token in ["admin-secret", "host-secret"] {
                let (status, body) =
                    post_json(&app_disabled, uri, token, http_body("t_a_ok")).await;
                assert_eq!(status, StatusCode::CREATED, "{uri} ({token}): {body}");
            }
            let (status, _) =
                post_json(&app_disabled, uri, "prover-secret", http_body("t_a_p")).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{uri} prover");
        }

        for rpc in [mcp_legacy("t_m1"), mcp_manage("t_m2")] {
            let (status, body) =
                post_json(&app_disabled, "/mcp", "planner-secret", rpc.clone()).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(body["error"]["code"], -32003, "{body}");
            assert_eq!(
                body["error"]["message"],
                "planner task creation disabled by host"
            );

            for token in ["admin-secret", "host-secret"] {
                let (status, body) = post_json(&app_disabled, "/mcp", token, rpc.clone()).await;
                assert_eq!(status, StatusCode::OK);
                assert_eq!(body["result"]["isError"], false, "{token}: {body}");
            }
            let (_, body) = post_json(&app_disabled, "/mcp", "prover-secret", rpc).await;
            assert_eq!(body["error"]["code"], -32003, "prover: {body}");
        }

        // Case B: runtime_settings override = true flips startup = false on live requests.
        repo.set_setting("planner_can_create_tasks", "true", 1);
        for uri in ["/api/tasks", "/api/admin/goldbach/catalogue"] {
            let (status, body) =
                post_json(&app_disabled, uri, "planner-secret", http_body("t_b1")).await;
            assert_eq!(status, StatusCode::CREATED, "{uri}: {body}");
        }
        for rpc in [mcp_legacy("t_mb1"), mcp_manage("t_mb2")] {
            let (status, body) = post_json(&app_disabled, "/mcp", "planner-secret", rpc).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(body["result"]["isError"], false, "{body}");
        }

        // Case C: static startup = true, runtime_settings override = false.
        let repo_enabled = InMemoryHostRepo::default();
        repo_enabled.set_setting("planner_can_create_tasks", "false", 1);
        let app_enabled = build_test_app(repo_enabled.clone(), true);

        for uri in ["/api/tasks", "/api/admin/goldbach/catalogue"] {
            let (status, body) =
                post_json(&app_enabled, uri, "planner-secret", http_body("t_c1")).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{uri}: {body}");
            assert_eq!(body["error"], "planner task creation disabled by host");

            for token in ["admin-secret", "host-secret"] {
                let (status, body) = post_json(&app_enabled, uri, token, http_body("t_c_ok")).await;
                assert_eq!(status, StatusCode::CREATED, "{uri} ({token}): {body}");
            }
        }
        for rpc in [mcp_legacy("t_mc1"), mcp_manage("t_mc2")] {
            let (status, body) =
                post_json(&app_enabled, "/mcp", "planner-secret", rpc.clone()).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(body["error"]["code"], -32003, "{body}");
            assert_eq!(
                body["error"]["message"],
                "planner task creation disabled by host"
            );

            for token in ["admin-secret", "host-secret"] {
                let (status, body) = post_json(&app_enabled, "/mcp", token, rpc.clone()).await;
                assert_eq!(status, StatusCode::OK);
                assert_eq!(body["result"]["isError"], false, "{token}: {body}");
            }
        }

        // Case D: runtime override reset to null restores static startup = true.
        repo_enabled.set_setting("planner_can_create_tasks", "null", 2);
        for uri in ["/api/tasks", "/api/admin/goldbach/catalogue"] {
            let (status, body) =
                post_json(&app_enabled, uri, "planner-secret", http_body("t_d1")).await;
            assert_eq!(status, StatusCode::CREATED, "{uri}: {body}");
        }
        for rpc in [mcp_legacy("t_md1"), mcp_manage("t_md2")] {
            let (status, body) = post_json(&app_enabled, "/mcp", "planner-secret", rpc).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(body["result"]["isError"], false, "{body}");
        }
    }
}
