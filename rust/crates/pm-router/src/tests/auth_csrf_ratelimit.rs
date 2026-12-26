//! Regression tests for `InviteAttempts` global tracking cap / poison recovery
//! and Cookie `same_origin` CSRF enforcement on write routes.

use super::*;
use crate::routes::account::{
    allow_attempt, InviteAttempts, MAX_TRACKED_PEERS, PEER_ATTEMPTS, UNKNOWN_PEER_ATTEMPTS,
};
use std::net::{IpAddr, Ipv6Addr};
use std::time::{Duration, Instant};

pub(super) struct CsrfWebFlow(pub(super) &'static str);

#[async_trait::async_trait]
impl pm_service::account::web::WebFlow for CsrfWebFlow {
    fn origin(&self) -> &str {
        self.0
    }
    async fn start(&self, _: &str, _: f64) -> Result<(String, String), DomainError> {
        Err(DomainError::ServiceUnavailable("stub".into()))
    }
    async fn finish(
        &self,
        _: &str,
        _: &str,
        _: &str,
        _: f64,
    ) -> Result<(String, String), DomainError> {
        Err(DomainError::ServiceUnavailable("stub".into()))
    }
    async fn session(&self, _: &str, _: f64) -> Result<Option<(String, bool)>, DomainError> {
        Ok(None)
    }
    async fn logout(&self, _: &str) -> Result<(), DomainError> {
        Err(DomainError::ServiceUnavailable("stub".into()))
    }
}

struct AcceptingMcp;

#[async_trait::async_trait]
impl McpControlService for AcceptingMcp {
    async fn authenticate_mcp(
        &self,
        credentials: Credentials<'_>,
        _now: f64,
    ) -> Result<pm_service::mcp::McpSession, DomainError> {
        match credentials {
            Credentials::Bearer("member") => Ok(pm_service::mcp::McpSession::from_auth(context(
                Some("Ada"),
                "prover",
            ))),
            Credentials::Bearer(raw) if raw == session_cookie_for("member") => Ok(
                pm_service::mcp::McpSession::from_auth(context(Some("Ada"), "prover")),
            ),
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
        pm_service::mcp::McpOutcome::Reply(json!({
            "jsonrpc": "2.0",
            "id": message["id"],
            "result": {"ok": true},
        }))
    }

    async fn enqueue_verification_job(
        &self,
        _session: &pm_service::mcp::McpSession,
        _args: &Value,
        _now: f64,
    ) -> Result<Value, DomainError> {
        Ok(json!({
            "job_id": "vj_0123456789abcdef0123456789abcdef",
            "status": "QUEUED",
        }))
    }

    async fn get_verification_job(
        &self,
        _session: &pm_service::mcp::McpSession,
        _job_id: &str,
        _now: f64,
    ) -> Result<Value, DomainError> {
        Err(DomainError::NotFound("not found".into()))
    }
}

struct AcceptingPolicyPlanner;

#[async_trait::async_trait]
impl PlannerControlService for AcceptingPolicyPlanner {
    fn default_backend(&self) -> &str {
        "lean"
    }
    async fn authenticate(
        &self,
        credentials: Credentials<'_>,
        _now: f64,
    ) -> Result<AuthContext, DomainError> {
        match credentials {
            Credentials::Bearer("named-planner") => Ok(context(Some("PlanA"), "planner")),
            Credentials::Bearer("admin") => Ok(context(Some("Ops"), "admin")),
            Credentials::Bearer(raw) if raw == session_cookie_for("admin") => {
                Ok(context(Some("Ops"), "admin"))
            }
            _ => Err(DomainError::Unauthorized("bearer token required".into())),
        }
    }
    async fn task_credits(&self, _: &str) -> Result<Value, DomainError> {
        Err(DomainError::ServiceUnavailable("stub".into()))
    }
    async fn create_task(
        &self,
        _: &pm_domain::PlannerActor,
        _: pm_domain::CreateTaskInput,
    ) -> Result<pm_domain::TaskPolicyMetadata, DomainError> {
        Err(DomainError::ServiceUnavailable("stub".into()))
    }
    async fn update_task_policy(
        &self,
        actor: &pm_domain::PlannerActor,
        input: pm_domain::UpdateTaskPolicyInput,
    ) -> Result<pm_domain::TaskPolicyMetadata, DomainError> {
        pm_domain::check_can_manage_task(actor, Some("owner"), &[], input.co_planners.is_some())?;
        if input
            .expected_co_planners
            .is_some_and(|ids| !ids.is_empty())
        {
            return Err(DomainError::Conflict(
                "task co_planners changed during policy update".into(),
            ));
        }
        Ok(pm_domain::TaskPolicyMetadata {
            task_id: input.task_id,
            module_name: "Demo.Task".into(),
            status: "ACTIVE".into(),
            backend: "lean".into(),
            owner_planner: None,
            co_planners: input.co_planners.unwrap_or_default(),
            priority: input.priority.unwrap_or(10),
            tags: input.tags.unwrap_or_default(),
            dispatch_enabled: input.dispatch_enabled.unwrap_or(true),
            pause_reason: None,
        })
    }
    async fn verify_node_in_task(&self, _: &str, _: &str) -> Result<(), DomainError> {
        Err(DomainError::ServiceUnavailable("stub".into()))
    }
    async fn set_node_guidance(
        &self,
        _: &pm_domain::PlannerActor,
        _: &str,
        _: &str,
        _: Option<&pm_domain::GuidanceBaseline>,
    ) -> Result<pm_domain::SetNodeGuidanceResult, DomainError> {
        Err(DomainError::ServiceUnavailable("stub".into()))
    }
    async fn set_node_routing(
        &self,
        _: &pm_domain::PlannerActor,
        _: pm_domain::SetNodeRoutingInput,
    ) -> Result<pm_domain::SetNodeRoutingResult, DomainError> {
        Err(DomainError::ServiceUnavailable("stub".into()))
    }
    async fn force_release_node(
        &self,
        _: &pm_domain::PlannerActor,
        _: &str,
        _: &str,
        _: Option<i32>,
        _: f64,
    ) -> Result<pm_domain::ForceReleaseNodeResult, DomainError> {
        Err(DomainError::ServiceUnavailable("stub".into()))
    }
    async fn review_count_counterexample(
        &self,
        _: &pm_domain::PlannerActor,
        _: &pm_domain::ReviewCountCounterexampleRequest,
    ) -> Result<pm_domain::ReviewCountCounterexampleResult, DomainError> {
        Err(DomainError::ServiceUnavailable("stub".into()))
    }
    async fn list_replan_proposals(
        &self,
        _: &str,
        _: Option<&str>,
    ) -> Result<Vec<pm_domain::ReplanProposalDetail>, DomainError> {
        Ok(Vec::new())
    }
    async fn approve_replan_proposal(
        &self,
        _: &pm_domain::PlannerActor,
        _: &str,
        _: &str,
        _: &str,
        _: f64,
    ) -> Result<Value, DomainError> {
        Err(DomainError::ServiceUnavailable("stub".into()))
    }
    async fn reject_replan_proposal(
        &self,
        _: &pm_domain::PlannerActor,
        _: &str,
        _: pm_domain::RejectReplanProposalInput,
        _: f64,
    ) -> Result<pm_domain::RejectReplanProposalResult, DomainError> {
        Err(DomainError::ServiceUnavailable("stub".into()))
    }
}

fn ipv6_peer(index: usize) -> Option<IpAddr> {
    let hi = ((index >> 16) & 0xffff) as u16;
    let lo = (index & 0xffff) as u16;
    Some(IpAddr::V6(Ipv6Addr::new(
        0x2001, 0x0db8, 0, 0, 0, 0, hi, lo,
    )))
}

#[test]
fn invite_attempts_enforces_per_ip_limit_and_window_reset() {
    let mut attempts = InviteAttempts::default();
    let start = Instant::now();
    let peer = Some("198.51.100.42".parse().unwrap());
    for _ in 0..PEER_ATTEMPTS {
        assert!(attempts.allow(peer, start));
    }
    assert!(!attempts.allow(peer, start + Duration::from_secs(59)));
    assert!(attempts.allow(peer, start + Duration::from_secs(60)));
}

#[test]
fn invite_attempts_caps_tracked_peers_and_shares_overflow_bucket() {
    let mut attempts = InviteAttempts::default();
    let now = Instant::now();

    // Fill the table to MAX_TRACKED_PEERS distinct IPs.
    for i in 1..=MAX_TRACKED_PEERS {
        assert!(attempts.allow(ipv6_peer(i), now), "peer {i} must fit");
    }
    assert_eq!(attempts.tracked_peer_count(), MAX_TRACKED_PEERS);
    assert_eq!(attempts.bucket_count(), MAX_TRACKED_PEERS);

    // An already-tracked IP keeps its own full per-peer budget without spilling.
    let existing = ipv6_peer(1);
    for _ in 1..PEER_ATTEMPTS {
        assert!(attempts.allow(existing, now));
    }
    assert!(!attempts.allow(existing, now));

    // Unseen peers past MAX_TRACKED_PEERS share a single bounded overflow bucket.
    for j in 0..PEER_ATTEMPTS {
        let unseen = ipv6_peer(MAX_TRACKED_PEERS + 1 + j);
        assert!(
            attempts.allow(unseen, now),
            "overflow attempt {j} within cap must pass"
        );
    }
    for j in PEER_ATTEMPTS..(PEER_ATTEMPTS + 50) {
        let unseen = ipv6_peer(MAX_TRACKED_PEERS + 1 + j);
        assert!(
            !attempts.allow(unseen, now),
            "overflow attempt {j} beyond cap must be rejected"
        );
    }
    assert_eq!(attempts.tracked_peer_count(), MAX_TRACKED_PEERS);
    assert_eq!(attempts.bucket_count(), MAX_TRACKED_PEERS + 1);

    // Unknown peer bucket stays independent of the overflow bucket.
    for _ in 0..UNKNOWN_PEER_ATTEMPTS {
        assert!(attempts.allow(None, now));
    }
    assert!(!attempts.allow(None, now));
    assert_eq!(attempts.bucket_count(), MAX_TRACKED_PEERS + 2);

    // After the 60 s window expires, buckets drain and new peers get dedicated slots again.
    let later = now + Duration::from_secs(60);
    let fresh = ipv6_peer(MAX_TRACKED_PEERS + 10_000);
    assert!(attempts.allow(fresh, later));
    assert_eq!(attempts.tracked_peer_count(), 1);
    assert_eq!(attempts.bucket_count(), 1);
}

#[test]
fn allow_attempt_recovers_from_poisoned_mutex() {
    let app_state = state();
    let lock = Arc::clone(&app_state.invite_attempts);
    let handle = std::thread::spawn(move || {
        let _guard = lock.lock().unwrap();
        panic!("simulated mutex poison");
    });
    assert!(handle.join().is_err());

    let req = Request::builder()
        .uri("/auth/github/start")
        .body(Body::empty())
        .unwrap();
    assert!(allow_attempt(&app_state, &req));
}

#[tokio::test]
async fn verification_jobs_and_task_policy_enforce_same_origin_for_cookies_and_allow_bearer() {
    let origin = "https://proofmesh.atan2.cc";
    let app = build_router(
        state_with(&[RouteGroup::Mcp, RouteGroup::Planner])
            .with_github_web(Some(Arc::new(CsrfWebFlow(origin))))
            .with_mcp_service(Some(Arc::new(AcceptingMcp)))
            .with_planner_service(Some(Arc::new(AcceptingPolicyPlanner))),
    );

    let member_cookie = format!(
        "{}={}",
        crate::extract::SESSION_COOKIE,
        session_cookie_for("member")
    );
    let admin_cookie = format!(
        "{}={}",
        crate::extract::SESSION_COOKIE,
        session_cookie_for("admin")
    );

    // 1. POST /api/verification-jobs
    let cross_origin_job = Request::builder()
        .method(axum::http::Method::POST)
        .uri("/api/verification-jobs")
        .header(header::COOKIE, &member_cookie)
        .header(header::ORIGIN, "https://evil.example")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from("{}"))
        .unwrap();
    let (status, _, body) = call(app.clone(), cross_origin_job).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(json(&body)["error"], "same-origin request required");

    let missing_origin_job = Request::builder()
        .method(axum::http::Method::POST)
        .uri("/api/verification-jobs")
        .header(header::COOKIE, &member_cookie)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from("{}"))
        .unwrap();
    let (status, _, body) = call(app.clone(), missing_origin_job).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(json(&body)["error"], "same-origin request required");

    let same_origin_job = Request::builder()
        .method(axum::http::Method::POST)
        .uri("/api/verification-jobs")
        .header(header::COOKIE, &member_cookie)
        .header(header::ORIGIN, origin)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from("{}"))
        .unwrap();
    let (status, _, _) = call(app.clone(), same_origin_job).await;
    assert_eq!(status, StatusCode::ACCEPTED);

    let bearer_job = post_json("/api/verification-jobs", Some("member"), json!({}));
    let (status, _, _) = call(app.clone(), bearer_job).await;
    assert_eq!(status, StatusCode::ACCEPTED);

    // 2. POST /api/tasks/t1/policy
    let cross_origin_policy = Request::builder()
        .method(axum::http::Method::POST)
        .uri("/api/tasks/t1/policy")
        .header(header::COOKIE, &admin_cookie)
        .header(header::ORIGIN, "https://evil.example")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"priority":20}"#))
        .unwrap();
    let (status, _, body) = call(app.clone(), cross_origin_policy).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(json(&body)["error"], "same-origin request required");

    let missing_origin_policy = Request::builder()
        .method(axum::http::Method::POST)
        .uri("/api/tasks/t1/policy")
        .header(header::COOKIE, &admin_cookie)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"priority":20}"#))
        .unwrap();
    let (status, _, body) = call(app.clone(), missing_origin_policy).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(json(&body)["error"], "same-origin request required");

    let same_origin_policy = Request::builder()
        .method(axum::http::Method::POST)
        .uri("/api/tasks/t1/policy")
        .header(header::COOKIE, &admin_cookie)
        .header(header::ORIGIN, origin)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"priority":20}"#))
        .unwrap();
    let (status, _, body) = call(app.clone(), same_origin_policy).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json(&body)["task_id"], "t1");
    assert_eq!(json(&body)["priority"], 20);

    let bearer_policy = post_json(
        "/api/tasks/t1/policy",
        Some("admin"),
        json!({"priority": 25}),
    );
    let (status, _, body) = call(app, bearer_policy).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json(&body)["task_id"], "t1");
    assert_eq!(json(&body)["priority"], 25);
}

#[tokio::test]
async fn task_policy_validates_and_forwards_expected_co_planners() {
    let app = build_router(
        state_with(&[RouteGroup::Planner])
            .with_planner_service(Some(Arc::new(AcceptingPolicyPlanner))),
    );
    for path in ["/api/tasks/t1/policy", "/api/v4/tasks/t1/policy"] {
        let post = |token, expected| {
            post_json(
                path,
                Some(token),
                json!({"co_planners":["bob"], "expected_co_planners":expected}),
            )
        };
        for bad in [json!(null), json!("lin"), json!(["lin", 1])] {
            assert_eq!(
                call(app.clone(), post("admin", bad)).await.0,
                StatusCode::BAD_REQUEST
            );
        }
        let (status, _, body) = call(app.clone(), post("admin", json!([]))).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json(&body)["co_planners"], json!(["bob"]));
        assert_eq!(
            call(app.clone(), post("admin", json!(["lin"]))).await.0,
            StatusCode::CONFLICT
        );
        assert_eq!(
            call(app.clone(), post("named-planner", json!(["lin"])))
                .await
                .0,
            StatusCode::FORBIDDEN
        );
    }
}
