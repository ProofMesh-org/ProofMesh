#[tokio::test]
async fn later_submissions_and_new_epochs_never_overwrite_prior_results() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    insert_task(&pool, "t").await;
    insert_leased(&pool, "t", "m1", "Ada", "Ada", 5).await;
    insert_leased(&pool, "t", "k", "Ada", "Ada", 3).await;
    insert_open(&pool, "t", "sh").await;
    let repo = PgRepositories::new(pool.clone());
    let runtime = Arc::new(RecordingRuntime::new());
    let service = service(&pool, &runtime);
    let ada = prover_session("Ada");

    // Case A: earlier sub-A failed at (node m1, epoch 5); later sub-B on the SAME node
    // and SAME epoch succeeds. Querying sub-A still returns sub-A's failure.
    let a_job = reserve_job(
        &repo,
        40,
        "submit_refinement",
        "t",
        "m1",
        "Ada",
        "Ada",
        5,
        "sub-A",
        None,
    )
    .await;
    repo.complete_external_job(
        &a_job, "{}",
        &json!({"ok": false, "execution_class": "PROOF_REJECTED", "retryable": false, "error": "first attempt rejected"}).to_string(),
        false,
        NOW + 15.0,
    )
    .await
    .unwrap()
    .expect("sub-A failed");
    let b_job = reserve_job(
        &repo,
        41,
        "submit_refinement",
        "t",
        "m1",
        "Ada",
        "Ada",
        5,
        "sub-B",
        None,
    )
    .await;
    let b_req = decomp_req(
        "submit_refinement",
        "m1",
        "Ada",
        "Ada",
        5,
        "sub-B",
        &["b_child_1", "b_child_2"],
        &["sh"],
        &"4".repeat(64),
    );
    repo.commit_decomposition_and_complete_job(&b_req, &b_job, "{}", None, NOW + 30.0)
        .await
        .expect("sub-B succeeds on same node and epoch");

    let view_a = query_status(
        &service,
        &ada,
        sub_args("submit_refinement", "m1", 5, "sub-A"),
    )
    .await;
    assert_eq!(view_a["status"], "failed", "{view_a}");
    assert_eq!(view_a["job_id"], json!(a_job), "{view_a}");
    assert_eq!(
        view_a["result"]["error"], "first attempt rejected",
        "{view_a}"
    );
    assert!(view_a["child_node_ids"].is_null(), "{view_a}");
    let view_b = query_status(
        &service,
        &ada,
        sub_args("submit_refinement", "m1", 5, "sub-B"),
    )
    .await;
    assert_eq!(view_b["status"], "succeeded", "{view_b}");
    assert_eq!(view_b["job_id"], json!(b_job), "{view_b}");
    assert_eq!(
        sorted_strings(&view_b["child_node_ids"]),
        str_vec(&["b_child_1", "b_child_2"])
    );

    // Reusing sub-B's submission_id with a different request digest conflicts and does not
    // overwrite the original committed receipt or its query result.
    let mut conflict_req = b_req.clone();
    conflict_req.request_digest = Some("5".repeat(64));
    conflict_req.now = NOW + 40.0;
    let conflict = repo.commit_decomposition(&conflict_req).await;
    assert!(
        matches!(conflict, Err(DataError::Conflict(_))),
        "{conflict:?}"
    );
    let view_b_after = query_status(
        &service,
        &ada,
        sub_args("submit_refinement", "m1", 5, "sub-B"),
    )
    .await;
    assert_eq!(
        view_b_after, view_b,
        "conflicting replay must not mutate queried result"
    );

    // Case C: same submission_id string under an earlier lease_epoch vs a later lease_epoch.
    let old_epoch_job = reserve_job(
        &repo,
        42,
        "submit_refinement",
        "t",
        "k",
        "Ada",
        "Ada",
        3,
        "reused-sub",
        None,
    )
    .await;
    repo.complete_external_job(
        &old_epoch_job, "{}",
        &json!({"ok": false, "execution_class": "TRANSPORT", "retryable": true, "error": "epoch 3 timeout"}).to_string(),
        false,
        NOW + 15.0,
    )
    .await
    .unwrap()
    .expect("epoch 3 job failed");
    let epoch3_before = query_status(
        &service,
        &ada,
        sub_args("submit_refinement", "k", 3, "reused-sub"),
    )
    .await;
    assert_eq!(epoch3_before["status"], "failed");
    assert_eq!(epoch3_before["job_id"], json!(old_epoch_job));

    // Simulate lease release + re-claim advancing lease_epoch from 3 to 4 on node k.
    sqlx::query(
        "UPDATE nodes SET lease_epoch = 4, status = 'LEASED', claimed_by = 'Ada', \
         lease_expires_at = $1 WHERE node_id = 'k'",
    )
    .bind(EXPIRY)
    .execute(pool.pool())
    .await
    .unwrap();
    let new_epoch_job = reserve_job(
        &repo,
        43,
        "submit_refinement",
        "t",
        "k",
        "Ada",
        "Ada",
        4,
        "reused-sub",
        None,
    )
    .await;
    let new_req = decomp_req(
        "submit_refinement",
        "k",
        "Ada",
        "Ada",
        4,
        "reused-sub",
        &["e4_child_x", "e4_child_y"],
        &[],
        &"6".repeat(64),
    );
    repo.commit_decomposition_and_complete_job(&new_req, &new_epoch_job, "{}", None, NOW + 50.0)
        .await
        .expect("epoch 4 decomposition commits");

    let epoch4_view = query_status(
        &service,
        &ada,
        sub_args("submit_refinement", "k", 4, "reused-sub"),
    )
    .await;
    assert_eq!(epoch4_view["status"], "succeeded", "{epoch4_view}");
    assert_eq!(epoch4_view["job_id"], json!(new_epoch_job));
    assert_eq!(
        sorted_strings(&epoch4_view["child_node_ids"]),
        str_vec(&["e4_child_x", "e4_child_y"])
    );

    // Querying original epoch 3 is unaffected by epoch 4 job or current node state.
    let epoch3_after = query_status(
        &service,
        &ada,
        sub_args("submit_refinement", "k", 3, "reused-sub"),
    )
    .await;
    assert_eq!(
        epoch3_after, epoch3_before,
        "epoch 4 submission must not overwrite epoch 3 result"
    );

    pool.close().await;
    cleanup.finish().await;
}

