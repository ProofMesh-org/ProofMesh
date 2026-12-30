#[tokio::test]
async fn distinguishes_not_found_queued_running_succeeded_failed() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    insert_task(&pool, "t").await;
    insert_open(&pool, "t", "sh").await;
    for (node, agent) in [
        ("n_q", "Ada"),
        ("n_r", "Ada"),
        ("n_s", "Ada"),
        ("n_f", "Ada"),
        ("n_missing", "Ada"),
        ("n_abort", "Ada"),
    ] {
        insert_leased(&pool, "t", node, agent, "Ada", 3).await;
    }
    let repo = PgRepositories::new(pool.clone());
    let runtime = Arc::new(RecordingRuntime::new());
    let service = service(&pool, &runtime);
    let session = prover_session("Ada");

    // 1. queued: reserved row whose verifier_request_id is still local `pending-` placeholder.
    let q_job = reserve_job(
        &repo,
        1,
        "submit_refinement",
        "t",
        "n_q",
        "Ada",
        "Ada",
        3,
        "sub-q",
        None,
    )
    .await;
    let q = query_status(
        &service,
        &session,
        sub_args("submit_refinement", "n_q", 3, "sub-q"),
    )
    .await;
    assert_eq!(q["status"], "queued", "{q}");
    assert_eq!(q["pending"], true, "{q}");
    assert_eq!(q["job_id"], json!(q_job), "{q}");
    assert_eq!(q["operation"], "submit_refinement");
    assert_eq!(q["lease_epoch"], 3);
    assert_eq!(q["submission_id"], "sub-q");
    assert!(q["child_node_ids"].is_null(), "{q}");
    assert!(q["result"].is_null(), "{q}");

    // 2. running: external request ID attached, still pending.
    let r_job = reserve_job(
        &repo,
        2,
        "submit_refinement",
        "t",
        "n_r",
        "Ada",
        "Ada",
        3,
        "sub-r",
        None,
    )
    .await;
    repo.attach_external_job_request(&r_job, "pmjob-0000000000000002", "{}", NOW + 1.0)
        .await
        .unwrap()
        .expect("attached running job");
    let r = query_status(
        &service,
        &session,
        sub_args("submit_refinement", "n_r", 3, "sub-r"),
    )
    .await;
    assert_eq!(r["status"], "running", "{r}");
    assert_eq!(r["pending"], true, "{r}");
    assert_eq!(r["job_id"], json!(r_job), "{r}");
    assert!(r["child_node_ids"].is_null(), "{r}");

    // 3. succeeded: real atomic external decomposition commit (writes receipt + nodes).
    let s_job = reserve_job(
        &repo,
        3,
        "submit_refinement",
        "t",
        "n_s",
        "Ada",
        "Ada",
        3,
        "sub-s",
        None,
    )
    .await;
    repo.attach_external_job_request(&s_job, "pmjob-0000000000000003", "{}", NOW + 1.0)
        .await
        .unwrap()
        .expect("attached success job");
    let s_req = decomp_req(
        "submit_refinement",
        "n_s",
        "Ada",
        "Ada",
        3,
        "sub-s",
        &["s_child_2", "s_child_1"],
        &["sh"],
        &format!("{:064x}", 3),
    );
    repo.commit_decomposition_and_complete_job(&s_req, &s_job, "{}", None, NOW + 12.0)
        .await
        .expect("atomic decomposition success commit");
    let s = query_status(
        &service,
        &session,
        sub_args("submit_refinement", "n_s", 3, "sub-s"),
    )
    .await;
    assert_eq!(s["status"], "succeeded", "{s}");
    assert_eq!(s["pending"], false, "{s}");
    assert_eq!(s["job_id"], json!(s_job), "{s}");
    assert_eq!(
        sorted_strings(&s["child_node_ids"]),
        str_vec(&["s_child_1", "s_child_2"]),
        "must return only newly created children, not shared child 'sh': {s}"
    );
    // With a committed receipt, `result` is the receipt JSON itself (not the job
    // wrapper with `ok`/`decomposition`).
    assert_eq!(s["result"]["status"], "DECOMPOSED", "{s}");
    assert_eq!(s["result"]["node_id"], "n_s", "{s}");
    assert_eq!(s["result"]["lease_epoch"], 3, "{s}");
    assert_eq!(
        s["result"]["children"].as_array().map(Vec::len),
        Some(2),
        "{s}"
    );
    assert!(s["result"].get("ok").is_none(), "{s}");
    assert!(s["result"].get("decomposition").is_none(), "{s}");

    // 4. failed: settled job with non-passing result_json.
    let f_job = reserve_job(
        &repo,
        4,
        "submit_refinement",
        "t",
        "n_f",
        "Ada",
        "Ada",
        3,
        "sub-f",
        None,
    )
    .await;
    repo.attach_external_job_request(&f_job, "pmjob-0000000000000004", "{}", NOW + 1.0)
        .await
        .unwrap()
        .expect("attached failure job");
    let fail_json = json!({
        "ok": false,
        "verified": false,
        "execution_class": "PROOF_REJECTED",
        "retryable": false,
        "error": "glue verification failed",
        "diagnostic": "type mismatch in glue",
        "errors": ["type mismatch in glue"]
    })
    .to_string();
    repo.complete_external_job(&f_job, "{}", &fail_json, false, NOW + 20.0)
        .await
        .unwrap()
        .expect("failed job settled");
    let f = query_status(
        &service,
        &session,
        sub_args("submit_refinement", "n_f", 3, "sub-f"),
    )
    .await;
    assert_eq!(f["status"], "failed", "{f}");
    assert_eq!(f["pending"], false, "{f}");
    assert_eq!(f["job_id"], json!(f_job), "{f}");
    assert!(f["child_node_ids"].is_null(), "{f}");
    assert_eq!(f["result"]["ok"], false, "{f}");
    assert_eq!(f["result"]["execution_class"], "PROOF_REJECTED", "{f}");
    assert_eq!(f["result"]["diagnostic"], "type mismatch in glue", "{f}");

    // 5a. not_found: node leased by Ada, but this submission_id was never enqueued.
    let nf = query_status(
        &service,
        &session,
        sub_args("submit_refinement", "n_missing", 3, "sub-never"),
    )
    .await;
    assert_eq!(nf["status"], "not_found", "{nf}");
    assert_eq!(nf["pending"], false, "{nf}");
    assert!(nf["job_id"].is_null(), "{nf}");
    assert!(nf["child_node_ids"].is_null(), "{nf}");
    assert!(nf["result"].is_null(), "{nf}");

    // 5b. not_found: reserved job aborted before external verifier accepted it (row deleted).
    let aborted_job = reserve_job(
        &repo,
        9,
        "submit_refinement",
        "t",
        "n_abort",
        "Ada",
        "Ada",
        3,
        "sub-abort",
        None,
    )
    .await;
    repo.abort_reserved_external_job(&aborted_job, "n_abort", 3)
        .await
        .expect("abort fresh reservation");
    let ab = query_status(
        &service,
        &session,
        sub_args("submit_refinement", "n_abort", 3, "sub-abort"),
    )
    .await;
    assert_eq!(ab["status"], "not_found", "{ab}");
    assert!(ab["job_id"].is_null(), "{ab}");

    pool.close().await;
    cleanup.finish().await;
}

