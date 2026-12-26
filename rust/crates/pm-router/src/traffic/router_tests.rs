use super::*;
use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use axum::response::Response;
use http_body_util::BodyExt;
use pm_domain::{
    projects::{ProjectAction, ProjectPage},
    DomainError, RuntimeEndpoints, RuntimeInfo, TaskQuery,
};
use pm_service::auth::{AuthContext, Credentials, ReadRoute};
use pm_service::live::LiveSnapshot;
use pm_service::mcp::{McpOutcome, McpSession};
use pm_service::projects::ProjectApi;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use tower::ServiceExt;

fn member_context(member: &str, role: &str) -> AuthContext {
    AuthContext {
        member_id: Some(member.into()),
        roles: [role.into()].into_iter().collect(),
        primary_role: Some(role.into()),
        ..Default::default()
    }
}

fn traffic_test_config(mode: TrafficMode) -> TrafficConfig {
    TrafficConfig {
        mode,
        member_bytes_per_sec: 1024 * 1024,
        global_bytes_per_sec: 1024 * 1024,
        requests_per_sec: 1,
        burst_seconds: 1,
        daily_bytes: 0,
    }
}

struct CountingReadService {
    calls: Arc<AtomicUsize>,
}

fn read_auth(credentials: Credentials<'_>, route: ReadRoute) -> Result<AuthContext, DomainError> {
    let auth = match credentials {
        Credentials::Bearer("member") => member_context("Ada", "prover"),
        Credentials::Bearer("planner") => member_context("PlanA", "planner"),
        Credentials::Bearer("verifier") => member_context("Vera", "draft_verifier"),
        _ => AuthContext::default(),
    };
    auth.authorize(route)?;
    Ok(auth)
}

#[async_trait::async_trait]
impl crate::ReadService for CountingReadService {
    fn runtime(&self) -> Result<RuntimeInfo, DomainError> {
        Ok(RuntimeInfo {
            service: "test".into(),
            version: "test".into(),
            api_mode: "test".into(),
            database_backend: "test".into(),
            backend: "test".into(),
            verifier_mode: "test".into(),
            public_dashboard: true,
            auth_required: true,
            github_login: false,
            endpoints: RuntimeEndpoints::default(),
        })
    }

    async fn authorize(
        &self,
        credentials: Credentials<'_>,
        route: ReadRoute,
        _now: f64,
    ) -> Result<AuthContext, DomainError> {
        read_auth(credentials, route)
    }

    async fn health(&self, _auth: &AuthContext) -> Result<Value, DomainError> {
        Ok(json!({"ok": true}))
    }

    fn model_tiers(
        &self,
        _auth: &AuthContext,
        _model_id: Option<&str>,
    ) -> Result<Value, DomainError> {
        Ok(json!({}))
    }

    async fn cluster_live(
        &self,
        _auth: &AuthContext,
        _now: f64,
        _public: bool,
        _host_started_at: Option<f64>,
        _online_window_seconds: f64,
        _sections: pm_service::live::LiveSections,
    ) -> Result<crate::LiveResponse, DomainError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(LiveSnapshot {
            etag: crate::weak_etag(b"traffic-live"),
            payload: json!({"live": true}),
        }
        .into())
    }

    async fn leaderboard(
        &self,
        _now: f64,
        _online_window_seconds: f64,
    ) -> Result<Value, DomainError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(json!({"leaderboard": true}))
    }

    async fn cluster_verifiers(
        &self,
        _auth: &AuthContext,
        _now: f64,
    ) -> Result<crate::LiveResponse, DomainError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(LiveSnapshot {
            etag: crate::weak_etag(b"traffic-verifiers"),
            payload: json!({"verifiers": true}),
        }
        .into())
    }

    async fn site_notices(
        &self,
        _auth: &AuthContext,
        _now: f64,
        _after_id: Option<&str>,
        _unread: Option<&str>,
    ) -> Result<Value, DomainError> {
        Ok(json!({}))
    }

    async fn list_tasks(
        &self,
        _auth: &AuthContext,
        _now: f64,
        _query: TaskQuery,
    ) -> Result<Vec<Value>, DomainError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(vec![json!({"task_id": "T-1"})])
    }

    async fn node_detail(
        &self,
        _auth: &AuthContext,
        _task_id: &str,
        _node_id: &str,
    ) -> Result<Value, DomainError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(json!({"node": true}))
    }

    async fn task_overview(
        &self,
        _auth: &AuthContext,
        _now: f64,
        task_id: &str,
    ) -> Result<Value, DomainError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(json!({"task_id": task_id}))
    }

    async fn dispatch_queue(
        &self,
        _auth: &AuthContext,
        _now: f64,
        _query: &pm_service::dispatch::DispatchQuery,
    ) -> Result<Value, DomainError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(json!({"queue": []}))
    }
}