#[tokio::test]
async fn receipt_priority_and_receipt_only_and_same_sub_id_across_nodes() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    insert_task(&pool, "t").await;
    insert_leased(&pool, "t", "p_node", "Ada", "Ada", 3).await;
    insert_leased(&pool, "t", "mock_parent", "Ada", "Ada", 2).await;
    insert_leased(&pool, "t", "leaf_node", "Ada", "Ada", 4).await;
    insert_leased(&pool, "t", "node_x", "Ada", "Ada", 3).await;
    insert_leased(&pool, "t", "node_y", "Ada", "Ada", 3).await;
    insert_open(&pool, "t", "sh").await;
    let repo = PgRepositories::new(pool.clone());
    let runtime = Arc::new(RecordingRuntime::new());
    let service = service(&pool, &runtime);
    let ada = prover_session("Ada");

    // 1. Receipt exists while external job row is STILL pending (reserved, never attached).
    let pri_job = reserve_job(
        &repo,
        50,
        "submit_refinement",
        "t",
        "p_node",
        "Ada",
        "Ada",
        3,
        "sub-prio",
        None,
    )
    .await;
    let pri_req = decomp_req(
        "submit_refinement",
        "p_node",
        "Ada",
        "Ada",
        3,
        "sub-prio",
        &["prio_c1", "prio_c2"],
        &["sh"],
        &"7".repeat(64),
    );
    let pri_outcome = repo
        .commit_decomposition(&pri_req)
        .await
        .expect("direct commit writes receipt");
    assert_eq!(pri_outcome.status, "DECOMPOSED");
    let still_pending: bool =
        sqlx::query_scalar("SELECT pending FROM external_verification_jobs WHERE job_id = $1")
            .bind(&pri_job)
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert!(
        still_pending,
        "seed leaves job row pending while receipt is committed"
    );

    let pri_view = query_status(
        &service,
        &ada,
        sub_args("submit_refinement", "p_node", 3, "sub-prio"),
    )
    .await;
    assert_eq!(pri_view["status"], "succeeded", "{pri_view}");
    assert_eq!(pri_view["pending"], false, "{pri_view}");
    assert_eq!(
        pri_view["job_id"],
        json!(pri_job),
        "job_id returned when a job row exists"
    );
    assert_eq!(
        sorted_strings(&pri_view["child_node_ids"]),
        str_vec(&["prio_c1", "prio_c2"])
    );
    assert_eq!(pri_view["result"]["status"], "DECOMPOSED", "{pri_view}");
    assert_eq!(pri_view["result"]["node_id"], "p_node", "{pri_view}");
    assert_eq!(pri_view["result"]["lease_epoch"], 3, "{pri_view}");
    assert_eq!(
        pri_view["result"]["children"].as_array().map(Vec::len),
        Some(2),
        "{pri_view}"
    );
    assert_eq!(
        pri_view["result"]["shared_child_ids"],
        json!(["sh"]),
        "{pri_view}"
    );
    assert!(pri_view["result"].get("ok").is_none(), "{pri_view}");

    // Even if the still-pending job row later settles with a stale failure result,
    // top-level status/child_node_ids AND result all still come from the receipt.
    repo.complete_external_job(
        &pri_job, "{}",
        &json!({"ok": false, "execution_class": "PROOF_REJECTED", "retryable": false, "error": "stale failure after commit"}).to_string(),
        false,
        NOW + 30.0,
    )
    .await
    .unwrap()
    .expect("stale failure completes still-pending job row");
    let pri_after_stale = query_status(
        &service,
        &ada,
        sub_args("submit_refinement", "p_node", 3, "sub-prio"),
    )
    .await;
    assert_eq!(pri_after_stale["status"], "succeeded", "{pri_after_stale}");
    assert_eq!(
        pri_after_stale["job_id"],
        json!(pri_job),
        "{pri_after_stale}"
    );
    assert_eq!(
        pri_after_stale["child_node_ids"], pri_view["child_node_ids"],
        "{pri_after_stale}"
    );
    assert_eq!(
        pri_after_stale["result"], pri_view["result"],
        "stale failed job result_json must never leak into result when a receipt exists: {pri_after_stale}"
    );

    // 2. Receipt-only (mock/direct commit without any external_verification_jobs row).
    let mock_req = decomp_req(
        "submit_refinement",
        "mock_parent",
        "Ada",
        "Ada",
        2,
        "sub-mock-only",
        &["m_c1", "m_c2"],
        &[],
        &"8".repeat(64),
    );
    repo.commit_mock_decomposition(&mock_req)
        .await
        .expect("mock commit writes receipt without external job row");
    let mock_view = query_status(
        &service,
        &ada,
        sub_args("submit_refinement", "mock_parent", 2, "sub-mock-only"),
    )
    .await;
    assert_eq!(mock_view["status"], "succeeded", "{mock_view}");
    assert!(
        mock_view["job_id"].is_null(),
        "no job_id when no job row exists: {mock_view}"
    );
    assert_eq!(
        sorted_strings(&mock_view["child_node_ids"]),
        str_vec(&["m_c1", "m_c2"])
    );
    assert_eq!(mock_view["result"]["status"], "DECOMPOSED", "{mock_view}");
    assert_eq!(mock_view["result"]["node_id"], "mock_parent", "{mock_view}");
    assert_eq!(mock_view["result"]["lease_epoch"], 2, "{mock_view}");
    assert_eq!(mock_view["result"]["replayed"], false, "{mock_view}");
    assert_eq!(
        mock_view["result"]["children"].as_array().map(Vec::len),
        Some(2),
        "{mock_view}"
    );
    assert!(mock_view["result"].get("ok").is_none(), "{mock_view}");
    // receipt-only and receipt+job return the identical receipt JSON schema.
    let mut receipt_plus_job_keys: Vec<_> = pri_view["result"]
        .as_object()
        .expect("receipt+job result object")
        .keys()
        .cloned()
        .collect();
    let mut receipt_only_keys: Vec<_> = mock_view["result"]
        .as_object()
        .expect("receipt-only result object")
        .keys()
        .cloned()
        .collect();
    receipt_plus_job_keys.sort();
    receipt_only_keys.sort();
    assert_eq!(receipt_plus_job_keys, receipt_only_keys);

    // 3. Leaf submit_proof receipt-only success -> child_node_ids = [].
    repo.commit_verified_proof(&CommitVerifiedProofRequest {
        node_id: "leaf_node".into(),
        agent_id: "Ada".into(),
        member_key: "Ada".into(),
        lease_epoch: 4,
        expected_version: 1,
        proof_body: "by trivial".into(),
        helpers: String::new(),
        imports: Vec::new(),
        input_tokens: 0,
        output_tokens: 0,
        total_tokens: 0,
        submission_id: Some("sub-leaf-ok".into()),
        request_digest: Some("9".repeat(64)),
        now: NOW + 10.0,
    })
    .await
    .expect("leaf proof commit writes receipt");
    let leaf_view = query_status(
        &service,
        &ada,
        sub_args("submit_proof", "leaf_node", 4, "sub-leaf-ok"),
    )
    .await;
    assert_eq!(leaf_view["status"], "succeeded", "{leaf_view}");
    assert!(leaf_view["job_id"].is_null(), "{leaf_view}");
    assert_eq!(leaf_view["child_node_ids"], json!([]), "{leaf_view}");
    assert_eq!(leaf_view["result"]["status"], "VERIFIED", "{leaf_view}");
    assert_eq!(leaf_view["result"]["node_id"], "leaf_node", "{leaf_view}");
    assert_eq!(leaf_view["result"]["lease_epoch"], 4, "{leaf_view}");
    assert!(leaf_view["result"].get("ok").is_none(), "{leaf_view}");

    // 4. Same submission_id on two different nodes resolves independently by node_id.
    reserve_job(
        &repo,
        51,
        "submit_refinement",
        "t",
        "node_x",
        "Ada",
        "Ada",
        3,
        "dup-sid",
        None,
    )
    .await;
    let y_job = reserve_job(
        &repo,
        52,
        "submit_refinement",
        "t",
        "node_y",
        "Ada",
        "Ada",
        3,
        "dup-sid",
        None,
    )
    .await;
    repo.complete_external_job(
        &y_job,
        "{}",
        &json!({"ok": false, "execution_class": "PROOF_REJECTED", "error": "node y failed"})
            .to_string(),
        false,
        NOW + 20.0,
    )
    .await
    .unwrap()
    .expect("node_y job failed");
    let x_view = query_status(
        &service,
        &ada,
        sub_args("submit_refinement", "node_x", 3, "dup-sid"),
    )
    .await;
    let y_view = query_status(
        &service,
        &ada,
        sub_args("submit_refinement", "node_y", 3, "dup-sid"),
    )
    .await;
    assert_eq!(x_view["status"], "queued");
    assert_eq!(y_view["status"], "failed");
    assert_ne!(x_view["job_id"], y_view["job_id"]);

    pool.close().await;
    cleanup.finish().await;
}