#[tokio::test]
async fn max_verify_attempts_only_limits_drafts_and_keeps_idempotent_retries() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    insert_task(&pool, "t_budget").await;
    insert_leased(&pool, "t_budget", "n_budget", "Ada:1", "Ada", 1).await;
    sqlx::query("UPDATE nodes SET max_verify_attempts=1 WHERE node_id='n_budget'")
        .execute(pool.pool())
        .await
        .unwrap();
    let repo = PgRepositories::new(pool.clone());
    let make_request =
        |job_num: u32, operation: &str, submission_id: &str| CreateExternalVerificationJobRequest {
            job_id: job_id(job_num),
            operation: operation.into(),
            node_id: "n_budget".into(),
            task_id: "t_budget".into(),
            node_version: 1,
            lease_epoch: 1,
            agent_id: "Ada:1".into(),
            member_id: "Ada".into(),
            authenticated_member: Some("Ada".into()),
            instance_session: None,
            submission_id: submission_id.into(),
            explicit_submission: true,
            request_digest: format!("{job_num:064x}"),
            payload_json: "{}".into(),
            verifier_target: "trusted".into(),
            verifier_request_id: format!("pending-{job_num:016x}"),
            verifier_request_json: "{}".into(),
            lease_ttl_seconds: 1500.0,
            now: NOW,
            ..Default::default()
        };

    let draft = make_request(901, "verify_draft", "draft-1");
    assert!(repo.reserve_external_job(&draft).await.unwrap().inserted);
    assert!(!repo.reserve_external_job(&draft).await.unwrap().inserted);
    assert!(
        repo.reserve_external_job(&make_request(902, "submit_proof", "final-1"))
            .await
            .unwrap()
            .inserted
    );
    repo.abort_reserved_external_job(&job_id(902), "n_budget", 1)
        .await
        .unwrap();
    let used: i32 =
        sqlx::query_scalar("SELECT verify_attempts_used FROM nodes WHERE node_id='n_budget'")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(used, 1);
    assert!(matches!(
        repo.reserve_external_job(&make_request(903, "verify_draft", "draft-2"))
            .await,
        Err(DataError::Conflict(_))
    ));

    repo.abort_reserved_external_job(&draft.job_id, "n_budget", 1)
        .await
        .unwrap();
    let retry = make_request(904, "verify_draft", "draft-3");
    let other = make_request(905, "verify_draft", "draft-4");
    let (first, second) = tokio::join!(
        repo.reserve_external_job(&retry),
        repo.reserve_external_job(&other)
    );
    let (accepted, rejected) = if first.is_ok() {
        (first, second)
    } else {
        (second, first)
    };
    assert!(accepted.unwrap().inserted);
    assert!(
        matches!(rejected, Err(DataError::Conflict(message)) if message.contains("max_verify_attempts"))
    );

    pool.close().await;
    cleanup.finish().await;
}