async fn call_router(
    app: &axum::Router,
    uri: &str,
    token: Option<&str>,
) -> (StatusCode, axum::http::HeaderMap) {
    let mut builder = Request::builder().uri(uri);
    if let Some(token) = token {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    let response = app
        .clone()
        .oneshot(builder.body(Body::empty()).unwrap())
        .await
        .unwrap();
    (response.status(), response.headers().clone())
}

async fn call_router_json(
    app: &axum::Router,
    uri: &str,
    token: Option<&str>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder().uri(uri);
    if let Some(token) = token {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    let response = app
        .clone()
        .oneshot(builder.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&body).unwrap())
}

fn read_app(routes: &[crate::RouteGroup], mode: TrafficMode) -> (axum::Router, Arc<AtomicUsize>) {
    let calls = Arc::new(AtomicUsize::new(0));
    let service: Arc<dyn crate::ReadService> = Arc::new(CountingReadService {
        calls: calls.clone(),
    });
    let state = crate::AppState::new(service)
        .with_routes(routes.iter().copied().collect())
        .with_traffic(traffic_test_config(mode));
    (crate::build_router(state), calls)
}

#[tokio::test]
async fn enforce_preflight_blocks_targeted_reads_before_service() {
    for (uri, token, routes) in [
        (
            "/api/cluster/live?public=1",
            None,
            vec![crate::RouteGroup::ClusterLive],
        ),
        (
            "/api/leaderboard",
            Some("member"),
            vec![crate::RouteGroup::ClusterLive],
        ),
        (
            "/api/verifiers",
            Some("member"),
            vec![crate::RouteGroup::ClusterLive],
        ),
        (
            "/api/dispatch/queue",
            Some("member"),
            vec![crate::RouteGroup::ClusterLive],
        ),
        ("/api/tasks", Some("member"), vec![crate::RouteGroup::Tasks]),
        (
            "/api/tasks/T-1",
            Some("member"),
            vec![crate::RouteGroup::Tasks],
        ),
    ] {
        let (app, calls) = read_app(&routes, TrafficMode::Enforce);
        let (status, _) = call_router(&app, uri, token).await;
        assert_eq!(status, StatusCode::OK, "first request {uri}");
        let (status, headers) = call_router(&app, uri, token).await;
        assert_eq!(
            status,
            StatusCode::TOO_MANY_REQUESTS,
            "second request {uri}"
        );
        assert!(headers.contains_key(header::RETRY_AFTER));
        assert!(!headers
            .get(header::CACHE_CONTROL)
            .is_some_and(|value| value.as_bytes().starts_with(b"public")));
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "backend called twice for {uri}"
        );
    }
}

#[tokio::test]
async fn managed_only_forbidden_precedes_preflight() {
    let calls = Arc::new(AtomicUsize::new(0));
    let service: Arc<dyn crate::ReadService> = Arc::new(CountingReadService {
        calls: calls.clone(),
    });
    let state = crate::AppState::new(service)
        .with_routes([crate::RouteGroup::Tasks].into_iter().collect())
        .with_traffic(traffic_test_config(TrafficMode::Enforce));
    let traffic = state.traffic.clone();
    let app = crate::build_router(state);

    let (status, _) = call_router(&app, "/api/tasks", Some("member")).await;
    assert_eq!(status, StatusCode::OK);
    let (status, payload) =
        call_router_json(&app, "/api/tasks?managed_only=true", Some("member")).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(payload["error"], "planner role required");
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    let mut metrics = String::new();
    traffic.append_metrics(&mut metrics);
    assert!(metrics.contains(
        "proofmesh_query_rejected_total{kind=\"member\",member=\"Ada\",route=\"tasks\"} 0"
    ));
}

