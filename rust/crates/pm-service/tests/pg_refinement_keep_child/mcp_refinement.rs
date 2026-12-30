#[tokio::test]
async fn refinement_keep_child_commits_leases_and_replays_without_duplicates() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    insert_task(&pool, "t").await;
    insert_leased(&pool, "t", "root", "Ada:1", 3).await;
    insert_leased(&pool, "t", "sh", "Bob:1", 2).await;

    let runtime = Arc::new(CommitRuntime::new(PgRepositories::new(pool.clone())));
    let service = service(&pool, &runtime, None);
    let session = prover_session();
    let shared_before: (String, Option<String>, i32, Option<f64>, i32) = sqlx::query_as(
        "SELECT status, claimed_by, lease_epoch, lease_expires_at, version FROM nodes WHERE node_id='sh'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();

    let args = refinement_args(json!("c1"));
    let first = call(&service, &session, "decompose_node", args.clone()).await;
    let payload = ok_payload(&first);
    assert_eq!(payload["status"], "DECOMPOSED", "{payload}");
    assert_eq!(payload["replayed"], false, "{payload}");
    assert_eq!(payload["kept_claim"]["node_id"], "c1", "{payload}");
    assert_eq!(payload["kept_claim"]["task_id"], "t", "{payload}");
    assert_eq!(payload["kept_claim"]["status"], "LEASED", "{payload}");
    assert_eq!(payload["kept_claim"]["claimed_by"], "Ada:1", "{payload}");
    assert_eq!(payload["kept_claim"]["lease_epoch"], 1, "{payload}");
    assert!(payload["keep_status"].is_null(), "{payload}");
    assert!(payload["keep_reason"].is_null(), "{payload}");

    // The parent is split, the retained child is leased to the submitting
    // agent, the sibling stays open, and the shared node's lease is untouched.
    let parent: (String, Option<String>) =
        sqlx::query_as("SELECT status, claimed_by FROM nodes WHERE node_id='root'")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(parent, ("DECOMPOSED".to_string(), None));
    let kept: (String, Option<String>, i32, Option<f64>) = sqlx::query_as(
        "SELECT status, claimed_by, lease_epoch, lease_expires_at FROM nodes WHERE node_id='c1'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(kept.0, "LEASED");
    assert_eq!(kept.1.as_deref(), Some("Ada:1"));
    assert_eq!(kept.2, 1);
    assert!(kept.3.unwrap() > NOW);
    let sibling: (String, Option<String>) =
        sqlx::query_as("SELECT status, claimed_by FROM nodes WHERE node_id='c2'")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(sibling, ("OPEN".to_string(), None));
    let shared_after: (String, Option<String>, i32, Option<f64>, i32) = sqlx::query_as(
        "SELECT status, claimed_by, lease_epoch, lease_expires_at, version FROM nodes WHERE node_id='sh'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(shared_before, shared_after);

    let session_count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM contribution_sessions \
         WHERE node_id='c1' AND member_key='Ada' AND agent_id='Ada:1' AND outcome='ACTIVE'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(session_count, 1);
    let receipt: (String, String, Option<String>, Option<i32>) = sqlx::query_as(
        "SELECT operation, request_digest, kept_node_id, kept_epoch FROM submission_receipts",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(receipt.0, "submit_refinement");
    assert_eq!(receipt.1.len(), 64);
    assert_eq!(receipt.2.as_deref(), Some("c1"));
    assert_eq!(receipt.3, Some(1));

    let calls = runtime.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].auth.member_id.as_deref(), Some("Ada"));
    assert_eq!(calls[0].auth.primary_role.as_deref(), Some("prover"));
    assert_eq!(calls[0].commit_req.keep_child_id.as_deref(), Some("c1"));
    assert_eq!(calls[0].commit_req.keep_fallback, "rollback");
    assert_eq!(calls[0].commit_req.operation, "submit_refinement");
    assert_eq!(
        calls[0].commit_req.request_digest.as_deref(),
        Some(calls[0].request_digest.as_str())
    );
    let first_digest = calls[0].request_digest.clone();

    // Replay the same request through the canonical mode: digest, outcome, and
    // kept lease are unchanged.
    let replay = call(&service, &session, "decompose_node", args.clone()).await;
    let replay_payload = ok_payload(&replay);
    assert_eq!(replay_payload["replayed"], true, "{replay_payload}");
    assert_eq!(replay_payload["kept_claim"]["node_id"], "c1");
    assert_eq!(replay_payload["kept_claim"]["lease_epoch"], 1);
    let calls = runtime.calls();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[1].request_digest, first_digest);
    let counts: (i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM nodes), (SELECT count(*) FROM submission_receipts), \
         (SELECT count(*) FROM contribution_sessions WHERE node_id='c1')",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(counts, (4, 1, 1));
    let kept_epoch: (i32, i32) =
        sqlx::query_as("SELECT lease_epoch, (SELECT lease_epoch FROM nodes WHERE node_id='sh') FROM nodes WHERE node_id='c1'")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(kept_epoch, (1, 2));

    // `keep_child_id` participates in the canonical request digest: reusing the
    // same submission id with another retained child conflicts and mutates nothing.
    let mut changed = args.clone();
    changed["keep_child_id"] = json!("c2");
    let conflict = call(&service, &session, "decompose_node", changed).await;
    let message = error_text(&conflict);
    assert!(
        message.contains("submission_id already used with a different request digest"),
        "{message}"
    );
    let calls = runtime.calls();
    assert_eq!(calls.len(), 3);
    assert_ne!(calls[2].request_digest, first_digest);
    let counts_after: (i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM nodes), (SELECT count(*) FROM submission_receipts), \
         (SELECT count(*) FROM contribution_sessions WHERE node_id='c2')",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(counts_after, (4, 1, 0));
    let c2: (String, Option<String>) =
        sqlx::query_as("SELECT status, claimed_by FROM nodes WHERE node_id='c2'")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(c2, ("OPEN".to_string(), None));

    pool.close().await;
    cleanup.finish().await;
}

