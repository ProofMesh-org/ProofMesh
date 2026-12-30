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
