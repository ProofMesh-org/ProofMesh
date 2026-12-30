use super::*;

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
