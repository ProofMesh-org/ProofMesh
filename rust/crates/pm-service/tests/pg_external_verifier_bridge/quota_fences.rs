#[tokio::test]
async fn competing_finals_and_ordinary_writes_cannot_replace_the_lock() {
    let Some(r) = rig().await else { return };
    r.task("t").await;
    r.open_node("t", "n").await;
    r.claim("n", "Ada:1", "Ada", T0, 60.).await;
    let s = service(&r, true);
    let ada = prover_session("Ada", "1");
    let one = mcp_submit_args("n", "Ada:1", "by trivial", Some(1), Some("first"));
    let two = mcp_submit_args("n", "Ada:1", "by decide", Some(1), Some("second"));
    let (a, b) = tokio::join!(
        mcp_call_tool(&s, &ada, "submit_proof", one, T0 + 1.),
        mcp_call_tool(&s, &ada, "submit_proof", two, T0 + 1.)
    );
    let (winner, loser) = if a["result"]["isError"] == false {
        (a, b)
    } else {
        (b, a)
    };
    let job = assert_tool_ok_json(&winner);
    assert_tool_error_text(&loser);
    assert_eq!(r.api.enqueue_count(), 1);
    assert_eq!(r.job_count_for_node("n").await, 1);
    assert_tool_error_text(
        &mcp_call_tool(
            &s,
            &ada,
            "save_checkpoint",
            json!({"node_id":"n","release":true}),
            T0 + 2.,
        )
        .await,
    );
    assert_tool_error_text(
        &mcp_call_tool(
            &s,
            &ada,
            "manage_lease",
            json!({"action":"renew","node_id":"n"}),
            T0 + 2.,
        )
        .await,
    );
    let status = assert_tool_ok_json(
        &mcp_call_tool(
            &s,
            &ada,
            "manage_lease",
            json!({"action":"status","node_id":"n"}),
            T0 + 3.,
        )
        .await,
    );
    assert_eq!(status["status"], "VERIFYING");
    assert_eq!(status["verification"]["job_id"], job["job_id"]);
    let list = assert_tool_ok_json(
        &mcp_call_tool(&s, &ada, "manage_lease", json!({"action":"list"}), T0 + 3.).await,
    );
    assert_eq!(list["verifying_jobs"][0]["can_release_after_submit"], true);
    assert_eq!(list["leases"], json!([]));
    r.api.set_completed("passed", true, None);
    assert_eq!(r.bridge.reconcile_pending_mcp_jobs(T0 + 7200.).await, 1);
    let snapshot = ProverInstanceService::new(r.repo.clone(), 4)
        .snapshot("Ada", false, T0 + 7201.)
        .await
        .unwrap();
    assert_eq!(
        (
            snapshot.solving_count,
            snapshot.verifying_count,
            snapshot.remaining_leases
        ),
        (0, 0, 4)
    );
    r.finish().await;
}

#[tokio::test]
async fn delayed_explicit_lookup_cannot_convert_an_expired_slot_to_verifying() {
    let Some(r) = rig().await else { return };
    r.task("t").await;
    for node in ["old", "new"] {
        r.open_node("t", node).await;
    }
    sqlx::query("INSERT INTO prover_instances(member_id,slot,agent_id) VALUES ('Ada',1,'Ada:1')")
        .execute(r.pool.pool())
        .await
        .unwrap();
    let old = r.claim("old", "Ada:1", "Ada", T0, 60.).await;

    // Exhaust the submitting connection pool during the first (replay) lookup.
    // Claims use a separate pool against the same schema, like a second Host.
    let dsn = std::env::var("PROOFMESH_DATABASE_URL").unwrap();
    let pool = PgPoolHandle::connect(&PgPoolConfig {
        max_connections: 1,
        ..PgPoolConfig::new(&dsn).with_schema(&r.cleanup.schema)
    })
    .await
    .unwrap();
    let held = pool.pool().acquire().await.unwrap();
    let bridge =
        ExternalVerifierBridge::new(PgRepositories::new(pool.clone()), Arc::new(r.api.clone()));
    let input = mcp_dispatch_input(
        "old",
        "by trivial",
        "Ada:1",
        "Ada",
        Some(old.lease_epoch),
        Some("final"),
        true,
        old.lease_expires_at - 0.05,
    );
    let reuse = async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let mut next = claim("new", "Ada", "1", old.lease_expires_at + 0.05);
        next.max_active_leases_per_member = Some(1);
        r.repo.claim_node(&next, &|_| false).await.unwrap();
        drop(held);
    };
    let (result, ()) = tokio::join!(biased; bridge.dispatch_mcp_proof(input), reuse);
    assert!(matches!(result, Err(DomainError::Conflict(_))));
    assert_eq!(r.api.enqueue_count(), 0);
    assert_eq!(r.job_count_for_node("old").await, 0);
    let active: Vec<String> = sqlx::query_scalar(
        "SELECT node_id FROM proof_quota WHERE NOT released AND quota_until > $1",
    )
    .bind(old.lease_expires_at + 0.05)
    .fetch_all(r.pool.pool())
    .await
    .unwrap();
    assert_eq!(active, ["new"]);
    pool.close().await;
    r.finish().await;
}
