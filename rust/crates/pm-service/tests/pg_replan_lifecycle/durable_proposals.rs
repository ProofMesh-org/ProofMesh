#[tokio::test]
async fn unnamed_host_cannot_review_its_mcp_proposal() {
    use pm_data::PlannerWriteRepository;
    use pm_domain::{ApplyReplanDecompositionRequest, RejectReplanProposalInput};
    use pm_service::auth::{AuthService, Credentials, StaticTokenConfig};

    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    let api = seed(&pool).await;
    pass(&api);
    let (mcp, bridge) = host(&pool, &api);
    let repo = PgRepositories::new(pool.clone());
    let planner = PlannerWriteService::new(repo.clone()).with_external_verifier(bridge);
    let auth = AuthService::new(
        repo.clone(),
        StaticTokenConfig {
            host_token: Some("test-host".into()),
            ..Default::default()
        },
    );
    let credential = || Credentials::Bearer("test-host");
    let proposer = McpSession::from_auth(auth.authenticate_mcp(credential(), 100.).await.unwrap());
    let response = call_tool(
        &mcp,
        &proposer,
        "replan_node",
        json!({
            "action": "propose", "node_id": "root", "keep_children": ["kept"],
            "glue_proof": "by exact kept", "rationale": "retain the verified branch"
        }),
        100.,
    )
    .await;
    assert_eq!(response["result"]["isError"], false, "{response}");
    let body = decode_tool_json(&response);
    let id = body["proposal_id"].as_str().unwrap();
    let proposal = repo.get_replan_proposal(id).await.unwrap().unwrap();
    assert_eq!(proposal.proposer_member, "anonymous");

    let actor = auth
        .authenticate_strict(credential(), 101.)
        .await
        .unwrap()
        .to_planner_actor()
        .unwrap();
    assert_eq!(actor.member_id, None);
    let before = api.enqueue_count();
    let approval = planner
        .approve_replan_proposal(&actor, Some("t"), id, "", 101.)
        .await;
    let rejection = planner
        .reject_replan_proposal_for_task(
            &actor,
            Some("t"),
            RejectReplanProposalInput {
                proposal_id: id.into(),
                review_note: String::new(),
                small_case: String::new(),
                counterexample: String::new(),
            },
            102.,
        )
        .await;
    assert_eq!(api.enqueue_count(), before);

    // Bypass the service to exercise both checks under FOR UPDATE. A reviewer
    // label in the write request cannot substitute for the authenticated actor.
    let context = repo
        .load_decomposition_verification_context(&proposal.target_node_id, &proposal.keep_children)
        .await
        .unwrap()
        .unwrap();
    let apply = repo
        .apply_replan_decomposition(
            &actor,
            &ApplyReplanDecompositionRequest {
                target_node_id: proposal.target_node_id.clone(),
                expected_version: Some(proposal.target_version),
                expected_context_digest: context.replan_context_digest().unwrap(),
                keep_children: proposal.keep_children.clone(),
                shared_child_ids: vec![],
                children: vec![],
                glue_proof: proposal.glue_proof.clone(),
                glue_helpers: String::new(),
                parent_imports: vec![],
                proposal_id: Some(id.into()),
                reviewer: Some("Planner".into()),
                review_note: String::new(),
                now: 103.,
            },
        )
        .await;
    let reject = repo
        .reject_replan_proposal(&actor, id, "Planner", "", 104.)
        .await;
    for error in [
        approval.unwrap_err(),
        rejection.unwrap_err(),
        apply.unwrap_err(),
        reject.unwrap_err(),
    ] {
        assert!(
            matches!(error, DomainError::Forbidden(ref code) if code == "named_member_required"),
            "{error:?}"
        );
    }
    assert_eq!(
        repo.get_replan_proposal(id).await.unwrap().unwrap(),
        proposal
    );

    let owner = session("planner", "Planner")
        .auth
        .to_planner_actor()
        .unwrap();
    let approved = planner
        .approve_replan_proposal(&owner, Some("t"), id, "", 105.)
        .await
        .unwrap();
    assert_eq!(approved["proposal_status"], "APPROVED", "{approved}");
    assert_eq!(approved["reviewed_by"], "Planner");
    pool.close().await;
    cleanup.finish().await;
}

