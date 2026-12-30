async fn node_state(
    pool: &PgPoolHandle,
    node_id: &str,
) -> (
    String,
    i32,
    Option<String>,
    Option<f64>,
    Option<String>,
    Option<i32>,
) {
    let row = sqlx::query(
        "SELECT status, version, claimed_by, lease_expires_at,
                first_false_family, first_false_version
         FROM nodes WHERE node_id = $1",
    )
    .bind(node_id)
    .fetch_one(pool.pool())
    .await
    .unwrap();
    (
        row.try_get("status").unwrap(),
        row.try_get("version").unwrap(),
        row.try_get("claimed_by").unwrap(),
        row.try_get("lease_expires_at").unwrap(),
        row.try_get("first_false_family").unwrap(),
        row.try_get("first_false_version").unwrap(),
    )
}

async fn session_outcome(pool: &PgPoolHandle, node_id: &str, lease_epoch: i32) -> String {
    sqlx::query_scalar(
        "SELECT outcome FROM contribution_sessions
         WHERE node_id = $1 AND lease_epoch = $2",
    )
    .bind(node_id)
    .bind(lease_epoch)
    .fetch_one(pool.pool())
    .await
    .unwrap()
}

async fn neg_cache_count(pool: &PgPoolHandle, node_id: &str) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM negative_cache WHERE node_id = $1")
        .bind(node_id)
        .fetch_one(pool.pool())
        .await
        .unwrap()
}

async fn claim(
    repo: &PgRepositories,
    node_id: &str,
    member: &str,
    model_family: &str,
    now: f64,
) -> pm_domain::ClaimedNodeLease {
    repo.claim_node(
        &ClaimNodeRequest {
            node_id: node_id.into(),
            agent_id: format!("{member}:slot1"),
            member_key: member.into(),
            model_id: format!("{model_family}-model"),
            allowed_tiers: vec!["S".into(), "A".into(), "B".into()],
            model_family: model_family.into(),
            harness: "codex".into(),
            harness_version: "1.0".into(),
            available_minutes: None,
            max_verify_attempts: None,
            lease_ttl_seconds: 1800.0,
            initial_activity_ttl_seconds: 600.0,
            now,
            force_takeover: false,
            planner_override: false,
            max_active_leases_per_member: None,
        },
        &|_| false,
    )
    .await
    .unwrap()
}

fn failure_req(
    lease: &pm_domain::ClaimedNodeLease,
    member: &str,
    model_family: &str,
    failure_class: &str,
    release: bool,
    submission_id: Option<&str>,
    now: f64,
) -> ReportFailureRequest {
    ReportFailureRequest {
        node_id: lease.node_id.clone(),
        agent_id: format!("{member}:slot1"),
        member_key: member.into(),
        model_family: model_family.into(),
        lease_epoch: Some(lease.lease_epoch),
        expected_version: None,
        failure_class: failure_class.into(),
        strategy_fingerprint: format!("fp-{failure_class}-{member}"),
        tried_approach: format!("attempted {failure_class}"),
        lean_error_digest: "counterexample".into(),
        verifiable_fact: "n = 0 fails".into(),
        recommended_action: "replan".into(),
        compiler_fact: String::new(),
        compiler_digest: String::new(),
        count_counterexample: None,
        input_tokens: 100,
        output_tokens: 50,
        total_tokens: 150,
        release,
        submission_id: submission_id.map(str::to_string),
        request_digest: submission_id.map(|sid| format!("digest-{sid}")),
        now,
    }
}