#[tokio::test]
async fn refinement_keep_child_validation_rejects_before_verification() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    insert_task(&pool, "t").await;
    insert_leased(&pool, "t", "root", "Ada:1", 3).await;
    insert_leased(&pool, "t", "sh", "Bob:1", 2).await;

    let runtime = Arc::new(CommitRuntime::new(PgRepositories::new(pool.clone())));
    let service = service(&pool, &runtime, None);
    let session = prover_session();

    let mut cases: Vec<(Value, &str)> = vec![
        (json!({"keep_child_id": "sh"}), "child_specs"),
        (json!({"keep_child_id": "missing"}), "child_specs"),
        (json!({"keep_child_id": ""}), "keep_child_id"),
        (json!({"keep_child_id": 7}), "keep_child_id"),
        (
            json!({"keep_child_id": "c1", "keep_hole": "h"}),
            "keep_hole is only valid",
        ),
        (
            json!({"keep_child_id": "c1", "keep_fallback": "open"}),
            "keep_fallback",
        ),
        (json!({"keep_fallback": "open"}), "keep_fallback"),
        (json!({"keep_fallback": 7}), "keep_fallback"),
    ];
    cases.push((
        json!({"keep_child_id": "c1", "shared_child_ids": ["sh", "c1"]}),
        "shared_child_ids",
    ));

    for (patch, expected) in cases {
        let mut args = refinement_args(Value::Null);
        args.as_object_mut()
            .unwrap()
            .extend(patch.as_object().unwrap().clone());
        let reply = call(&service, &session, "decompose_node", args.clone()).await;
        let message = error_text(&reply);
        assert!(
            message.contains(expected),
            "{args} => {message} (expected {expected})"
        );
        assert_eq!(
            runtime.call_count(),
            0,
            "{args} must be rejected before verification dispatch"
        );
    }

    // Skeleton mode keeps its existing keep_hole flow and rejects the
    // refinement-only field explicitly.
    let skeleton = json!({
        "mode": "skeleton",
        "node_id": "root",
        "agent_id": "Ada:1",
        "skeleton_proof": "have h : True := by sorry",
        "lease_epoch": 3,
        "submission_id": "skel-keep-1",
        "keep_child_id": "c1"
    });
    let reply = call(&service, &session, "decompose_node", skeleton).await;
    let message = error_text(&reply);
    assert!(message.contains("keep_child_id is only valid"), "{message}");
    assert_eq!(runtime.call_count(), 0);

    // None of the rejected calls changed the graph or issued a lease/receipt.
    let parent: (String, Option<String>) =
        sqlx::query_as("SELECT status, claimed_by FROM nodes WHERE node_id='root'")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(parent, ("LEASED".to_string(), Some("Ada:1".to_string())));
    let counts: (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM nodes), (SELECT count(*) FROM submission_receipts)",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(counts, (2, 0));

    pool.close().await;
    cleanup.finish().await;
}

