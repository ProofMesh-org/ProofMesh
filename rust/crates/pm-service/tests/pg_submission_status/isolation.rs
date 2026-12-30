#[tokio::test]
async fn cross_member_agent_and_operation_key_isolation() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    insert_task(&pool, "t").await;
    insert_leased(&pool, "t", "ada_node", "Ada", "Ada", 3).await;
    insert_leased(&pool, "t", "bob_node", "Bob", "Bob", 3).await;
    let repo = PgRepositories::new(pool.clone());
    let runtime = Arc::new(RecordingRuntime::new());
    let service = service(&pool, &runtime);
    let ada = prover_session("Ada");
    let bob = prover_session("Bob");

    // Ada's queued job on `ada_node`.
    let ada_job = reserve_job(
        &repo,
        30,
        "submit_refinement",
        "t",
        "ada_node",
        "Ada",
        "Ada",
        3,
        "shared-sub-id",
        None,
    )
    .await;

    // Cross-member lookup by Bob (default agent_id = "Bob") must be not_found, never Ada's job.
    let cross = query_status(
        &service,
        &bob,
        sub_args("submit_refinement", "ada_node", 3, "shared-sub-id"),
    )
    .await;
    assert_eq!(cross["status"], "not_found", "{cross}");
    assert!(cross["job_id"].is_null(), "{cross}");
    assert!(cross["child_node_ids"].is_null(), "{cross}");
    assert!(!cross.to_string().contains(&ada_job), "{cross}");

    // Same submission_id on Bob's own node/job does not collide with Ada's key.
    let bob_job = reserve_job(
        &repo,
        31,
        "submit_refinement",
        "t",
        "bob_node",
        "Bob",
        "Bob",
        3,
        "shared-sub-id",
        None,
    )
    .await;
    repo.complete_external_job(
        &bob_job,
        "{}",
        &json!({"ok": false, "execution_class": "PROOF_REJECTED", "error": "bob failed"})
            .to_string(),
        false,
        NOW + 20.0,
    )
    .await
    .unwrap()
    .expect("bob job failed");
    let bob_view = query_status(
        &service,
        &bob,
        sub_args("submit_refinement", "bob_node", 3, "shared-sub-id"),
    )
    .await;
    assert_eq!(bob_view["status"], "failed");
    assert_eq!(bob_view["job_id"], json!(bob_job));
    let ada_view = query_status(
        &service,
        &ada,
        sub_args("submit_refinement", "ada_node", 3, "shared-sub-id"),
    )
    .await;
    assert_eq!(ada_view["status"], "queued");
    assert_eq!(ada_view["job_id"], json!(ada_job));

    // Spoofing another member's agent_id is rejected with -32003 by resolve_agent_id.
    let mut spoof = sub_args("submit_refinement", "ada_node", 3, "shared-sub-id");
    spoof["agent_id"] = json!("Ada:1");
    let spoof_reply = call_tool(&service, &bob, "get_verification_job", spoof.clone()).await;
    assert_eq!(rpc_error_code(&spoof_reply), -32003, "{spoof_reply}");
    spoof["agent_id"] = json!("Ada");
    let spoof_reply = call_tool(&service, &bob, "get_verification_job", spoof).await;
    assert_eq!(rpc_error_code(&spoof_reply), -32003, "{spoof_reply}");

    // Same member with a different agent_id is part of the receipt key: not matched.
    let mut other_agent = sub_args("submit_refinement", "ada_node", 3, "shared-sub-id");
    other_agent["agent_id"] = json!("Ada:2");
    let miss_agent = query_status(&service, &ada, other_agent).await;
    assert_eq!(miss_agent["status"], "not_found", "{miss_agent}");

    // Explicit non-default agent_id resolves when caller supplies the same agent_id, and only then.
    insert_leased(&pool, "t", "explicit_agent_node", "Ada:7", "Ada", 8).await;
    reserve_job(
        &repo,
        33,
        "submit_refinement",
        "t",
        "explicit_agent_node",
        "Ada:7",
        "Ada",
        8,
        "exp-sub",
        None,
    )
    .await;
    let mut exp_args = sub_args("submit_refinement", "explicit_agent_node", 8, "exp-sub");
    exp_args["agent_id"] = json!("Ada:7");
    let exp_view = query_status(&service, &ada, exp_args).await;
    assert_eq!(exp_view["status"], "queued", "{exp_view}");
    assert_eq!(
        query_status(
            &service,
            &ada,
            sub_args("submit_refinement", "explicit_agent_node", 8, "exp-sub")
        )
        .await["status"],
        "not_found"
    );

    // lease_epoch, operation, and node_id are all part of the exact correlation key.
    assert_eq!(
        query_status(
            &service,
            &ada,
            sub_args("submit_refinement", "ada_node", 4, "shared-sub-id")
        )
        .await["status"],
        "not_found"
    );
    assert_eq!(
        query_status(
            &service,
            &ada,
            sub_args("submit_skeleton", "ada_node", 3, "shared-sub-id")
        )
        .await["status"],
        "not_found"
    );
    assert_eq!(
        query_status(
            &service,
            &ada,
            sub_args("submit_refinement", "bob_node", 3, "shared-sub-id")
        )
        .await["status"],
        "not_found"
    );

    // Instance-session privacy follows existing job_readable semantics.
    insert_leased(&pool, "t", "inst_node", "Ada:slot-1", "Ada", 6).await;
    reserve_job(
        &repo,
        32,
        "submit_refinement",
        "t",
        "inst_node",
        "Ada:slot-1",
        "Ada",
        6,
        "inst-sub",
        Some("inst-hash-1".into()),
    )
    .await;
    let mut inst1 = prover_session("Ada");
    inst1.auth.instance_enabled = Some(true);
    inst1.auth.agent_id = Some("Ada:slot-1".into());
    inst1.instance_session = Some("inst-hash-1".into());
    let own_inst = query_status(
        &service,
        &inst1,
        sub_args("submit_refinement", "inst_node", 6, "inst-sub"),
    )
    .await;
    assert_eq!(own_inst["status"], "queued", "{own_inst}");

    let mut inst2 = inst1.clone();
    inst2.instance_session = Some("inst-hash-2".into());
    let other_inst_reply = call_tool(
        &service,
        &inst2,
        "get_verification_job",
        sub_args("submit_refinement", "inst_node", 6, "inst-sub"),
    )
    .await;
    assert_eq!(
        rpc_error_code(&other_inst_reply),
        -32003,
        "{other_inst_reply}"
    );

    // Instance credential cannot omit/supply a different agent_id.
    let wrong_inst_agent = call_tool(
        &service,
        &inst1,
        "get_verification_job",
        json!({
            "operation": "submit_refinement", "node_id": "inst_node", "lease_epoch": 6,
            "submission_id": "inst-sub", "agent_id": "Ada:1"
        }),
    )
    .await;
    assert_eq!(
        rpc_error_code(&wrong_inst_agent),
        -32003,
        "{wrong_inst_agent}"
    );

    // Verifier-only role cannot access MCP tools at all.
    let verifier_session = McpSession::from_auth(AuthContext {
        primary_role: Some("verifier".into()),
        roles: BTreeSet::from(["verifier".to_string()]),
        ..Default::default()
    });
    let denied = call_tool(
        &service,
        &verifier_session,
        "get_verification_job",
        sub_args("submit_refinement", "ada_node", 3, "shared-sub-id"),
    )
    .await;
    assert_eq!(rpc_error_code(&denied), -32003, "{denied}");

    pool.close().await;
    cleanup.finish().await;
}

