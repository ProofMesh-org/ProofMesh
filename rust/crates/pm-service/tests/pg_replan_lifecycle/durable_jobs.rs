#[tokio::test]
async fn missing_dispatch_is_recovered_once_across_hosts_after_the_grace_period() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    let api = seed(&pool).await;
    let (original, _) = host(&pool, &api);
    let planner = session("planner", "Planner");
    let args = json!({
        "action": "execute", "node_id": "root", "keep_children": ["kept"],
        "child_specs": [{"node_id": "replacement", "statement": "True"}],
        "glue_proof": "by trivial"
    });
    let first =
        decode_tool_json(&call_tool(&original, &planner, "replan_node", args.clone(), 100.0).await);
    assert_eq!(first["pending"], true);
    drop(original);
    // Recreate the durable state left by a crash after reservation but before POST.
    sqlx::query("UPDATE external_verification_jobs SET verifier_request_id='pending-restart'")
        .execute(pool.pool())
        .await
        .unwrap();
    let request = api.requests.lock().unwrap().pop().unwrap();
    let (a, _) = host(&pool, &api);
    let (b, _) = host(&pool, &api);
    let early = call_tool(&a, &planner, "replan_node", args.clone(), 110.0).await;
    assert_eq!(decode_tool_json(&early), first);
    assert_eq!(api.enqueue_count(), 1);
    let (a, b) = tokio::join!(
        call_tool(&a, &planner, "replan_node", args.clone(), 140.0),
        call_tool(&b, &planner, "replan_node", args, 140.0),
    );
    assert_eq!(decode_tool_json(&a), first);
    assert_eq!(decode_tool_json(&b), first);
    assert_eq!(api.enqueue_count(), 2);
    assert_eq!(api.requests.lock().unwrap().as_slice(), &[request]);
    let recovered: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM external_verification_jobs WHERE replan_resend_at IS NOT NULL
         AND verifier_request_id=$1 AND pending",
    )
    .bind(first["request_id"].as_str().unwrap())
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(recovered, 1);
    pool.close().await;
    cleanup.finish().await;
}

#[tokio::test]
async fn sweeper_expires_orphaned_replans_but_respects_resends_and_acknowledgements() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    let api = seed(&pool).await;
    let (service, bridge) = host(&pool, &api);
    let repo = PgRepositories::new(pool.clone());
    let planner = session("planner", "Planner");
    let args = json!({
        "action": "execute", "node_id": "root", "keep_children": ["kept"],
        "child_specs": [{"node_id": "replacement", "statement": "True"}],
        "glue_proof": "by trivial"
    });
    let mut reservations = Vec::new();
    for _ in 0..2 {
        let first = decode_tool_json(
            &call_tool(&service, &planner, "replan_node", args.clone(), 100.0).await,
        );
        let id = first["job_id"].as_str().unwrap();
        sqlx::query("UPDATE external_verification_jobs SET verifier_request_id = 'pending-' || job_id WHERE job_id=$1")
            .bind(id).execute(pool.pool()).await.unwrap();
        sqlx::query("UPDATE nodes SET version=version+1 WHERE node_id='root'")
            .execute(pool.pool())
            .await
            .unwrap();
        let job = repo.get_external_job(id).await.unwrap().unwrap();
        reservations.push(job);
    }
    api.requests.lock().unwrap().clear();
    let resent = &reservations[0];
    let orphan = &reservations[1];
    assert_eq!(bridge.reconcile_pending_mcp_jobs(140.0).await, 0);
    assert!(repo
        .claim_replan_resend(resent, 155.0, 125.0)
        .await
        .unwrap());
    assert_eq!(bridge.reconcile_pending_mcp_jobs(165.0).await, 1);
    assert!(
        repo.get_external_job(&resent.job_id)
            .await
            .unwrap()
            .unwrap()
            .pending
    );
    let expired = repo
        .get_external_job(&orphan.job_id)
        .await
        .unwrap()
        .unwrap();
    assert!(expired.is_retryable_failure());
    assert_eq!(expired.status, "DONE");
    assert!(!repo
        .claim_replan_resend(&expired, 200.0, 170.0)
        .await
        .unwrap());

    // A positive probe can attach the request while another host holds a stale 404.
    let request: VerifierRequestEnvelope =
        serde_json::from_str(&resent.verifier_request_json).unwrap();
    repo.attach_external_job_request(
        &resent.job_id,
        &request.request_id,
        &resent.verifier_request_json,
        166.0,
    )
    .await
    .unwrap()
    .unwrap();
    let current = repo
        .expire_missing_replan_job(resent, 180.0, "{}", 210.0)
        .await
        .unwrap()
        .unwrap();
    assert!(current.pending);
    assert_eq!(current.verifier_request_id, request.request_id);
    let runs: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM verifications WHERE tier='GLUE' AND execution_class='ENV_FAULT'
         AND counts_toward_job_outcome=0",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(runs, 1);
    assert_eq!(api.enqueue_count(), 2);
    pool.close().await;
    cleanup.finish().await;
}

