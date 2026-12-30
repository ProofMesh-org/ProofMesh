#[tokio::test]
async fn query_is_strictly_read_only_and_never_polls_or_writes() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    insert_task(&pool, "t").await;
    for node in ["ro_q", "ro_r", "ro_s", "ro_f"] {
        insert_leased(&pool, "t", node, "Ada", "Ada", 3).await;
    }
    insert_open(&pool, "t", "sh").await;
    let repo = PgRepositories::new(pool.clone());

    let q_job = reserve_job(
        &repo,
        60,
        "submit_refinement",
        "t",
        "ro_q",
        "Ada",
        "Ada",
        3,
        "ro-sub-q",
        None,
    )
    .await;
    let r_job = reserve_job(
        &repo,
        61,
        "submit_refinement",
        "t",
        "ro_r",
        "Ada",
        "Ada",
        3,
        "ro-sub-r",
        None,
    )
    .await;
    repo.attach_external_job_request(&r_job, "pmjob-0000000000000061", "{}", NOW + 1.0)
        .await
        .unwrap()
        .expect("attach ro_r");
    let s_job = reserve_job(
        &repo,
        62,
        "submit_refinement",
        "t",
        "ro_s",
        "Ada",
        "Ada",
        3,
        "ro-sub-s",
        None,
    )
    .await;
    let s_req = decomp_req(
        "submit_refinement",
        "ro_s",
        "Ada",
        "Ada",
        3,
        "ro-sub-s",
        &["ro_c1", "ro_c2"],
        &["sh"],
        &"a".repeat(64),
    );
    repo.commit_decomposition_and_complete_job(&s_req, &s_job, "{}", None, NOW + 12.0)
        .await
        .expect("ro_s commits");
    let f_job = reserve_job(
        &repo,
        63,
        "submit_refinement",
        "t",
        "ro_f",
        "Ada",
        "Ada",
        3,
        "ro-sub-f",
        None,
    )
    .await;
    repo.complete_external_job(
        &f_job, "{}",
        &json!({"ok": false, "execution_class": "ENV_FAULT", "retryable": true, "error": "env fault"}).to_string(),
        false,
        NOW + 20.0,
    )
    .await
    .unwrap()
    .expect("ro_f fails");

    let before = DbSnapshot::capture(&pool).await;
    let runtime = Arc::new(RecordingRuntime::new());
    let service = service(&pool, &runtime);
    let ada = prover_session("Ada");

    // Contrast: legacy job_id mode on a pending job DOES trigger poll_mcp_job.
    let legacy = call_tool(
        &service,
        &ada,
        "get_verification_job",
        json!({"job_id": q_job}),
    )
    .await;
    let legacy_payload = ok_payload(&legacy);
    assert_eq!(legacy_payload["status"], "QUEUED", "{legacy_payload}");
    assert_eq!(legacy_payload["pending"], true, "{legacy_payload}");
    assert_eq!(
        runtime.poll_count(),
        1,
        "legacy job_id read polls external verifier runtime"
    );
    let polls_after_legacy = runtime.poll_count();

    // Now run submission_id queries for all states, repeated, with and without explicit agent_id.
    for _round in 0..3 {
        for (node, sub, expected) in [
            ("ro_q", "ro-sub-q", "queued"),
            ("ro_r", "ro-sub-r", "running"),
            ("ro_s", "ro-sub-s", "succeeded"),
            ("ro_f", "ro-sub-f", "failed"),
            ("ro_q", "never-submitted", "not_found"),
        ] {
            let mut args = sub_args("submit_refinement", node, 3, sub);
            let p = query_status(&service, &ada, args.clone()).await;
            assert_eq!(p["status"], expected, "{p}");
            if _round % 2 == 1 {
                args["agent_id"] = json!("Ada");
                let p2 = query_status(&service, &ada, args).await;
                assert_eq!(
                    p2, p,
                    "optional agent_id equal to resolved default must not alter result"
                );
            }
        }
        // Even an invalid mixed job_id + submission_id call does not poll.
        let mixed = call_tool(
            &service,
            &ada,
            "get_verification_job",
            json!({"job_id": q_job, "submission_id": "ro-sub-q", "operation": "submit_refinement", "node_id": "ro_q", "lease_epoch": 3}),
        )
        .await;
        assert!(
            tool_error_text(&mixed).contains("job_id or submission_id"),
            "{mixed}"
        );
    }

    assert_eq!(
        runtime.poll_count(),
        polls_after_legacy,
        "submission_id queries must never call poll_mcp_job"
    );
    assert_eq!(
        runtime.dispatch_count(),
        0,
        "submission_id queries must never dispatch verification"
    );

    let after = DbSnapshot::capture(&pool).await;
    assert_eq!(before, after, "read-only queries must leave nodes, leases, jobs (incl. updated_at), receipts, contribution_sessions and verifications identical");

    pool.close().await;
    cleanup.finish().await;
}