struct CountingProjectApi {
    calls: Arc<AtomicUsize>,
}

#[async_trait::async_trait]
impl ProjectApi for CountingProjectApi {
    async fn list_projects(
        &self,
        _auth: &AuthContext,
        _page: ProjectPage,
    ) -> Result<Value, DomainError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(json!({"projects": []}))
    }

    async fn execute(
        &self,
        _auth: &AuthContext,
        _project: &str,
        _action: ProjectAction,
    ) -> Result<Value, DomainError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(json!({}))
    }
}

#[tokio::test]
async fn enforce_preflight_blocks_project_reads_before_service() {
    let calls = Arc::new(AtomicUsize::new(0));
    let service: Arc<dyn crate::ReadService> = Arc::new(CountingReadService {
        calls: Arc::new(AtomicUsize::new(0)),
    });
    let state = crate::AppState::new(service)
        .with_projects(Some(Arc::new(CountingProjectApi {
            calls: calls.clone(),
        })))
        .with_routes([crate::RouteGroup::Projects].into_iter().collect())
        .with_traffic(traffic_test_config(TrafficMode::Enforce));
    let app = crate::build_router(state);
    let (status, _) = call_router(&app, "/api/v4/projects", Some("member")).await;
    assert_eq!(status, StatusCode::OK);
    let (status, headers) = call_router(&app, "/api/v4/projects", Some("member")).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert!(headers.contains_key(header::RETRY_AFTER));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

struct CountingMcp {
    calls: Arc<AtomicUsize>,
}

#[async_trait::async_trait]
impl crate::McpControlService for CountingMcp {
    async fn authenticate_mcp(
        &self,
        credentials: Credentials<'_>,
        _now: f64,
    ) -> Result<McpSession, DomainError> {
        match credentials {
            Credentials::Bearer("member") => {
                Ok(McpSession::from_auth(member_context("Ada", "prover")))
            }
            Credentials::Bearer("planner") => {
                Ok(McpSession::from_auth(member_context("PlanA", "planner")))
            }
            _ => Err(DomainError::Unauthorized("bearer token required".into())),
        }
    }

    async fn authenticate_verification_job(
        &self,
        _credentials: Credentials<'_>,
        _now: f64,
    ) -> Result<McpSession, DomainError> {
        Err(DomainError::Unauthorized("bearer token required".into()))
    }

    async fn dispatch_mcp(&self, session: &McpSession, message: &Value, _now: f64) -> McpOutcome {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if message
            .get("params")
            .and_then(|params| params.get("arguments"))
            .is_some_and(|arguments| !arguments.is_object())
        {
            return McpOutcome::Reply(json!({
                "jsonrpc": "2.0",
                "id": message["id"],
                "error": {"code": -32602, "message": "Unknown tool or invalid arguments"}
            }));
        }
        if message["params"]["name"] == "list_work"
            && message["params"]["arguments"]["view"] == "tasks"
            && !session.auth.planner()
        {
            return McpOutcome::Reply(json!({
                "jsonrpc": "2.0",
                "id": message["id"],
                "error": {"code": -32003, "message": "planner role required"}
            }));
        }
        McpOutcome::Reply(json!({"jsonrpc": "2.0", "id": message["id"], "result": {}}))
    }

    async fn enqueue_verification_job(
        &self,
        _session: &McpSession,
        _args: &Value,
        _now: f64,
    ) -> Result<Value, DomainError> {
        Err(DomainError::ServiceUnavailable("unused".into()))
    }

    async fn get_verification_job(
        &self,
        _session: &McpSession,
        _job_id: &str,
        _now: f64,
    ) -> Result<Value, DomainError> {
        Err(DomainError::ServiceUnavailable("unused".into()))
    }
}

#[tokio::test]
async fn enforce_preflight_blocks_read_only_mcp_before_dispatch() {
    let calls = Arc::new(AtomicUsize::new(0));
    let service: Arc<dyn crate::ReadService> = Arc::new(CountingReadService {
        calls: Arc::new(AtomicUsize::new(0)),
    });
    let state = crate::AppState::new(service)
        .with_mcp_service(Some(Arc::new(CountingMcp {
            calls: calls.clone(),
        })))
        .with_routes([crate::RouteGroup::Mcp].into_iter().collect())
        .with_traffic(traffic_test_config(TrafficMode::Enforce));
    let app = crate::build_router(state);
    let request = || {
        Request::builder()
            .method("POST")
            .uri("/mcp")
            .header(header::AUTHORIZATION, "Bearer planner")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"list_work","arguments":{"view":"tasks"}}}"#,
            ))
            .unwrap()
    };
    let first = app.clone().oneshot(request()).await.unwrap();
    assert_eq!(first.status(), StatusCode::OK);
    let second = app.oneshot(request()).await.unwrap();
    assert_eq!(second.status(), StatusCode::TOO_MANY_REQUESTS);
    assert!(second.headers().contains_key(header::RETRY_AFTER));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