#[tokio::test]
async fn refinement_keep_child_rolls_back_on_quota_failure_then_plain_retry_succeeds() {
    check_retained_child_quota(prover_session()).await;
}

#[tokio::test]
async fn planner_retaining_a_child_uses_the_planner_limit() {
    let mut planner = prover_session();
    planner.auth.roles.insert("planner".into());
    planner.auth.primary_role = Some("planner".into());
    check_retained_child_quota(planner).await;
}

async fn check_retained_child_quota(session: McpSession) {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    insert_task(&pool, "t").await;
    insert_leased(&pool, "t", "root", "Ada:1", 3).await;
    // Another active lease held by the same member makes the retained-child
    // lease exceed max_active_leases_per_member=1 after the parent is split.
    insert_leased(&pool, "t", "hold", "Ada:1", 1).await;
    insert_leased(&pool, "t", "sh", "Bob:1", 2).await;

    let runtime = Arc::new(CommitRuntime::new(PgRepositories::new(pool.clone())));
    // Set only the caller's limit to one. Using the other limit would allow the transfer.
    let service = if session.auth.planner() {
        let mut config = McpConfig::default().with_external_verifier(runtime.clone());
        config.native_decomposition = true;
        config.max_active_leases_per_planner = 1;
        McpService::new(PgRepositories::new(pool.clone()), config)
    } else {
        service(&pool, &runtime, Some(1))
    };
    let shared_before: (String, Option<String>, i32, Option<f64>, i32) = sqlx::query_as(
        "SELECT status, claimed_by, lease_epoch, lease_expires_at, version FROM nodes WHERE node_id='sh'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();

    let args = refinement_args(json!("c1"));
    let failed = call(&service, &session, "decompose_node", args.clone()).await;
    let message = error_text(&failed);
    assert!(message.contains("LEASE_LIMIT_REACHED"), "{message}");
    assert_eq!(runtime.call_count(), 1);

    // Default rollback: the whole split is absent, the parent lease survives,
    // no kept lease was issued, and shared/other leases are unchanged.
    let parent: (String, Option<String>, i32) =
        sqlx::query_as("SELECT status, claimed_by, lease_epoch FROM nodes WHERE node_id='root'")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(parent, ("LEASED".to_string(), Some("Ada:1".to_string()), 3));
    let counts: (i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM nodes WHERE node_id IN ('c1','c2')), \
         (SELECT count(*) FROM submission_receipts), \
         (SELECT count(*) FROM contribution_sessions WHERE node_id IN ('c1','c2'))",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(counts, (0, 0, 0));
    let shared_after: (String, Option<String>, i32, Option<f64>, i32) = sqlx::query_as(
        "SELECT status, claimed_by, lease_epoch, lease_expires_at, version FROM nodes WHERE node_id='sh'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(shared_before, shared_after);
    let hold: (String, Option<String>, i32) =
        sqlx::query_as("SELECT status, claimed_by, lease_epoch FROM nodes WHERE node_id='hold'")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(hold, ("LEASED".to_string(), Some("Ada:1".to_string()), 1));

    // Release the extra lease and retry without keep_child_id: the original
    // refinement behaviour (both children open, no kept_claim) is preserved.
    sqlx::query(
        "UPDATE nodes SET status='OPEN', claimed_by=NULL, lease_expires_at=NULL WHERE node_id='hold'",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let mut plain = args.clone();
    plain.as_object_mut().unwrap().remove("keep_child_id");
    plain["submission_id"] = json!("ref-keep-2");
    let retried = call(&service, &session, "decompose_node", plain).await;
    let payload = ok_payload(&retried);
    assert_eq!(payload["status"], "DECOMPOSED", "{payload}");
    assert!(payload["kept_claim"].is_null(), "{payload}");
    assert_eq!(payload["replayed"], false, "{payload}");
    let rows: (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM nodes WHERE status='LEASED'), \
         (SELECT count(*) FROM nodes WHERE node_id IN ('c1','c2') AND status='OPEN')",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(rows, (1, 2));
    let calls = runtime.calls();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[1].commit_req.keep_child_id, None);
    assert_eq!(calls[1].commit_req.keep_fallback, "rollback");
    assert_ne!(calls[0].request_digest, calls[1].request_digest);

    pool.close().await;
    cleanup.finish().await;
}