#[tokio::test]
async fn validation_legacy_job_id_compatibility_and_tools_list_gate() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    insert_task(&pool, "t").await;
    insert_leased(&pool, "t", "val_node", "Ada", "Ada", 3).await;
    let repo = PgRepositories::new(pool.clone());
    let q_job = reserve_job(
        &repo,
        70,
        "submit_refinement",
        "t",
        "val_node",
        "Ada",
        "Ada",
        3,
        "val-sub",
        None,
    )
    .await;

    let runtime = Arc::new(RecordingRuntime::new());
    let service = service(&pool, &runtime);
    let ada = prover_session("Ada");
    let bob = prover_session("Bob");

    // Legacy job_id mode unchanged (including -32003 for cross-member job_id read and QUEUED/DONE status).
    let legacy = ok_payload(
        &call_tool(
            &service,
            &ada,
            "get_verification_job",
            json!({"job_id": q_job}),
        )
        .await,
    );
    assert_eq!(legacy["status"], "QUEUED", "{legacy}");
    assert_eq!(legacy["pending"], true, "{legacy}");
    assert_eq!(legacy["job_id"], json!(q_job));
    assert_eq!(legacy["submission_id"], "val-sub");
    let bob_legacy = call_tool(
        &service,
        &bob,
        "get_verification_job",
        json!({"job_id": q_job}),
    )
    .await;
    assert_eq!(rpc_error_code(&bob_legacy), -32003, "{bob_legacy}");

    // Missing both job_id and submission_id falls back to legacy job_id-required error.
    let missing = call_tool(&service, &ada, "get_verification_job", json!({})).await;
    assert!(tool_error_text(&missing).contains("job_id"), "{missing}");
    let null_sub = call_tool(
        &service,
        &ada,
        "get_verification_job",
        json!({"submission_id": null}),
    )
    .await;
    assert!(tool_error_text(&null_sub).contains("job_id"), "{null_sub}");

    // Invalid submission_id lookup arguments are rejected with tool errors and zero polls.
    let base = sub_args("submit_refinement", "val_node", 3, "val-sub");
    let mut invalid_cases = Vec::new();
    let mut c1 = base.clone();
    c1.as_object_mut().unwrap().remove("operation");
    invalid_cases.push(c1);
    let mut c2 = base.clone();
    c2["operation"] = json!("delete_everything");
    invalid_cases.push(c2);
    let mut c2b = base.clone();
    c2b["operation"] = json!("decompose_node");
    invalid_cases.push(c2b);
    let mut c3 = base.clone();
    c3.as_object_mut().unwrap().remove("node_id");
    invalid_cases.push(c3);
    for bad_epoch in [json!(0), json!(-2), json!("3"), Value::Null] {
        let mut c = base.clone();
        c["lease_epoch"] = bad_epoch;
        invalid_cases.push(c);
    }
    let mut c4 = base.clone();
    c4["lease_epoch"] = Value::Null;
    invalid_cases.push(c4);
    let mut c5 = base.clone();
    c5["submission_id"] = json!("bad submission id with spaces");
    invalid_cases.push(c5);
    let mut c6 = base.clone();
    c6["submission_id"] = json!(12345);
    invalid_cases.push(c6);
    for (bad, expected_keyword) in invalid_cases.into_iter().map(|bad| {
        let keyword = if bad.get("operation") != Some(&json!("submit_refinement")) {
            "operation"
        } else if bad.get("node_id").is_none() {
            "node_id"
        } else if bad.get("lease_epoch") != Some(&json!(3)) {
            "lease_epoch"
        } else {
            "submission_id"
        };
        (bad, keyword)
    }) {
        let reply = call_tool(&service, &ada, "get_verification_job", bad.clone()).await;
        // Exact `isError == true` and non-RPC-error contract via tool_error_text, plus parameter keyword.
        assert_eq!(reply["result"]["isError"], json!(true), "{bad}: {reply}");
        let msg = tool_error_text(&reply);
        assert!(
            msg.contains(expected_keyword) && msg != "internal_error",
            "expected error for {expected_keyword} (got {msg:?}) for {bad}"
        );
    }
    assert_eq!(
        runtime.poll_count(),
        1,
        "only the single legacy job_id read above polled"
    );

    // tools/list still exposes 13 canonical tools to Prover and includes get_verification_job schema.
    let list_reply = call_rpc(&service, &ada, "tools/list", json!({})).await;
    let tools = list_reply["result"]["tools"]
        .as_array()
        .expect("tools array");
    assert_eq!(tools.len(), 13, "{list_reply}");
    let get_job_tool = tools
        .iter()
        .find(|t| t["name"] == "get_verification_job")
        .expect("get_verification_job listed");
    assert!(get_job_tool["description"]
        .as_str()
        .unwrap_or("")
        .contains("submission_id"));

    pool.close().await;
    cleanup.finish().await;
}
