mod route_matrix;
mod runtime_bootstrap;
use super::*;
use axum::body::Body;
use axum::http::{header, HeaderMap, Request, StatusCode};
use http_body_util::BodyExt;
use pm_domain::{
    DomainError, RuntimeEndpoints, RuntimeInfo, TaskQuery, HOST_VERSION, SERVICE_NAME,
};
use pm_service::auth::{AuthContext, Credentials, ReadRoute};
use pm_service::live::LiveSnapshot;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use tower::ServiceExt;

struct StubService {
    runtime_result: Result<RuntimeInfo, DomainError>,
    live_error: Option<DomainError>,
}

fn context(member: Option<&str>, role: &str) -> AuthContext {
    AuthContext {
        member_id: member.map(str::to_string),
        roles: [role.to_string()].into_iter().collect(),
        primary_role: Some(role.to_string()),
        trusted_verifier: role.contains("verifier"),
        ..Default::default()
    }
}

#[async_trait::async_trait]
impl ReadService for StubService {
    fn runtime(&self) -> Result<RuntimeInfo, DomainError> {
        self.runtime_result.clone()
    }

    async fn authorize(
        &self,
        credentials: Credentials<'_>,
        route: ReadRoute,
        _now: f64,
    ) -> Result<AuthContext, DomainError> {
        let auth = match credentials {
            Credentials::Bearer("member") => context(Some("Ada"), "prover"),
            Credentials::Bearer("prover-instance") => AuthContext {
                instance_enabled: Some(true),
                ..context(Some("Ada"), "prover")
            },
            Credentials::Bearer("verifier") => context(Some("Vera"), "draft_verifier"),
            Credentials::Bearer("planner") => context(None, "planner"),
            Credentials::Bearer("named-planner") => context(Some("PlanA"), "planner"),
            Credentials::Bearer("admin") => context(Some("Ops"), "admin"),
            Credentials::Bearer(raw) if raw == session_cookie_for("member") => {
                context(Some("Ada"), "prover")
            }
            Credentials::Bearer(raw) if raw == session_cookie_for("planner") => {
                context(None, "planner")
            }
            Credentials::Bearer(raw) if raw == session_cookie_for("admin") => {
                context(Some("Ops"), "admin")
            }
            _ => AuthContext::default(),
        };
        let is_public = matches!(&self.runtime_result, Ok(info) if info.public_dashboard);
        if !auth.authenticated() && route == ReadRoute::Runtime && !is_public {
            return Err(DomainError::Unauthorized("bearer token required".into()));
        }
        auth.authorize(route)?;
        Ok(auth)
    }

    async fn health(&self, auth: &AuthContext) -> Result<Value, DomainError> {
        Ok(json!({
            "ok": true,
            "version": HOST_VERSION,
            "backend": "lean",
            "api_mode": "headless",
            "database_backend": "postgresql",
            "verifier_mode": "remote",
            "role": auth.primary_role,
            "member_id": auth.member_id,
        }))
    }

    fn model_tiers(
        &self,
        _auth: &AuthContext,
        model_id: Option<&str>,
    ) -> Result<Value, DomainError> {
        Ok(json!({
            "sources": ["fixture"],
            "tiers": {"t1": {"rank": 1, "label": "T1", "models": []}},
            "difficulty_target_rank": {},
            "model_id": model_id,
        }))
    }

    async fn cluster_live(
        &self,
        _auth: &AuthContext,
        _now: f64,
        public: bool,
        _host_started_at: Option<f64>,
        _online_window_seconds: f64,
        _sections: pm_service::live::LiveSections,
    ) -> Result<LiveResponse, DomainError> {
        if let Some(error) = &self.live_error {
            return Err(error.clone());
        }
        let payload = json!({
            "runtime": {"service": SERVICE_NAME},
            "online": {"total_nodes": 0, "window_seconds": 300},
            "outcomes": {"tasks_total": 0},
            "tasks_summary": [{
                "task_id": "T-1", "module_name": "Main", "status": "OPEN", "open_nodes": 1
            }],
            "model_tiers_summary": {"t1": 1},
            "recent_activity": {"recent_notes": []},
            "public": public,
        });
        Ok(LiveSnapshot {
            etag: weak_etag(b"live-fixture"),
            payload,
        }
        .into())
    }

    async fn leaderboard(
        &self,
        _now: f64,
        _online_window_seconds: f64,
    ) -> Result<Value, DomainError> {
        Ok(json!({"tasks_total": 0, "members": []}))
    }