#[tokio::test]
async fn replan_proposal_is_private_resumable_and_never_charges_the_lease() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    let api = seed(&pool).await;
    let (service, _) = host(&pool, &api);
    let mut proposer = session("prover", "Contributor");
    proposer.auth.instance_enabled = Some(true);
    proposer.auth.agent_id = Some("Contributor:1".into());
    proposer.instance_session = Some("instance-one".into());
    let args = json!({
        "action": "propose", "node_id": "branch",
        "child_specs": [{"node_id": "piece", "statement": "True"}],
        "glue_proof": "by exact piece", "rationale": "split a stalled branch"
    });
    let (a, b) = tokio::join!(
        call_tool(&service, &proposer, "replan_node", args.clone(), 100.0),
        call_tool(&service, &proposer, "replan_node", args.clone(), 100.0),
    );
    assert_eq!(a["result"]["isError"], true, "{a}");
    let pending = decode_tool_json(&a);
    assert_eq!(pending, decode_tool_json(&b));
    assert_eq!(pending["error_code"], "REPLAN_VERIFICATION_PENDING");
    let id = pending["job_id"].as_str().unwrap();
    assert_eq!(api.enqueue_count(), 1);
    let record: (String, String, i32, i32, bool) = sqlx::query_as(
        "SELECT job_id, verifier_request_id, node_version, lease_epoch, pending
         FROM external_verification_jobs WHERE node_id='branch'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(
        record,
        (
            id.into(),
            pending["request_id"].as_str().unwrap().into(),
            1,
            0,
            true
        )
    );
    drop(service);

    pass(&api);
    let (restarted, _) = host(&pool, &api);
    let mut different_instance = proposer.clone();
    different_instance.instance_session = Some("instance-two".into());
    for denied in [session("prover", "Stranger"), different_instance] {
        assert!(matches!(
            restarted
                .get_verification_job_http(&denied, id, 120.0)
                .await,
            Err(DomainError::Forbidden(_))
        ));
    }
    let still_pending: bool = sqlx::query_scalar("SELECT pending FROM external_verification_jobs")
        .fetch_one(pool.pool())
        .await
        .unwrap();
    assert!(
        still_pending,
        "read authorization must precede reconciliation"
    );
    let poll = call_tool(
        &restarted,
        &proposer,
        "get_verification_job",
        json!({"job_id": id}),
        121.0,
    )
    .await;
    let verdict = decode_tool_json(&poll);
    assert_eq!(verdict["pending"], false);
    assert_eq!(verdict["result"]["verified"], true);
    assert_eq!(verdict["result"]["verification_only"], true);
    let proposals: i64 = sqlx::query_scalar("SELECT count(*) FROM replan_proposals")
        .fetch_one(pool.pool())
        .await
        .unwrap();
    assert_eq!(proposals, 0);
    let (a, b) = tokio::join!(
        call_tool(&restarted, &proposer, "replan_node", args.clone(), 122.0),
        call_tool(&restarted, &proposer, "replan_node", args, 123.0),
    );
    assert_eq!(a["result"]["isError"], false, "{a}");
    assert_eq!(decode_tool_json(&a), decode_tool_json(&b));
    let counts: (i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM external_verification_jobs),
                (SELECT count(*) FROM replan_proposals WHERE status='PENDING'),
                (SELECT count(*) FROM verifications WHERE tier='GLUE' AND counts_toward_job_outcome=0)",
    ).fetch_one(pool.pool()).await.unwrap();
    assert_eq!(counts, (1, 1, 1));
    let lease: (String, i32, f64, f64, i32) = sqlx::query_as(
        "SELECT claimed_by, lease_epoch, lease_expires_at, initial_activity_deadline_at,
                verify_attempts_used FROM nodes WHERE node_id='branch'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(lease, ("Other:1".into(), 4, 500.0, 400.0, 2));
    let status = PgRepositories::new(pool.clone())
        .get_lease_status("branch", Some("Contributor:1"), 124.0)
        .await
        .unwrap()
        .unwrap();
    assert!(status.latest_submission_state.is_none());
    assert_eq!(api.enqueue_count(), 1);
    pool.close().await;
    cleanup.finish().await;
}

