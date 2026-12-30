use super::reads::CountingReadService;
use super::{member_context, traffic_test_config};
use crate::traffic::{Query, Traffic, TrafficMode};
use axum::body::Body;
use axum::http::{header, Method, Request, StatusCode};
use axum::response::Response;
use http_body_util::BodyExt;
use pm_domain::DomainError;
use pm_service::auth::{AuthContext, Credentials};
use pm_service::mcp::{McpOutcome, McpSession};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use tower::ServiceExt;

pub(super) struct CountingMcp {
    pub(super) calls: Arc<AtomicUsize>,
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

pub(super) async fn call_mcp(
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

pub(super) fn mcp_app() -> (axum::Router, Arc<AtomicUsize>, Arc<Traffic>) {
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

pub(super) fn exhaust_member(traffic: &Arc<Traffic>, auth: &AuthContext) {
    let response = traffic.apply(
        &Method::POST,
        auth,
        Query::TASKS,
        Response::new(Body::from("seed")),
    );
    assert_eq!(response.status(), StatusCode::OK);
}