#[tokio::test]
async fn cross_member_receipt_isolation_and_key_fields() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    insert_task(&pool, "t").await;
    insert_leased(&pool, "t", "ada_only_n", "Ada", "Ada", 3).await;
    insert_leased(&pool, "t", "ada_both_n", "Ada", "Ada", 3).await;
    let repo = PgRepositories::new(pool.clone());
    let runtime = Arc::new(RecordingRuntime::new());
    let service = service(&pool, &runtime);
    let ada = prover_session("Ada");
    let bob = prover_session("Bob");

    // Ada receipt-only row (commit_mock_decomposition writes only the receipt, no job row).
    repo.commit_mock_decomposition(&decomp_req(
        "submit_refinement",
        "ada_only_n",
        "Ada",
        "Ada",
        3,
        "rcpt-only",
        &["only_c1", "only_c2"],
        &[],
        &"d".repeat(64),
    ))
    .await
    .expect("receipt-only commit succeeds");

    // Ada receipt + job row (succeeded via atomic commit + job completion).
    let both_job = reserve_job(
        &repo,
        34,
        "submit_refinement",
        "t",
        "ada_both_n",
        "Ada",
        "Ada",
        3,
        "rcpt-both",
        None,
    )
    .await;
    repo.commit_decomposition_and_complete_job(
        &decomp_req(
            "submit_refinement",
            "ada_both_n",
            "Ada",
            "Ada",
            3,
            "rcpt-both",
            &["both_c1", "both_c2"],
            &[],
            &"e".repeat(64),
        ),
        &both_job,
        "{}",
        None,
        NOW + 12.0,
    )
    .await
    .expect("receipt+job commit succeeds");

    fn assert_clean_not_found(v: &Value, secrets: &[&str]) {
        assert_eq!(v["status"], "not_found", "{v}");
        assert_eq!(v["pending"], false, "{v}");
        assert!(v["job_id"].is_null(), "{v}");
        assert!(v["child_node_ids"].is_null(), "{v}");
        assert!(v["result"].is_null(), "{v}");
        let raw = v.to_string();
        for secret in secrets {
            assert!(!raw.contains(secret), "leaked {secret:?} in {raw}");
        }
    }

    let secrets: Vec<&str> = vec![
        both_job.as_str(),
        "only_c1",
        "only_c2",
        "both_c1",
        "both_c2",
    ];

    for (node_id, sub_id, other_node, expected_children) in [
        (
            "ada_only_n",
            "rcpt-only",
            "ada_both_n",
            &["only_c1", "only_c2"][..],
        ),
        (
            "ada_both_n",
            "rcpt-both",
            "ada_only_n",
            &["both_c1", "both_c2"][..],
        ),
    ] {
        // Sanity: Ada herself sees the committed receipt(s) via the exact key.
        let own = query_status(
            &service,
            &ada,
            sub_args("submit_refinement", node_id, 3, sub_id),
        )
        .await;
        assert_eq!(own["status"], "succeeded", "{own}");
        assert_eq!(own["pending"], false, "{own}");
        assert_eq!(
            sorted_strings(&own["child_node_ids"]),
            str_vec(expected_children)
        );
        assert_eq!(own["result"]["status"], "DECOMPOSED", "{own}");

        // 1. Bob's default identity gets not_found with zero leakage of job_id/children/result.
        let cross = query_status(
            &service,
            &bob,
            sub_args("submit_refinement", node_id, 3, sub_id),
        )
        .await;
        assert_clean_not_found(&cross, &secrets);

        // 2. Bob explicitly supplying Ada's agent_id is a -32003 JSON-RPC error (not tool isError).
        for spoof_agent in ["Ada", "Ada:1"] {
            let mut spoof_args = sub_args("submit_refinement", node_id, 3, sub_id);
            spoof_args["agent_id"] = json!(spoof_agent);
            let reply = call_tool(&service, &bob, "get_verification_job", spoof_args).await;
            assert_eq!(rpc_error_code(&reply), -32003, "{reply}");
            assert!(reply.get("result").is_none(), "{reply}");
        }

        // 3. Ada querying her receipt with mismatched key fields all gets not_found.
        // Same-member sibling agent_id (`Ada:2`) passes resolve_agent_id but misses the key.
        let mut wrong_agent = sub_args("submit_refinement", node_id, 3, sub_id);
        wrong_agent["agent_id"] = json!("Ada:2");
        assert_clean_not_found(&query_status(&service, &ada, wrong_agent).await, &secrets);

        for wrong_epoch in [2, 4] {
            assert_clean_not_found(
                &query_status(
                    &service,
                    &ada,
                    sub_args("submit_refinement", node_id, wrong_epoch, sub_id),
                )
                .await,
                &secrets,
            );
        }

        for wrong_op in ["submit_skeleton", "submit_proof"] {
            assert_clean_not_found(
                &query_status(&service, &ada, sub_args(wrong_op, node_id, 3, sub_id)).await,
                &secrets,
            );
        }

        // Wrong node_id (a different Ada node that also holds a receipt) misses too.
        assert_clean_not_found(
            &query_status(
                &service,
                &ada,
                sub_args("submit_refinement", other_node, 3, sub_id),
            )
            .await,
            &secrets,
        );
    }

    pool.close().await;
    cleanup.finish().await;
}