async fn call_mcp(
    app: &axum::Router,
    token: &str,
    tool: &str,
    arguments: Value,
) -> (StatusCode, Value) {
    let params = json!({"name": tool, "arguments": arguments});
    let request = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": params})
                .to_string(),
        ))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&body).unwrap())
}

fn mcp_app() -> (axum::Router, Arc<AtomicUsize>, Arc<Traffic>) {
    let calls = Arc::new(AtomicUsize::new(0));
    let service: Arc<dyn crate::ReadService> = Arc::new(CountingReadService {
        calls: Arc::new(AtomicUsize::new(0)),
    });
    let state = crate::AppState::new(service)
        .with_mcp_service(Some(Arc::new(CountingMcp {
            calls: calls.clone(),
        })))
        .with_routes([crate::RouteGroup::Mcp].into_iter().collect())
        .with_traffic(traffic_test_config(TrafficMode::Enforce));
    let traffic = state.traffic.clone();
    (crate::build_router(state), calls, traffic)
}

fn exhaust_member(traffic: &Arc<Traffic>, auth: &AuthContext) {
    let response = traffic.apply(
        &Method::POST,
        auth,
        Query::TASKS,
        Response::new(Body::from("seed")),
    );
    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn mcp_rbac_precedes_preflight_for_provers_but_planners_are_rate_limited() {
    let (prover_app, prover_calls, prover_traffic) = mcp_app();
    exhaust_member(&prover_traffic, &member_context("Ada", "prover"));
    let (status, payload) =
        call_mcp(&prover_app, "member", "list_work", json!({"view": "tasks"})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["error"]["code"], -32003);
    assert_eq!(payload["error"]["message"], "planner role required");
    assert_eq!(prover_calls.load(Ordering::SeqCst), 1);
    let mut metrics = String::new();
    prover_traffic.append_metrics(&mut metrics);
    assert!(metrics.contains(
        "proofmesh_query_rejected_total{kind=\"member\",member=\"Ada\",route=\"tasks\"} 0"
    ));

    let (planner_app, planner_calls, planner_traffic) = mcp_app();
    exhaust_member(&planner_traffic, &member_context("PlanA", "planner"));
    let (status, _) = call_mcp(
        &planner_app,
        "planner",
        "list_work",
        json!({"view": "tasks"}),
    )
    .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(planner_calls.load(Ordering::SeqCst), 0);

    let (status, payload) =
        call_mcp(&planner_app, "planner", "list_work", json!(["malformed"])).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["error"]["code"], -32602);
    assert_eq!(planner_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn observe_mode_keeps_invoking_exhausted_reads() {
    let (app, calls) = read_app(&[crate::RouteGroup::Tasks], TrafficMode::Observe);
    let (status, _) = call_router(&app, "/api/tasks", Some("member")).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = call_router(&app, "/api/tasks", Some("member")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn auth_errors_precede_preflight_for_private_reads() {
    let (app, _) = read_app(
        &[crate::RouteGroup::ClusterLive, crate::RouteGroup::Tasks],
        TrafficMode::Enforce,
    );
    let (status, _) = call_router(&app, "/api/cluster/live?public=1", None).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = call_router(&app, "/api/tasks", None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let (app, _) = read_app(
        &[crate::RouteGroup::ClusterLive, crate::RouteGroup::Tasks],
        TrafficMode::Enforce,
    );
    let (status, _) = call_router(&app, "/api/verifiers", Some("verifier")).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = call_router(&app, "/api/tasks", Some("verifier")).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}