#[tokio::test]
async fn replan_legacy_reviewed_proposal_replay_preserves_pending_revision() {
    use pm_data::PlannerWriteRepository;
    use sha2::{Digest, Sha256};

    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    let api = seed(&pool).await;
    pass(&api);
    let repo = PgRepositories::new(pool.clone());
    let (original, _) = host(&pool, &api);
    let author = session("prover", "Contributor");
    let owner = session("planner", "Planner")
        .auth
        .to_planner_actor()
        .unwrap();
    let args = json!({
        "action": "propose", "node_id": "branch",
        "child_specs": [{"node_id": "piece", "statement": "True"}],
        "glue_proof": "by exact piece", "rationale": "split a stalled branch"
    });
    let old =
        decode_tool_json(&call_tool(&original, &author, "replan_node", args.clone(), 100.).await);
    let old_id = old["proposal_id"].as_str().unwrap();
    drop(original);

    // Reconstruct the v4.6.1 reservation independently. A replay against a
    // job keyed only by the current implementation would miss upgrade drift.
    let mut legacy = api.payloads.lock().unwrap()[0].clone();
    legacy.request.request_id.clear();
    legacy.request.delivery_id.clear();
    legacy.submitter_member_id = None;
    let intent: String = sqlx::query_scalar("SELECT payload_json FROM external_verification_jobs")
        .fetch_one(pool.pool())
        .await
        .unwrap();
    let actor = PlannerActor {
        role: "prover".into(),
        member_id: Some("Contributor".into()),
    };
    let key = serde_json::to_vec(&(
        "pm-replan-job-v1",
        actor,
        &author.auth.agent_id,
        &author.instance_session,
        serde_json::from_str::<Value>(&intent).unwrap(),
        &legacy,
    ))
    .unwrap();
    let digest = hex::encode(Sha256::digest(key));
    let request_id = format!("pmreplan-{digest}-0");
    legacy.request.request_id = request_id.clone();
    legacy.request.delivery_id = request_id.clone();
    sqlx::query(
        "UPDATE external_verification_jobs SET submission_id=$1, request_digest=$2,
        verifier_request_id=$3, verifier_request_json=$4",
    )
    .bind(format!("replan_{digest}_0"))
    .bind(&digest)
    .bind(&request_id)
    .bind(json!(legacy.request).to_string())
    .execute(pool.pool())
    .await
    .unwrap();
    repo.reject_replan_proposal(&owner, old_id, "Planner", "revise the proof", 101.)
        .await
        .unwrap();
    let reviewed = repo.get_replan_proposal(old_id).await.unwrap().unwrap();
    assert_eq!(reviewed.status, "REJECTED");

    let (upgraded, _) = host(&pool, &api);
    let mut revision = args.clone();
    revision["glue_proof"] = json!("by trivial");
    let newer =
        decode_tool_json(&call_tool(&upgraded, &author, "replan_node", revision, 102.).await);
    let new_id = newer["proposal_id"].as_str().unwrap();
    let pending = repo.get_replan_proposal(new_id).await.unwrap().unwrap();
    assert_eq!(pending.status, "PENDING");
    assert_eq!(
        api.payloads.lock().unwrap()[1]
            .submitter_member_id
            .as_deref(),
        Some("Contributor")
    );

    let replay = decode_tool_json(&call_tool(&upgraded, &author, "replan_node", args, 103.).await);
    assert_eq!(replay["proposal_id"], old_id);
    assert_eq!(replay["status"], "REJECTED");
    assert_eq!(api.enqueue_count(), 2);
    assert_eq!(
        repo.get_replan_proposal(old_id).await.unwrap().unwrap(),
        reviewed
    );
    assert_eq!(
        repo.get_replan_proposal(new_id).await.unwrap().unwrap(),
        pending
    );
    pool.close().await;
    cleanup.finish().await;
}

#[tokio::test]
async fn replan_approval_preserves_anonymous_member_as_submitter() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    let api = seed(&pool).await;
    pass(&api);
    let (service, bridge) = host(&pool, &api);
    let author = session("prover", "anonymous");
    let proposal = decode_tool_json(
        &call_tool(
            &service,
            &author,
            "replan_node",
            json!({
                "action": "propose", "node_id": "branch",
                "child_specs": [{"node_id": "piece", "statement": "True"}],
                "glue_proof": "by exact piece", "rationale": "split a stalled branch"
            }),
            100.,
        )
        .await,
    );
    let owner = session("planner", "Planner")
        .auth
        .to_planner_actor()
        .unwrap();
    let planner =
        PlannerWriteService::new(PgRepositories::new(pool.clone())).with_external_verifier(bridge);
    let approved = planner
        .approve_replan_proposal(
            &owner,
            Some("t"),
            proposal["proposal_id"].as_str().unwrap(),
            "",
            101.,
        )
        .await
        .unwrap();
    assert_eq!(approved["proposal_status"], "APPROVED");
    assert_eq!(api.enqueue_count(), 2);
    assert_eq!(
        api.payloads.lock().unwrap()[1]
            .submitter_member_id
            .as_deref(),
        Some("anonymous")
    );
    pool.close().await;
    cleanup.finish().await;
}
