mod auth_csrf_ratelimit;
mod route_matrix;
mod runtime_bootstrap;
mod w2_contracts;
mod w3_contracts;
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
        auth: &AuthContext,
        _now: f64,
        task_id: &str,
    ) -> Result<Value, DomainError> {
        if task_id != "T-proof" {
            let mut payload = json!({"task_id": task_id, "nodes": [], "pruned_nodes_count": 0});
            if auth.planner() || auth.roles.contains("prover") {
                payload["pending_proposals"] = json!([{"proposal_id":"rp-1"}]);
            }
            return Ok(payload);
        }
        let mut payload = json!({
            "task_id": task_id,
            "pending_proposals": [{"proposal_id":"rp-1"}],
            "pruned_nodes_count": 1,
            "nodes": [
                {"node_id":"live","status":"OPEN"},
                {"node_id":"pruned","status":"PRUNED"}
            ]
        });
        if auth.planner() || auth.roles.contains("prover") {
            payload["pending_proposals"] = json!([{"proposal_id":"rp-1"}]);
        }
        if auth.planner() {
            payload["merged_source"] = json!("theorem full : True := by trivial");
        }
        Ok(payload)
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
        query: &pm_service::dispatch::DispatchQuery,
    ) -> Result<Value, DomainError> {
        Ok(json!({"backend": "lean", "queue": [], "tags": query.required_tags}))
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

    async fn task_credits(&self, _task_id: &str) -> Result<Value, DomainError> {
        Ok(json!({
            "primary_model": "unknown",
            "primary_harness": "unknown",
            "contributors": [],
            "attribution_markdown": "",
        }))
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
        _expected: Option<&pm_domain::GuidanceBaseline>,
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
        _expected_lease_epoch: Option<i32>,
        _now: f64,
    ) -> Result<pm_domain::ForceReleaseNodeResult, DomainError> {
        Err(DomainError::ServiceUnavailable("stub".into()))
    }

    async fn review_count_counterexample(
        &self,
        _actor: &pm_domain::PlannerActor,
        req: &pm_domain::ReviewCountCounterexampleRequest,
    ) -> Result<pm_domain::ReviewCountCounterexampleResult, DomainError> {
        if req.failure_id <= 0 {
            return Err(DomainError::BadRequest(
                "failure_id must be a positive integer".into(),
            ));
        }
        Ok(pm_domain::ReviewCountCounterexampleResult {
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

    async fn list_replan_proposals(
        &self,
        _task_id: &str,
        _status: Option<&str>,
    ) -> Result<Vec<pm_domain::ReplanProposalDetail>, DomainError> {
        Ok(Vec::new())
    }

    async fn approve_replan_proposal(
        &self,
        _actor: &pm_domain::PlannerActor,
        _task_id: &str,
        _proposal_id: &str,
        _review_note: &str,
        _now: f64,
    ) -> Result<Value, DomainError> {
        Err(DomainError::ServiceUnavailable("stub".into()))
    }

    async fn reject_replan_proposal(
        &self,
        _actor: &pm_domain::PlannerActor,
        _task_id: &str,
        _input: pm_domain::RejectReplanProposalInput,
        _now: f64,
    ) -> Result<pm_domain::RejectReplanProposalResult, DomainError> {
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
    let assert_shared = |headers: &HeaderMap| {
        assert_eq!(
            header_text(headers, "cache-control"),
            "public, max-age=3, stale-while-revalidate=10"
        );
        assert_eq!(
            header_text(headers, "vary"),
            "Authorization, Cookie, X-Request-Id"
        );
    };
    assert_shared(&headers);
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
    assert_shared(&headers);

    let (status, headers, _) = call(app, request("/api/cluster/live?public=0")).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(header_text(&headers, "cache-control"), "no-store");
}

#[tokio::test]
async fn live_cache_excludes_credentials_and_caller_ids_even_on_a_public_view() {
    let app = build_router(state_with(&[RouteGroup::ClusterLive]));
    let uri = "/api/cluster/live?public=1&view=online";
    for (name, value, public_view) in [
        ("authorization", "Bearer member".to_owned(), false),
        ("authorization", "Bearer verifier".to_owned(), true),
        ("authorization", "Basic ignored".to_owned(), true),
        (
            "cookie",
            format!("__Host-proofmesh_session={}", session_cookie_for("member")),
            false,
        ),
        ("cookie", "other=value".to_owned(), true),
        ("x-request-id", "client-123".to_owned(), true),
    ] {
        let build = || Request::builder().uri(uri).header(name, &value);
        let (status, headers, body) = call(app.clone(), build().body(Body::empty()).unwrap()).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json(&body)["public"], public_view);
        assert_eq!(header_text(&headers, "cache-control"), "private, no-cache");
        let etag = header_text(&headers, "etag");
        let conditional = build()
            .header(header::IF_NONE_MATCH, &etag)
            .body(Body::empty())
            .unwrap();
        let (status, headers, body) = call(app.clone(), conditional).await;
        assert_eq!(status, StatusCode::NOT_MODIFIED);
        assert!(body.is_empty());
        assert_eq!(header_text(&headers, "cache-control"), "private, no-cache");
        assert_eq!(header_text(&headers, "etag"), etag);
    }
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
    let (status, headers, body) = call(app, request("/api/cluster/live?public=1")).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(header_text(&headers, "cache-control"), "no-store");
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

struct ProposalTestPlanner;

#[async_trait::async_trait]
impl PlannerControlService for ProposalTestPlanner {
    fn default_backend(&self) -> &str {
        "lean"
    }
    async fn authenticate(
        &self,
        credentials: Credentials<'_>,
        now: f64,
    ) -> Result<AuthContext, DomainError> {
        StubPlanner.authenticate(credentials, now).await
    }
    async fn task_credits(&self, task_id: &str) -> Result<Value, DomainError> {
        StubPlanner.task_credits(task_id).await
    }
    async fn create_task(
        &self,
        actor: &pm_domain::PlannerActor,
        input: pm_domain::CreateTaskInput,
    ) -> Result<pm_domain::TaskPolicyMetadata, DomainError> {
        StubPlanner.create_task(actor, input).await
    }
    async fn update_task_policy(
        &self,
        actor: &pm_domain::PlannerActor,
        input: pm_domain::UpdateTaskPolicyInput,
    ) -> Result<pm_domain::TaskPolicyMetadata, DomainError> {
        StubPlanner.update_task_policy(actor, input).await
    }
    async fn verify_node_in_task(&self, task_id: &str, node_id: &str) -> Result<(), DomainError> {
        StubPlanner.verify_node_in_task(task_id, node_id).await
    }
    async fn set_node_guidance(
        &self,
        actor: &pm_domain::PlannerActor,
        node_id: &str,
        guidance: &str,
        expected: Option<&pm_domain::GuidanceBaseline>,
    ) -> Result<pm_domain::SetNodeGuidanceResult, DomainError> {
        StubPlanner
            .set_node_guidance(actor, node_id, guidance, expected)
            .await
    }
    async fn set_node_routing(
        &self,
        actor: &pm_domain::PlannerActor,
        input: pm_domain::SetNodeRoutingInput,
    ) -> Result<pm_domain::SetNodeRoutingResult, DomainError> {
        StubPlanner.set_node_routing(actor, input).await
    }
    async fn force_release_node(
        &self,
        actor: &pm_domain::PlannerActor,
        node_id: &str,
        reason: &str,
        expected_lease_epoch: Option<i32>,
        now: f64,
    ) -> Result<pm_domain::ForceReleaseNodeResult, DomainError> {
        StubPlanner
            .force_release_node(actor, node_id, reason, expected_lease_epoch, now)
            .await
    }
    async fn review_count_counterexample(
        &self,
        actor: &pm_domain::PlannerActor,
        req: &pm_domain::ReviewCountCounterexampleRequest,
    ) -> Result<pm_domain::ReviewCountCounterexampleResult, DomainError> {
        StubPlanner.review_count_counterexample(actor, req).await
    }
    async fn list_replan_proposals(
        &self,
        task_id: &str,
        status: Option<&str>,
    ) -> Result<Vec<pm_domain::ReplanProposalDetail>, DomainError> {
        Ok(vec![pm_domain::ReplanProposalDetail {
            proposal_id: "rp_1".into(),
            task_id: task_id.into(),
            target_node_id: "n_1".into(),
            proposer_member: "Ada".into(),
            proposer_model_id: "gemini-4-neon".into(),
            proposer_model_family: "gemini-4-neon".into(),
            proposer_harness: "antigravity".into(),
            proposer_tier: "S".into(),
            status: status.unwrap_or("PENDING").into(),
            keep_children: vec!["c_keep".into()],
            shared_child_ids: Vec::new(),
            child_specs: Vec::new(),
            glue_proof: "exact c_keep".into(),
            glue_helpers: String::new(),
            rationale: "preserve verified branch".into(),
            target_version: 1,
            reviewed_by: None,
            review_note: String::new(),
            created_at: 100.0,
            reviewed_at: None,
        }])
    }
    async fn approve_replan_proposal(
        &self,
        _actor: &pm_domain::PlannerActor,
        _task_id: &str,
        proposal_id: &str,
        review_note: &str,
        _now: f64,
    ) -> Result<Value, DomainError> {
        if proposal_id == "rp_pending" {
            return Ok(json!({
                "ok": false,
                "pending": true,
                "retryable": true,
                "request_id": "pmreplan-test",
                "error_code": "REPLAN_VERIFICATION_PENDING",
                "retry_after_seconds": 3
            }));
        }
        if proposal_id == "rp_bad_glue" {
            return Ok(json!({
                "ok": false,
                "verified": false,
                "error": "Lean rejected replan glue"
            }));
        }
        Ok(json!({
            "proposal_id": proposal_id,
            "proposal_status": "APPROVED",
            "status": "DECOMPOSED",
            "review_note": review_note
        }))
    }
    async fn reject_replan_proposal(
        &self,
        actor: &pm_domain::PlannerActor,
        task_id: &str,
        input: pm_domain::RejectReplanProposalInput,
        now: f64,
    ) -> Result<pm_domain::RejectReplanProposalResult, DomainError> {
        Ok(pm_domain::RejectReplanProposalResult {
            proposal_id: input.proposal_id,
            task_id: task_id.into(),
            target_node_id: "n_1".into(),
            status: "REJECTED".into(),
            reviewed_by: actor
                .member_id
                .clone()
                .unwrap_or_else(|| actor.role.clone()),
            review_note: input.review_note,
            reviewed_at: now,
        })
    }
}

#[tokio::test]
async fn task_overview_include_proofs_http_contract() {
    let app = build_router(state_with(&[RouteGroup::Tasks]));
    let (status, _, _) = call(app.clone(), request("/api/tasks/T-proof")).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _, _) = call(
        app.clone(),
        request_with_token("/api/tasks/T-proof?include_proofs=bad", "member"),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, _, body) = call(
        app.clone(),
        request_with_token("/api/tasks/T-proof", "planner"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let summary = json(&body);
    assert_eq!(summary["pending_proposals"][0]["proposal_id"], "rp-1");
    assert!(summary.get("merged_source").is_none());
    assert!(summary.get("merged_manifest").is_none());
    assert_eq!(summary["nodes"].as_array().unwrap().len(), 1);
    assert_eq!(summary["nodes"][0]["node_id"], "live");
    assert_eq!(summary["pruned_nodes_count"], 1);

    for value in ["0", "false"] {
        let (status, _, body) = call(
            app.clone(),
            request_with_token(
                &format!("/api/tasks/T-proof?include_proofs={value}"),
                "planner",
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let payload = json(&body);
        assert_eq!(payload["pending_proposals"][0]["proposal_id"], "rp-1");
        assert!(payload.get("merged_source").is_none());
        assert!(payload.get("merged_manifest").is_none());
        assert_eq!(payload["nodes"].as_array().unwrap().len(), 1);
    }

    let (status, _, body) = call(
        app.clone(),
        request_with_token("/api/tasks/T-proof?include_proofs=1", "planner"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let full = json(&body);
    assert_eq!(full["pending_proposals"][0]["proposal_id"], "rp-1");
    assert_eq!(full["merged_source"], "theorem full : True := by trivial");
    assert_eq!(full["nodes"].as_array().unwrap().len(), 2);
    assert_eq!(full["pruned_nodes_count"], 1);

    let (status, _, body) = call(
        app,
        request_with_token("/api/tasks/T-proof?include_proofs=true", "member"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let payload = json(&body);
    assert_eq!(payload["pending_proposals"][0]["proposal_id"], "rp-1");
    assert!(payload.get("merged_source").is_none());
}

#[tokio::test]
async fn task_overview_revalidates_only_the_requested_view() {
    let app = build_router(state_with(&[RouteGroup::Tasks]));
    let default = "/api/tasks/T-proof";
    let summary = "/api/tasks/T-proof?include_proofs=0";
    let summary_false = "/api/tasks/T-proof?include_proofs=false";
    let full = "/api/tasks/T-proof?include_proofs=1";
    let full_alias = "/api/tasks/T-proof?include_proofs=true";

    let read = |path| call(app.clone(), request_with_token(path, "planner"));
    let (status, headers, summary_body) = read(default).await;
    assert_eq!(status, StatusCode::OK);
    let summary_tag = &headers[header::ETAG];
    let (status, headers, full_body) = read(full).await;
    assert_eq!(status, StatusCode::OK);
    let full_tag = &headers[header::ETAG];
    assert_ne!(summary_tag, full_tag);

    for (path, own_tag, other_tag, expected) in [
        (default, summary_tag, full_tag, &summary_body),
        (summary, summary_tag, full_tag, &summary_body),
        (summary_false, summary_tag, full_tag, &summary_body),
        (full, full_tag, summary_tag, &full_body),
        (full_alias, full_tag, summary_tag, &full_body),
    ] {
        for (tag, expected_status) in [
            (own_tag, StatusCode::NOT_MODIFIED),
            (other_tag, StatusCode::OK),
        ] {
            let mut req = request_with_token(path, "planner");
            req.headers_mut().insert(header::IF_NONE_MATCH, tag.clone());
            let (status, headers, body) = call(app.clone(), req).await;
            assert_eq!(status, expected_status, "{path}");
            assert_eq!(&headers[header::ETAG], own_tag);
            assert_eq!(headers[header::CACHE_CONTROL], "private, no-cache");
            if status == StatusCode::NOT_MODIFIED {
                assert!(body.is_empty());
            } else {
                assert_eq!(&body, expected);
            }
        }
    }
}

#[tokio::test]
async fn task_overview_etag_salts_identical_summary_and_full_payloads() {
    let app = build_router(state_with(&[RouteGroup::Tasks]));
    let request_view = |path| call(app.clone(), request_with_token(path, "planner"));
    let (status, summary_headers, summary_body) = request_view("/api/tasks/T-empty").await;
    assert_eq!(status, StatusCode::OK);
    let (status, full_headers, full_body) =
        request_view("/api/tasks/T-empty?include_proofs=1").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(summary_body, full_body);
    assert_ne!(summary_headers[header::ETAG], full_headers[header::ETAG]);

    let mut request = request_with_token("/api/tasks/T-empty?include_proofs=1", "planner");
    request
        .headers_mut()
        .insert(header::IF_NONE_MATCH, summary_headers[header::ETAG].clone());
    let (status, headers, body) = call(app, request).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::ETAG], full_headers[header::ETAG]);
    assert_eq!(body, full_body);
}

#[tokio::test]
async fn task_proposals_list_and_review_http_contract() {
    let app = build_router(
        state_with(&[RouteGroup::Tasks, RouteGroup::Planner])
            .with_planner_service(Some(Arc::new(ProposalTestPlanner))),
    );

    // Anonymous list -> 401
    let (status, _, _) = call(app.clone(), request("/api/tasks/T-1/proposals")).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // Authenticated member list -> 200 with full fields
    let (status, _, body) = call(
        app.clone(),
        request_with_token("/api/tasks/T-1/proposals?status=PENDING", "member"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let payload = json(&body);
    assert_eq!(payload["task_id"], "T-1");
    assert_eq!(payload["proposals"][0]["proposal_id"], "rp_1");
    assert_eq!(payload["proposals"][0]["glue_proof"], "exact c_keep");

    // Prover cannot review -> 403
    let (status, _, _) = call(
        app.clone(),
        post_json(
            "/api/tasks/T-1/proposals/rp_1/review",
            Some("member"),
            json!({"decision": "approve"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // The unnamed Host token cannot review even a named member's proposal.
    for decision in ["approve", "reject"] {
        let (status, _, body) = call(
            app.clone(),
            post_json(
                "/api/tasks/T-1/proposals/rp_1/review",
                Some("planner"),
                json!({"decision": decision}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(json(&body)["error"], "named_member_required");
    }

    // Unknown body key -> 400
    let (status, _, _) = call(
        app.clone(),
        post_json(
            "/api/tasks/T-1/proposals/rp_1/review",
            Some("named-planner"),
            json!({"decision": "approve", "extra": 1}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Planner approve -> 200
    let (status, _, body) = call(
        app.clone(),
        post_json(
            "/api/tasks/T-1/proposals/rp_1/review",
            Some("named-planner"),
            json!({"decision": "approve", "review_note": "looks good"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json(&body)["proposal_status"], "APPROVED");

    // Never report approval before commit, or mistake pending for rejection.
    let (status, headers, body) = call(
        app.clone(),
        post_json(
            "/api/tasks/T-1/proposals/rp_pending/review",
            Some("named-planner"),
            json!({"decision": "approve"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(headers["retry-after"], "3");
    assert_eq!(json(&body)["request_id"], "pmreplan-test");
    assert_eq!(json(&body)["retryable"], true);

    // Planner approve with Lean rejection (`ok: false`) -> 422
    let (status, _, body) = call(
        app.clone(),
        post_json(
            "/api/tasks/T-1/proposals/rp_bad_glue/review",
            Some("named-planner"),
            json!({"decision": "approve"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(json(&body)["ok"], false);

    // Planner approve with small_case/counterexample -> 400
    let (status, _, _) = call(
        app.clone(),
        post_json(
            "/api/tasks/T-1/proposals/rp_1/review",
            Some("named-planner"),
            json!({"decision": "approve", "small_case": "n=6"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Cookie-authenticated cross-origin review -> 403 CSRF guard
    let csrf_req = Request::builder()
        .method(axum::http::Method::POST)
        .uri("/api/tasks/T-1/proposals/rp_1/review")
        .header(header::HOST, "mesh.example")
        .header(header::ORIGIN, "https://evil.example")
        .header(header::COOKIE, "__Host-proofmesh_session=pm_web_test")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(json!({"decision": "approve"}).to_string()))
        .expect("request");
    let (status, _, _) = call(app.clone(), csrf_req).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Planner reject -> 200
    let (status, _, body) = call(
        app,
        post_json(
            "/api/tasks/T-1/proposals/rp_1/review",
            Some("named-planner"),
            json!({"decision": "reject", "review_note": "counterexample found"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json(&body)["status"], "REJECTED");
}

#[tokio::test]
async fn dispatch_queue_collects_only_repeated_tag_keys() {
    let app = build_router(state_with(&[RouteGroup::ClusterLive]));
    for (query, tags) in [
        ("required_tags=Mathlib", json!(["Mathlib"])),
        (
            "required_tags=alpha&limit=1&required_tags=%20beta%20",
            json!(["alpha", "beta"]),
        ),
    ] {
        let uri = format!("/api/dispatch/queue?{query}");
        let (status, _, body) = call(app.clone(), request_with_token(&uri, "member")).await;
        assert_eq!(status, StatusCode::OK, "{query}");
        assert_eq!(
            serde_json::from_slice::<Value>(&body).unwrap()["tags"],
            tags
        );
    }
    for query in ["required_tags=%20", "limit=1&limit=2", "unexpected=x"] {
        let uri = format!("/api/dispatch/queue?{query}");
        let (status, _, _) = call(app.clone(), request_with_token(&uri, "member")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{query}");
    }
}

#[tokio::test]
async fn verifier_only_token_is_forbidden_on_agent_notices_but_allowed_on_site_notices() {
    let app = build_router(state_with(&[RouteGroup::SiteNotices]));
    let (status, _, _) = call(app.clone(), request_with_token("/api/notices", "verifier")).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (status, _, _) = call(app.clone(), request_with_token("/api/notices", "member")).await;
    assert_eq!(status, StatusCode::OK);

    let (status, _, _) = call(app, request_with_token("/api/site-notices", "verifier")).await;
    assert_eq!(status, StatusCode::OK);
}