#[tokio::test]
async fn auto_close_settles_only_the_current_plan_and_keeps_the_original_receipt_key() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    let repo = PgRepositories::new(pool.clone());
    let runtime = Arc::new(RecordingRuntime::new());
    let service = service(&pool, &runtime);
    let op = "submit_refinement";
    for (number, node, closed) in [(81, "first", "easy"), (82, "second", "first")] {
        insert_task(&pool, node).await;
        insert_leased(&pool, node, node, "Ada", "Ada", 3).await;
        let id = reserve_job(&repo, number, op, node, node, "Ada", "Ada", 3, "sub", None).await;
        let job = repo.get_external_job(&id).await.unwrap().unwrap();
        let mut req = decomp_req(
            op,
            node,
            "Ada",
            "Ada",
            3,
            "sub",
            &[],
            &[],
            &job.request_digest,
        );
        req.glue_proof = "by trivial".into();
        let binding = r#"{"request_id":"inline"}"#;
        let payload = json!({"auto_close":[closed],"original":req});
        repo.replace_decomposition_plan(&job, "inline", binding, &payload.to_string(), NOW + 1.)
            .await
            .unwrap()
            .unwrap();
        let stale = repo
            .commit_decomposition_and_complete_job(&req, &id, "{}", None, NOW + 2.)
            .await
            .unwrap();
        assert!(stale.pending);
        // A second reconciler can report an enqueue error after the first
        // has already switched this same job to another formal request.
        let late = repo
            .complete_external_job(
                &id,
                &job.verifier_request_json,
                r#"{"ok":false,"execution_class":"ENV_FAULT"}"#,
                false,
                NOW + 3.,
            )
            .await
            .unwrap()
            .unwrap();
        assert!(late.pending && late.result_json.is_none());
        assert_eq!(late.verifier_request_json, binding);
        let runs: i64 = sqlx::query_scalar("SELECT count(*) FROM verifications WHERE node_id=$1")
            .bind(node)
            .fetch_one(pool.pool())
            .await
            .unwrap();
        assert_eq!(runs, 0);
        let settled = repo
            .commit_decomposition_and_complete_job(&req, &id, binding, None, NOW + 10.)
            .await
            .unwrap();
        assert!(!settled.pending);
        let status = query_status(
            &service,
            &prover_session("Ada"),
            sub_args(op, node, 3, "sub"),
        )
        .await;
        if node == "second" {
            assert_eq!(status["status"], "failed", "{status}");
            let state: String =
                sqlx::query_scalar("SELECT status FROM nodes WHERE node_id='second'")
                    .fetch_one(pool.pool())
                    .await
                    .unwrap();
            assert_eq!(state, "LEASED");
            continue;
        }
        assert_eq!(status["result"]["status"], "VERIFIED", "{status}");
        assert_eq!(status["result"]["children"], json!([]));
        let row: (String,String,i32,String,i64) = sqlx::query_as(
            "SELECT n.verified_body,s.outcome,t.merge_version,v.tier,(SELECT count(*) FROM nodes)
             FROM nodes n JOIN contribution_sessions s USING(node_id,task_id)
             JOIN tasks t USING(task_id) JOIN verifications v USING(node_id) WHERE n.node_id='first'"
        ).fetch_one(pool.pool()).await.unwrap();
        assert_eq!(
            row,
            ("by trivial".into(), "VERIFIED".into(), 1, "L1".into(), 1)
        );
    }
    pool.close().await;
    cleanup.finish().await;
}
