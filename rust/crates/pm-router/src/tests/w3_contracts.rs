//! Wave 3 (`PR-W3-01`) router contract tests:
//! - `POST /api/tasks/{task_id}/nodes/{node_id}/review-count-counterexample` (`C-012`)
//! - `POST /api/tasks/{task_id}/nodes/{node_id}/release`

use super::*;
use pm_domain::{ReviewCountCounterexampleRequest, ReviewCountCounterexampleResult};
use std::sync::Arc;

struct CounterexampleTestPlanner;

#[async_trait::async_trait]
impl PlannerControlService for CounterexampleTestPlanner {
    fn default_backend(&self) -> &str {
        "lean"
    }
    async fn authenticate(
        &self,
        credentials: Credentials<'_>,
        now: f64,
    ) -> Result<AuthContext, DomainError> {
        match credentials {
            Credentials::Bearer(raw) if raw == session_cookie_for("named-planner") => {
                Ok(context(Some("PlanA"), "planner"))
            }
            _ => StubPlanner.authenticate(credentials, now).await,
        }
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
        if task_id == "T-1" && matches!(node_id, "n-1" | "n-conflict") {
            Ok(())
        } else {
            Err(DomainError::NotFound(format!("{task_id}/{node_id}")))
        }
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
        _actor: &pm_domain::PlannerActor,
        node_id: &str,
        reason: &str,
        expected_lease_epoch: Option<i32>,
        _now: f64,
    ) -> Result<pm_domain::ForceReleaseNodeResult, DomainError> {
        if expected_lease_epoch.is_some_and(|epoch| epoch != 7) {
            return Err(DomainError::Conflict("stale_lease".into()));
        }
        Ok(pm_domain::ForceReleaseNodeResult {
            node_id: node_id.into(),
            status: "OPEN".into(),
            released: true,
            reason: reason.into(),
        })
    }
    async fn review_count_counterexample(
        &self,
        _actor: &pm_domain::PlannerActor,
        req: &ReviewCountCounterexampleRequest,
    ) -> Result<ReviewCountCounterexampleResult, DomainError> {
        if req.node_id == "n-conflict" {
            return Err(DomainError::Conflict(
                "counterexample was already reviewed".into(),
            ));
        }
        Ok(ReviewCountCounterexampleResult {
            node_id: req.node_id.clone(),
            version: 2,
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
        task_id: &str,
        status: Option<&str>,
    ) -> Result<Vec<pm_domain::ReplanProposalDetail>, DomainError> {
        StubPlanner.list_replan_proposals(task_id, status).await
    }
    async fn approve_replan_proposal(
        &self,
        actor: &pm_domain::PlannerActor,
        task_id: &str,
        proposal_id: &str,
        review_note: &str,
        now: f64,
    ) -> Result<Value, DomainError> {
        StubPlanner
            .approve_replan_proposal(actor, task_id, proposal_id, review_note, now)
            .await
    }
    async fn reject_replan_proposal(
        &self,
        actor: &pm_domain::PlannerActor,
        task_id: &str,
        input: pm_domain::RejectReplanProposalInput,
        now: f64,
    ) -> Result<pm_domain::RejectReplanProposalResult, DomainError> {
        StubPlanner
            .reject_replan_proposal(actor, task_id, input, now)
            .await
    }
}

fn counterexample_app() -> Router {
    let state = AppState::new(Arc::new(StubService {
        runtime_result: Ok(runtime_info()),
        live_error: None,
    }))
    .with_routes([RouteGroup::Planner].into_iter().collect())
    .with_planner_service(Some(Arc::new(CounterexampleTestPlanner)));
    build_router(state)
}

fn post_review(path: &str, token: Option<&str>, body: Value) -> Request<Body> {
    let mut b = Request::builder()
        .method(axum::http::Method::POST)
        .uri(path)
        .header(header::CONTENT_TYPE, "application/json");
    if let Some(tok) = token {
        b = b.header(header::AUTHORIZATION, format!("Bearer {tok}"));
    }
    b.body(Body::from(body.to_string())).expect("request")
}

#[tokio::test]
async fn release_checks_epoch_and_rejects_unguarded_browser_writes() {
    let app = counterexample_app();
    let path = "/api/tasks/T-1/nodes/n-1/release";
    let post = |body| post_review(path, Some("named-planner"), body);
    for bad in [
        json!(null),
        json!(false),
        json!(0),
        json!(-1),
        json!("7"),
        json!(1.5),
        json!(2147483648_i64),
    ] {
        let req = post(json!({"expected_lease_epoch":bad}));
        assert_eq!(call(app.clone(), req).await.0, StatusCode::BAD_REQUEST);
    }
    let old_ui = post(json!({"reason":"workbench_force_release"}));
    assert_eq!(call(app.clone(), old_ui).await.0, StatusCode::CONFLICT);
    let mut browser = post(json!({}));
    browser
        .headers_mut()
        .insert(header::HOST, "mesh.example".parse().unwrap());
    browser
        .headers_mut()
        .insert(header::ORIGIN, "https://mesh.example".parse().unwrap());
    assert_eq!(call(app.clone(), browser).await.0, StatusCode::CONFLICT);
    let stale = post(json!({"expected_lease_epoch":6}));
    assert_eq!(call(app.clone(), stale).await.0, StatusCode::CONFLICT);
    let current = post(json!({"reason":"workbench_force_release","expected_lease_epoch":7}));
    assert_eq!(call(app.clone(), current).await.0, StatusCode::OK);
    // Retain the earlier contract for non-browser planner scripts.
    assert_eq!(
        call(app, post(json!({"reason":"maintenance"}))).await.0,
        StatusCode::OK
    );
}

#[tokio::test]
async fn review_count_counterexample_enforces_auth_validation_and_transitions() {
    let app = counterexample_app();
    let path = "/api/tasks/T-1/nodes/n-1/review-count-counterexample";

    // Anonymous -> 401
    let (status, _, _) = call(
        app.clone(),
        post_review(
            path,
            None,
            json!({"failure_id": 7, "decision": "confirm", "review_note": "verified"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // Non-planner prover -> 403
    let (status, _, _) = call(
        app.clone(),
        post_review(
            path,
            Some("member"),
            json!({"failure_id": 7, "decision": "confirm", "review_note": "verified"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Cookie-authenticated cross-origin -> 403 CSRF guard
    let csrf_req = Request::builder()
        .method(axum::http::Method::POST)
        .uri(path)
        .header(header::HOST, "mesh.example")
        .header(header::ORIGIN, "https://evil.example")
        .header(header::COOKIE, "__Host-proofmesh_session=pm_web_test")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            json!({"failure_id": 7, "decision": "confirm", "review_note": "verified"}).to_string(),
        ))
        .expect("request");
    let (status, _, _) = call(app.clone(), csrf_req).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Invalid payloads -> 400 (boolean/float/string/non-positive failure_id, bad decision, empty note, unknown key)
    for bad_body in [
        json!({"failure_id": true, "decision": "confirm", "review_note": "ok"}),
        json!({"failure_id": 7.5, "decision": "confirm", "review_note": "ok"}),
        json!({"failure_id": "7", "decision": "confirm", "review_note": "ok"}),
        json!({"failure_id": 0, "decision": "confirm", "review_note": "ok"}),
        json!({"failure_id": -2, "decision": "confirm", "review_note": "ok"}),
        json!({"failure_id": 7, "decision": "approve", "review_note": "ok"}),
        json!({"failure_id": 7, "decision": "confirm", "review_note": "   "}),
        json!({"failure_id": 7, "decision": "confirm", "review_note": "x".repeat(2049)}),
        json!({"failure_id": 7, "decision": "confirm", "review_note": "ok", "extra": 1}),
    ] {
        let (status, _, _) = call(
            app.clone(),
            post_review(path, Some("named-planner"), bad_body.clone()),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "expected 400 for body {bad_body}"
        );
    }

    // Node not in task -> 404
    let (status, _, _) = call(
        app.clone(),
        post_review(
            "/api/tasks/T-other/nodes/n-1/review-count-counterexample",
            Some("named-planner"),
            json!({"failure_id": 7, "decision": "confirm", "review_note": "verified"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Already reviewed -> 409
    let (status, _, _) = call(
        app.clone(),
        post_review(
            "/api/tasks/T-1/nodes/n-conflict/review-count-counterexample",
            Some("named-planner"),
            json!({"failure_id": 7, "decision": "confirm", "review_note": "verified"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);

    // Confirm -> 200 NEEDS_REPLAN
    let (status, _, body) = call(
        app.clone(),
        post_review(
            path,
            Some("named-planner"),
            json!({"failure_id": 7, "decision": "confirm", "review_note": "  reproduced n=6  "}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let confirmed = json(&body);
    assert_eq!(confirmed["node_id"], "n-1");
    assert_eq!(confirmed["version"], 2);
    assert_eq!(confirmed["failure_id"], 7);
    assert_eq!(confirmed["disposition"], "CONFIRMED");
    assert_eq!(confirmed["status"], "NEEDS_REPLAN");

    // Dismiss -> 200 OPEN
    let (status, _, body) = call(
        app,
        post_review(
            path,
            Some("admin"),
            json!({"failure_id": 8, "decision": "dismiss", "review_note": "false alarm"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let dismissed = json(&body);
    assert_eq!(dismissed["failure_id"], 8);
    assert_eq!(dismissed["disposition"], "DISMISSED");
    assert_eq!(dismissed["status"], "OPEN");
}

#[tokio::test]
async fn counterexample_review_requires_same_origin_for_planner_cookies() {
    let origin = "https://mesh.example";
    let path = "/api/tasks/T-1/nodes/n-1/review-count-counterexample";
    let app = build_router(
        state_with(&[RouteGroup::Planner])
            .with_github_web(Some(Arc::new(auth_csrf_ratelimit::CsrfWebFlow(origin))))
            .with_planner_service(Some(Arc::new(CounterexampleTestPlanner))),
    );
    let cookie = format!(
        "{}={}",
        crate::extract::SESSION_COOKIE,
        session_cookie_for("named-planner")
    );
    for (source, expected) in [
        (None, StatusCode::FORBIDDEN),
        (Some("https://evil.example"), StatusCode::FORBIDDEN),
        (Some(origin), StatusCode::OK),
    ] {
        let mut request = post_review(
            path,
            None,
            json!({
                "failure_id": 7, "decision": "confirm", "review_note": "verified"
            }),
        );
        request
            .headers_mut()
            .insert(header::COOKIE, cookie.parse().unwrap());
        if let Some(value) = source {
            request
                .headers_mut()
                .insert(header::ORIGIN, value.parse().unwrap());
        }
        let (status, _, body) = call(app.clone(), request).await;
        assert_eq!(status, expected);
        if expected == StatusCode::OK {
            assert_eq!(json(&body)["disposition"], "CONFIRMED");
        } else {
            assert_eq!(json(&body)["error"], "same-origin request required");
        }
    }
    let (status, _, body) = call(app, request_with_token(path, "admin")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(json(&body)["error"], "route_not_taken_over");
}
