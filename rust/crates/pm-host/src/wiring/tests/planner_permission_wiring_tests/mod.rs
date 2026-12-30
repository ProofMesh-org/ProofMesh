mod mcp_repo;
mod planner_repo;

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
                "name": "manage_task",
                "arguments": {
                    "action": "create",
                    "task_id": id,
                    "root_node_id": format!("root_{id}"),
                    "module_name": "Demo.Wiring",
                    "frozen_statement": "theorem goal : True",
                },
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

    for uri in ["/api/tasks"] {
        let (status, body) =
            post_json(&app_disabled, uri, "planner-secret", http_body("t_a1")).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{uri}: {body}");
        assert_eq!(body["error"], "planner task creation disabled by host");

        for token in ["admin-secret", "host-secret"] {
            let (status, body) = post_json(&app_disabled, uri, token, http_body("t_a_ok")).await;
            assert_eq!(status, StatusCode::CREATED, "{uri} ({token}): {body}");
        }
        let (status, _) = post_json(&app_disabled, uri, "prover-secret", http_body("t_a_p")).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{uri} prover");
    }

    for rpc in [mcp_legacy("t_m1"), mcp_manage("t_m2")] {
        let (status, body) = post_json(&app_disabled, "/mcp", "planner-secret", rpc.clone()).await;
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
    for uri in ["/api/tasks"] {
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

    for uri in ["/api/tasks"] {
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
        let (status, body) = post_json(&app_enabled, "/mcp", "planner-secret", rpc.clone()).await;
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
    for uri in ["/api/tasks"] {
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
