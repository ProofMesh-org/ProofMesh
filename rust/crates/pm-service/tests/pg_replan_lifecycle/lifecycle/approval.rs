async fn check_replan_approval(
    pool: &PgPoolHandle,
    repo: &PgRepositories,
    api: &Arc<MockTrustedApi>,
    planner_svc: &PlannerWriteService<PgRepositories>,
    planner_actor: &PlannerActor,
    p1_id: &str,
    p2_id: &str,
) {
    // Simulate a slow worker and a retry from an independent Host. Keep the
    // original proposal, lease, verified sibling and version until a signed pass.
    let before = api.enqueue_count();
    api.set_status(TrustedJobStatus::Pending {
        state: "queued".into(),
    });
    let pending = planner_svc
        .approve_replan_proposal(planner_actor, Some("t-replan"), p1_id, "", 109.1)
        .await
        .unwrap();
    assert_eq!(pending["error_code"], "REPLAN_VERIFICATION_PENDING");
    assert_eq!(pending["proposal_id"], p1_id);
    assert_eq!(pending["proposal_status"], "PENDING");
    assert_eq!(pending["retryable"], true);
    assert_eq!(api.enqueue_count(), before + 1);
    let req = api.requests.lock().unwrap().last().unwrap().clone();
    assert_eq!(pending["request_id"], req.request_id);
    assert_eq!(req.delivery_id, req.request_id);

    api.set_status(TrustedJobStatus::Pending {
        state: "leased".into(),
    });
    let restarted = PlannerWriteService::new(repo.clone()).with_external_verifier(Arc::new(
        ExternalVerifierBridge::new(repo.clone(), api.clone()),
    ));
    let second = restarted
        .approve_replan_proposal(planner_actor, Some("t-replan"), p1_id, "new note", 109.2)
        .await
        .unwrap();
    assert_eq!(pending, second);
    assert_eq!(api.enqueue_count(), before + 1);
    let state: (String, i32, String, String) = sqlx::query_as(
        "SELECT p.status, n.version, k.status, d.status FROM replan_proposals p
         JOIN nodes n ON n.node_id = p.target_node_id
         JOIN nodes k ON k.node_id = 'n_keep'
         JOIN nodes d ON d.node_id = 'n_drop'
         WHERE p.proposal_id = $1",
    )
    .bind(p1_id)
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(
        state,
        ("PENDING".into(), 1, "VERIFIED".into(), "LEASED".into())
    );

    api.set_status(TrustedJobStatus::Completed {
        outcome: "passed".into(),
        trusted: true,
        failure_class: None,
        verified: true,
        receipt_json: json!({"verified": true}),
    });
    let approved = planner_svc
        .approve_replan_proposal(
            planner_actor,
            Some("t-replan"),
            p1_id,
            "clean decomposition",
            110.0,
        )
        .await
        .expect("direct planner approval");
    assert_eq!(api.enqueue_count(), before + 1);
    assert_eq!(approved["status"], "DECOMPOSED");
    assert_eq!(approved["version"], 2);
    assert_eq!(approved["proposal_status"], "APPROVED");
    assert_eq!(approved["kept_children"], json!(["n_keep"]));
    assert_eq!(approved["pruned_children"], json!(["n_drop"]));
    assert_eq!(approved["new_children"], json!(["n_new_1"]));

    // Check DB invariants: n_keep stays VERIFIED, n_drop is PRUNED, active session released,
    // n_new_1 is OPEN, p1 is APPROVED, competing p2 is SUPERSEDED.
    let keep_status: String =
        sqlx::query_scalar("SELECT status FROM nodes WHERE node_id = 'n_keep'")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(keep_status, "VERIFIED");
    let drop_status: String =
        sqlx::query_scalar("SELECT status FROM nodes WHERE node_id = 'n_drop'")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(drop_status, "PRUNED");
    let sess_outcome: String = sqlx::query_scalar(
        "SELECT outcome FROM contribution_sessions WHERE node_id = 'n_drop' LIMIT 1",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(sess_outcome, "FORCE_RELEASED");
    let new_status: String =
        sqlx::query_scalar("SELECT status FROM nodes WHERE node_id = 'n_new_1'")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(new_status, "OPEN");
    let p2_status: String =
        sqlx::query_scalar("SELECT status FROM replan_proposals WHERE proposal_id = $1")
            .bind(p2_id)
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(p2_status, "SUPERSEDED");

    // 6. Stale proposal targeting v1 (while n_root is now v2) auto-supersedes without Lean call.
    sqlx::query(
        "INSERT INTO replan_proposals(
             proposal_id, task_id, target_node_id, proposer_member,
             status, keep_children, shared_child_ids, child_specs,
             glue_proof, glue_helpers, rationale, target_version, created_at
         ) VALUES (
             'rp_stale_v1', 't-replan', 'n_root', 'Ada',
             'PENDING', '[\"n_keep\"]', '[]', '[]',
             'exact n_keep', '', 'old v1 proposal', 1, 100.0
         )",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let before_enqueues = api.enqueue_count();
    let stale_err = planner_svc
        .approve_replan_proposal(
            planner_actor,
            Some("t-replan"),
            "rp_stale_v1",
            "try stale",
            115.0,
        )
        .await;
    assert!(
        matches!(stale_err, Err(DomainError::Conflict(_))),
        "{stale_err:?}"
    );
    assert_eq!(
        api.enqueue_count(),
        before_enqueues,
        "stale proposal must not dispatch to Lean verifier"
    );
    let stale_status: String =
        sqlx::query_scalar("SELECT status FROM replan_proposals WHERE proposal_id = 'rp_stale_v1'")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(stale_status, "SUPERSEDED");
}