    async fn cluster_verifiers(
        &self,
        _auth: &AuthContext,
        _now: f64,
    ) -> Result<LiveResponse, DomainError> {
        Ok(LiveSnapshot {
            etag: weak_etag(b"verifiers-fixture"),
            payload: json!({
                "verifier_mode": "remote",
                "backend": "lean",
                "jobs": {"QUEUED": 0, "CLAIMED": 0, "DONE": 1},
                "workers": [],
            }),
        }
        .into())
    }

    async fn site_notices(
        &self,
        _auth: &AuthContext,
        _now: f64,
        after_id: Option<&str>,
        unread: Option<&str>,
    ) -> Result<Value, DomainError> {
        match unread.unwrap_or("0") {
            "1" | "0" => Ok(json!({"notices": [], "next_cursor": 0, "after_id": after_id})),
            _ => Err(DomainError::BadRequest("unread must be 0 or 1".into())),
        }
    }

    async fn agent_notices(
        &self,
        _auth: &AuthContext,
        _now: f64,
        _after_id: Option<&str>,
        _unread: Option<&str>,
    ) -> Result<Value, DomainError> {
        Ok(json!({"notices": [], "next_cursor": 0}))
    }

    async fn worker_broadcasts(
        &self,
        _recipient: Option<&str>,
        _now: f64,
    ) -> Result<Option<Value>, DomainError> {
        Ok(None)
    }

    async fn list_tasks(
        &self,
        _auth: &AuthContext,
        _now: f64,
        query: TaskQuery,
    ) -> Result<Vec<Value>, DomainError> {
        Ok(vec![json!({
            "task_id": "T-1",
            "module_name": "Main",
            "status": "OPEN",
            "open_nodes": 1,
            "ready_only": query.ready_only,
        })])
    }

    async fn task_overview(
        &self,
        _auth: &AuthContext,
        _now: f64,
        task_id: &str,
    ) -> Result<Value, DomainError> {
        Ok(json!({"task_id": task_id, "nodes": []}))
    }

    async fn task_notes(
        &self,
        _auth: &AuthContext,
        _now: f64,
        task_id: &str,
        _query: &pm_domain::TaskNoteQuery,
    ) -> Result<Value, DomainError> {
        Ok(json!({"task_id": task_id, "notes": []}))
    }

    async fn dispatch_queue(
        &self,
        _auth: &AuthContext,
        _now: f64,
        _query: &pm_service::dispatch::DispatchQuery,
    ) -> Result<Value, DomainError> {
        Ok(json!({"backend": "lean", "queue": []}))
    }

    async fn sync_health(&self, _auth: &AuthContext) -> Result<Value, DomainError> {
        Ok(json!({"schema_version": 1}))
    }

    async fn reflux_congestion(&self, _auth: &AuthContext) -> Result<Value, DomainError> {
        Ok(json!({"schema_version": 1}))
    }

    async fn task_breaker(&self, _auth: &AuthContext) -> Result<Value, DomainError> {
        Ok(json!({"schema_version": 1}))
    }
}

fn runtime_info() -> RuntimeInfo {
    RuntimeInfo {
        service: SERVICE_NAME.to_string(),
        version: HOST_VERSION.to_string(),
        api_mode: "headless".to_string(),
        database_backend: "postgresql".to_string(),
        backend: "lean".to_string(),
        verifier_mode: "remote".to_string(),
        public_dashboard: true,
        auth_required: true,
        github_login: true,
        endpoints: RuntimeEndpoints::default(),
    }
}

fn state() -> AppState {
    let service: Arc<dyn ReadService> = Arc::new(StubService {
        runtime_result: Ok(runtime_info()),
        live_error: None,
    });
    AppState::new(service)
}

fn state_with(routes: &[RouteGroup]) -> AppState {
    state().with_routes(routes.iter().copied().collect())
}

fn request(uri: &str) -> Request<Body> {
    Request::builder()
        .uri(uri)
        .body(Body::empty())
        .expect("request")
}

fn request_with_token(uri: &str, token: &str) -> Request<Body> {
    Request::builder()
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::empty())
        .expect("request")
}

fn post_json(uri: &str, token: Option<&str>, payload: Value) -> Request<Body> {
    let mut builder = Request::builder()
        .method("POST")
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json");
    if let Some(tok) = token {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {tok}"));
    }
    builder
        .body(Body::from(payload.to_string()))
        .expect("json request")
}