#[tokio::test]
async fn replan_execute_rechecks_ownership_target_and_child_context_before_commit() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    let api = seed(&pool).await;
    let (service, _) = host(&pool, &api);
    let planner = session("planner", "Planner");
    let args = json!({
        "action": "execute", "node_id": "root", "keep_children": ["kept"],
        "child_specs": [{"node_id": "replacement", "statement": "True"}],
        "glue_proof": "by trivial"
    });
    let first =
        decode_tool_json(&call_tool(&service, &planner, "replan_node", args.clone(), 100.0).await);
    assert_eq!(first["pending"], true);
    assert_eq!(first["target_version"], 1);
    drop(service);
    pass(&api);
    let (service, bridge) = host(&pool, &api);
    assert_eq!(bridge.reconcile_pending_mcp_jobs(130.0).await, 1);
    sqlx::query("UPDATE tasks SET owner_planner='Successor' WHERE task_id='t'")
        .execute(pool.pool())
        .await
        .unwrap();
    let denied = call_tool(&service, &planner, "replan_node", args.clone(), 131.0).await;
    assert_eq!(denied["result"]["isError"], true, "{denied}");
    assert_eq!(api.enqueue_count(), 1);
    let untouched: (i32, String) = sqlx::query_as(
        "SELECT r.version, b.status FROM nodes r, nodes b WHERE r.node_id='root' AND b.node_id='branch'",
    ).fetch_one(pool.pool()).await.unwrap();
    assert_eq!(untouched, (1, "LEASED".into()));

    // A different shared/retained statement must invalidate the prior pass
    // even when the target version itself has not moved.
    sqlx::raw_sql(
        "UPDATE tasks SET owner_planner='Planner' WHERE task_id='t';
         UPDATE nodes SET statement='True ∧ True' WHERE node_id='kept';",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    api.set_status(TrustedJobStatus::Pending {
        state: "queued".into(),
    });
    let second =
        decode_tool_json(&call_tool(&service, &planner, "replan_node", args.clone(), 132.0).await);
    assert_ne!(first["job_id"], second["job_id"]);
    assert_eq!(second["target_version"], 1);
    sqlx::query("UPDATE nodes SET version = version + 1 WHERE node_id='root'")
        .execute(pool.pool())
        .await
        .unwrap();
    let third =
        decode_tool_json(&call_tool(&service, &planner, "replan_node", args.clone(), 133.0).await);
    assert_ne!(second["job_id"], third["job_id"]);
    assert_eq!(third["target_version"], 2);
    // Force a change between receipt and graph write, after the service's
    // final preflight. Only the transaction's locked comparison can catch it.
    sqlx::raw_sql(
        "CREATE FUNCTION drift_kept() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN UPDATE nodes SET statement='True' WHERE node_id='kept'; RETURN NEW; END; $$;
         CREATE TRIGGER drift_after_verdict AFTER UPDATE ON external_verification_jobs
         FOR EACH ROW WHEN (OLD.pending AND NOT NEW.pending) EXECUTE FUNCTION drift_kept();",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    pass(&api);
    let stale = call_tool(&service, &planner, "replan_node", args.clone(), 134.0).await;
    assert_eq!(stale["result"]["isError"], true, "{stale}");
    assert!(
        stale["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("context changed"),
        "{stale}"
    );
    let version: i32 = sqlx::query_scalar("SELECT version FROM nodes WHERE node_id='root'")
        .fetch_one(pool.pool())
        .await
        .unwrap();
    assert_eq!(version, 2);
    assert_eq!(api.enqueue_count(), 3);
    let applied = call_tool(&service, &planner, "replan_node", args, 135.0).await;
    assert_eq!(applied["result"]["isError"], false, "{applied}");
    assert_eq!(decode_tool_json(&applied)["version"], 3);
    assert_eq!(api.enqueue_count(), 4);
    pool.close().await;
    cleanup.finish().await;
}

#[tokio::test]
async fn replan_faults_reach_job_readers_without_creating_proposals() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    let api = seed(&pool).await;
    let (service, _) = host(&pool, &api);
    let proposer = session("prover", "Contributor");
    for (class, code) in [
        ("resource_limit", "RESOURCE_LIMIT"),
        ("timeout", "TRANSPORT_TIMEOUT"),
        ("environment", "WORKER_ENV_FAULT"),
        ("exhausted", "VERIFIER_EXHAUSTED"),
        ("invalid_input", "INVALID_INPUT"),
    ] {
        api.set_status(TrustedJobStatus::Pending {
            state: "queued".into(),
        });
        let pending = decode_tool_json(
            &call_tool(
                &service,
                &proposer,
                "replan_node",
                json!({
                    "action": "propose", "node_id": "branch",
                    "child_specs": [{"node_id": "piece", "statement": "True"}],
                    "glue_proof": "by exact piece", "rationale": "split a stalled branch"
                }),
                100.0,
            )
            .await,
        );
        assert_eq!(pending["pending"], true, "{pending}");
        api.set_status(if class == "exhausted" {
            TrustedJobStatus::Exhausted
        } else {
            TrustedJobStatus::Completed {
                outcome: "infra_fault".into(),
                trusted: false,
                verified: false,
                failure_class: Some(class.into()),
                receipt_json: json!({"attempt": 1, "detail": "/private/source.lean"}),
            }
        });
        let poll = call_tool(
            &service,
            &proposer,
            "get_verification_job",
            json!({
                "job_id": pending["job_id"]
            }),
            101.0,
        )
        .await;
        let job = decode_tool_json(&poll);
        let result = &job["result"];
        assert_eq!(job["pending"], false);
        assert_eq!(result["error_code"], code);
        assert_eq!(result["request_id"], pending["request_id"]);
        assert_eq!(result["verified"], false);
        assert_eq!(result["trusted"], false);
        assert_eq!(result["compiler_checked"], false);
        assert!(!poll.to_string().contains("/private/"));
    }
    let faults: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM verifications WHERE tier='GLUE' AND guard_ok=0 AND counts_toward_job_outcome=0"
    ).fetch_one(pool.pool()).await.unwrap();
    assert_eq!(faults, 5);
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM replan_proposals")
        .fetch_one(pool.pool())
        .await
        .unwrap();
    assert_eq!(count, 0);
    pool.close().await;
    cleanup.finish().await;
}
