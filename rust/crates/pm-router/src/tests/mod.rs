mod auth_csrf_ratelimit;
mod read_http;
mod route_matrix;
mod runtime_bootstrap;
mod task_http;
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