/// A syntactically valid `__Host-proofmesh_session` value for `role`;
/// the stub maps it to the same auth context as the matching bearer.
fn session_cookie_for(role: &str) -> String {
    format!("pm_web_{role}{}", "0".repeat(43 - role.len()))
}

async fn call(app: Router, request: Request<Body>) -> (StatusCode, HeaderMap, Vec<u8>) {
    let response = app.oneshot(request).await.expect("response");
    let status = response.status();
    let headers = response.headers().clone();
    let body = response
        .into_body()
        .collect()
        .await
        .expect("body")
        .to_bytes();
    (status, headers, body.to_vec())
}

fn json(body: &[u8]) -> Value {
    serde_json::from_slice(body).expect("json payload")
}

fn header_text(headers: &HeaderMap, name: &str) -> String {
    headers
        .get(name)
        .map(|value| value.to_str().unwrap_or_default().to_string())
        .unwrap_or_default()
}

fn assert_weak_etag(etag: &str) {
    assert!(etag.starts_with("W/\""), "unexpected etag: {etag}");
    assert!(etag.ends_with('"'), "unexpected etag: {etag}");
    assert!(
        !etag.contains('\r') && !etag.contains('\n'),
        "etag has CRLF"
    );
    assert!(etag.len() > 4, "etag too short: {etag}");
}

fn assert_security_headers(headers: &HeaderMap) {
    assert_eq!(header_text(headers, "x-content-type-options"), "nosniff");
    assert_eq!(header_text(headers, "referrer-policy"), "no-referrer");
    assert_eq!(header_text(headers, "x-frame-options"), "DENY");
    assert!(!header_text(headers, "x-request-id").is_empty());
}

struct StubMetrics;

#[async_trait::async_trait]
impl MetricsService for StubMetrics {
    async fn render_metrics(&self, _now: f64) -> Result<String, DomainError> {
        Ok("# TYPE proofmesh_verification_jobs gauge\nproofmesh_verification_jobs 0\n".to_string())
    }
}

struct StubMcp;

#[async_trait::async_trait]
impl McpControlService for StubMcp {
    async fn authenticate_mcp(
        &self,
        credentials: Credentials<'_>,
        _now: f64,
    ) -> Result<pm_service::mcp::McpSession, DomainError> {
        match credentials {
            Credentials::Bearer("member") => {
                let auth = context(Some("Ada"), "prover");
                Ok(pm_service::mcp::McpSession::from_auth(auth))
            }
            Credentials::Bearer("verifier") => Err(DomainError::Forbidden(
                "verifier role restricted to worker endpoints".into(),
            )),
            _ => Err(DomainError::Unauthorized("bearer token required".into())),
        }
    }

    async fn authenticate_verification_job(
        &self,
        credentials: Credentials<'_>,
        now: f64,
    ) -> Result<pm_service::mcp::McpSession, DomainError> {
        self.authenticate_mcp(credentials, now).await
    }

    async fn dispatch_mcp(
        &self,
        _session: &pm_service::mcp::McpSession,
        message: &Value,
        _now: f64,
    ) -> pm_service::mcp::McpOutcome {
        if message.get("id").is_none() {
            return pm_service::mcp::McpOutcome::NotificationAccepted;
        }
        pm_service::mcp::McpOutcome::Reply(json!({
            "jsonrpc": "2.0",
            "id": message["id"],
            "result": {"ok": true, "native": true},
        }))
    }

    async fn enqueue_verification_job(
        &self,
        _session: &pm_service::mcp::McpSession,
        _args: &Value,
        _now: f64,
    ) -> Result<Value, DomainError> {
        Err(DomainError::ServiceUnavailable("stub".into()))
    }

    async fn get_verification_job(
        &self,
        _session: &pm_service::mcp::McpSession,
        _job_id: &str,
        _now: f64,
    ) -> Result<Value, DomainError> {
        Err(DomainError::ServiceUnavailable("stub".into()))
    }
}

struct StubPlanner;

#[async_trait::async_trait]
impl PlannerControlService for StubPlanner {
    fn default_backend(&self) -> &str {
        "lean"
    }

    async fn authenticate(
        &self,
        credentials: Credentials<'_>,
        _now: f64,
    ) -> Result<AuthContext, DomainError> {
        match credentials {
            Credentials::Bearer("member") => Ok(context(Some("Ada"), "prover")),
            Credentials::Bearer("planner") => Ok(context(None, "planner")),
            Credentials::Bearer("named-planner") => Ok(context(Some("PlanA"), "planner")),
            Credentials::Bearer("admin") => Ok(context(Some("Ops"), "admin")),
            _ => Err(DomainError::Unauthorized("bearer token required".into())),
        }
    }

    async fn goldbach_plan(&self) -> Result<Value, DomainError> {
        Ok(json!({"mode": "disabled", "candidates": []}))
    }

    async fn goldbach_gap(
        &self,
        _gap: &str,
        _submit_format: Option<&str>,
    ) -> Result<Value, DomainError> {
        Err(DomainError::ServiceUnavailable("stub".into()))
    }

    async fn goldbach_report(&self, _body: Value) -> Result<Value, DomainError> {
        Err(DomainError::ServiceUnavailable("stub".into()))
    }

    async fn goldbach_certificate(
        &self,
        _task_id: &str,
        _download: bool,
        _viewer: &pm_domain::CertificateViewer,
    ) -> Result<Value, DomainError> {
        Err(DomainError::ServiceUnavailable("stub".into()))
    }

    async fn goldbach_credits(&self, _task_id: &str) -> Result<Value, DomainError> {
        Err(DomainError::ServiceUnavailable("stub".into()))
    }

    async fn goldbach_catalogue(&self) -> Result<pm_domain::GoldbachCatalogue, DomainError> {
        Ok(Default::default())
    }

    async fn create_task(
        &self,
        _actor: &pm_domain::PlannerActor,
        _input: pm_domain::CreateTaskInput,
    ) -> Result<pm_domain::TaskPolicyMetadata, DomainError> {
        Err(DomainError::ServiceUnavailable("stub".into()))
    }

    async fn update_task_policy(
        &self,
        _actor: &pm_domain::PlannerActor,
        _input: pm_domain::UpdateTaskPolicyInput,
    ) -> Result<pm_domain::TaskPolicyMetadata, DomainError> {
        Err(DomainError::ServiceUnavailable("stub".into()))
    }

    async fn verify_node_in_task(&self, _task_id: &str, _node_id: &str) -> Result<(), DomainError> {
        Err(DomainError::ServiceUnavailable("stub".into()))
    }

    async fn set_node_guidance(
        &self,
        _actor: &pm_domain::PlannerActor,
        _node_id: &str,
        _guidance: &str,
    ) -> Result<pm_domain::SetNodeGuidanceResult, DomainError> {
        Err(DomainError::ServiceUnavailable("stub".into()))
    }

    async fn set_node_routing(
        &self,
        _actor: &pm_domain::PlannerActor,
        _input: pm_domain::SetNodeRoutingInput,
    ) -> Result<pm_domain::SetNodeRoutingResult, DomainError> {
        Err(DomainError::ServiceUnavailable("stub".into()))
    }

    async fn force_release_node(
        &self,
        _actor: &pm_domain::PlannerActor,
        _node_id: &str,
        _reason: &str,
        _now: f64,
    ) -> Result<pm_domain::ForceReleaseNodeResult, DomainError> {
        Err(DomainError::ServiceUnavailable("stub".into()))
    }
}

#[tokio::test]
async fn runtime_serves_the_full_python_payload_with_etag_and_304() {
    let app = build_router(state_with(&[RouteGroup::Runtime]));
    let (status, headers, body) = call(app.clone(), request("/api/runtime")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers.get(header::CONTENT_TYPE).unwrap(),
        "application/json; charset=utf-8"
    );
    assert_eq!(
        headers.get(header::CACHE_CONTROL).unwrap(),
        "private, no-cache"
    );
    assert_eq!(headers.get(header::VARY).unwrap(), "Authorization, Cookie");
    assert_security_headers(&headers);

    let payload = json(&body);
    assert_eq!(payload["service"], SERVICE_NAME);
    assert_eq!(payload["version"], HOST_VERSION);
    assert_eq!(payload["commit"], Value::Null);
    assert_eq!(payload["deployed_at"], Value::Null);
    assert_eq!(payload["capabilities"], json!(["runtime"]));
    assert_eq!(payload["api_mode"], "headless");
    assert_eq!(payload["database_backend"], "postgresql");
    assert_eq!(payload["backend"], "lean");
    assert_eq!(payload["verifier_mode"], "remote");
    assert_eq!(payload["public_dashboard"], true);
    assert_eq!(payload["auth_required"], true);
    assert_eq!(payload["github_login"], true);
    assert_eq!(payload["metacognition"], false);
    assert_eq!(payload["client_artifacts_hosted"], false);
    assert_eq!(payload["endpoints"]["runtime"], "/api/runtime");
    assert_eq!(payload["endpoints"]["web_bootstrap"], "/api/web/bootstrap");
    assert_eq!(payload["endpoints"]["me_tokens"], "/api/me/tokens");

    let etag = header_text(&headers, "etag");
    assert_weak_etag(&etag);
    let conditional = Request::builder()
        .uri("/api/runtime")
        .header(header::IF_NONE_MATCH, etag.clone())
        .body(Body::empty())
        .expect("request");
    let (status, headers, body) = call(app, conditional).await;
    assert_eq!(status, StatusCode::NOT_MODIFIED);
    assert!(body.is_empty());
    assert_eq!(header_text(&headers, "etag"), etag);
    assert_security_headers(&headers);
}

#[tokio::test]
async fn health_requires_a_credential_and_reports_the_member() {
    let app = build_router(state_with(&[RouteGroup::Health]));
    let (status, _, body) = call(app.clone(), request("/api/health")).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(json(&body)["error"], "bearer token required");

    let (status, _, body) = call(app, request_with_token("/api/health", "member")).await;
    assert_eq!(status, StatusCode::OK);
    let payload = json(&body);
    assert_eq!(payload["ok"], true);
    assert_eq!(payload["api_mode"], "headless");
    assert_eq!(payload["database_backend"], "postgresql");
    assert_eq!(payload["verifier_mode"], "remote");
    assert_eq!(payload["member_id"], "Ada");
    assert_eq!(payload["version"], HOST_VERSION);
    assert_eq!(payload["backend"], "lean");
}

#[tokio::test]
async fn cluster_live_serves_public_snapshots_with_etag_and_hides_private_ones() {
    let app = build_router(state_with(&[RouteGroup::ClusterLive]));
    let (status, headers, body) = call(app.clone(), request("/api/cluster/live?public=1")).await;
    assert_eq!(status, StatusCode::OK);
    let payload = json(&body);
    assert_eq!(payload["online"]["total_nodes"], 0);
    assert_eq!(payload["outcomes"]["tasks_total"], 0);
    assert!(payload["runtime"].is_object());
    assert!(payload["model_tiers_summary"].is_object());
    let tasks = payload["tasks_summary"].as_array().expect("tasks_summary");
    assert_eq!(tasks[0]["task_id"], "T-1");
    assert_eq!(tasks[0]["module_name"], "Main");
    assert_eq!(tasks[0]["status"], "OPEN");
    assert_eq!(tasks[0]["open_nodes"], 1);
    let etag = header_text(&headers, "etag");
    assert_weak_etag(&etag);

    let conditional = Request::builder()
        .uri("/api/cluster/live?public=1")
        .header(header::IF_NONE_MATCH, etag.clone())
        .body(Body::empty())
        .expect("request");
    let (status, headers, body) = call(app.clone(), conditional).await;
    assert_eq!(status, StatusCode::NOT_MODIFIED);
    assert!(body.is_empty());
    assert_eq!(header_text(&headers, "etag"), etag);

    let (status, _, _) = call(app, request("/api/cluster/live?public=0")).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn cluster_live_maps_service_errors() {
    let service: Arc<dyn ReadService> = Arc::new(StubService {
        runtime_result: Ok(runtime_info()),
        live_error: Some(DomainError::ServiceUnavailable("dead pool".into())),
    });
    let app = build_router(
        AppState::new(service).with_routes([RouteGroup::ClusterLive].into_iter().collect()),
    );
    let (status, _, body) = call(app, request("/api/cluster/live?public=1")).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(json(&body)["error"], "dead pool");
}

#[tokio::test]
async fn responses_carry_security_headers_and_request_ids() {
    let app = build_router(state_with(&[RouteGroup::Runtime]));
    let echoed = Request::builder()
        .uri("/api/runtime")
        .header("x-request-id", "abc-123")
        .body(Body::empty())
        .expect("request");
    let (_, headers, _) = call(app.clone(), echoed).await;
    assert_eq!(header_text(&headers, "x-request-id"), "abc-123");
    assert_security_headers(&headers);

    let invalid = Request::builder()
        .uri("/api/runtime")
        .header("x-request-id", "bad value with spaces")
        .body(Body::empty())
        .expect("request");
    let (_, headers, _) = call(app.clone(), invalid).await;
    assert!(header_text(&headers, "x-request-id").starts_with("pm-"));

    let (_, headers, _) = call(app, request("/api/tasks")).await;
    assert_security_headers(&headers);
}
