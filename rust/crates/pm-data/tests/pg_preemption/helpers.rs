async fn setup(prefix: &str) -> Option<(String, String, PgPoolHandle, PgRepositories)> {
    let Ok(dsn) = std::env::var("PROOFMESH_DATABASE_URL") else {
        assert_ne!(
            std::env::var("PROOFMESH_REQUIRE_PG_TEST").as_deref(),
            Ok("1"),
            "PROOFMESH_REQUIRE_PG_TEST=1 requires PROOFMESH_DATABASE_URL"
        );
        return None;
    };
    let schema = test_schema::create_and_migrate(&dsn, prefix).await;
    let pool = PgPoolHandle::connect(&PgPoolConfig {
        max_connections: 12,
        ..PgPoolConfig::new(&dsn).with_schema(&schema)
    })
    .await
    .unwrap();
    let repo = PgRepositories::new(pool.clone()).with_lease_reclaim_cooldown(300);
    Some((dsn, schema, pool, repo))
}

async fn seed(pool: &PgPoolHandle, node_ids: &[&str]) {
    sqlx::query(
        "INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,owner_planner)
         VALUES ('t-preempt','Demo.Preempt','True','[]','lean','owner')",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    for node_id in node_ids {
        sqlx::query(
            "INSERT INTO nodes(task_id,node_id,status,statement,imports)
             VALUES ('t-preempt',$1,'OPEN','True','[]')",
        )
        .bind(node_id)
        .execute(pool.pool())
        .await
        .unwrap();
    }
}

fn claim(node_id: &str, member: &str, agent: &str, now: f64) -> ClaimNodeRequest {
    ClaimNodeRequest {
        node_id: node_id.into(),
        agent_id: agent.into(),
        member_key: member.into(),
        model_id: "gpt-6-astra".into(),
        model_family: "openai".into(),
        harness: "codex".into(),
        harness_version: "1".into(),
        lease_ttl_seconds: 20_000.,
        initial_activity_ttl_seconds: 0.,
        now,
        allowed_tiers: vec!["C".into(), "B".into(), "A".into(), "S".into()],
        ..Default::default()
    }
}

fn challenger(node_id: &str, member: &str, agent: &str, now: f64) -> ClaimNodeRequest {
    ClaimNodeRequest {
        model_id: "gpt-6-luna".into(),
        model_family: "new-family".into(),
        harness: "new-harness".into(),
        harness_version: "2".into(),
        allowed_tiers: vec!["C".into(), "B".into()],
        max_active_leases_per_member: Some(1),
        lease_ttl_seconds: 1800.,
        initial_activity_ttl_seconds: 600.,
        ..claim(node_id, member, agent, now)
    }
}

fn request(node_id: &str, member: &str, agent: &str, now: f64) -> RequestPreemption {
    RequestPreemption {
        claim: ClaimNodeRequest {
            max_active_leases_per_member: Some(4),
            ..challenger(node_id, member, agent, now)
        },
        hold_threshold_seconds: 3600.,
        grace_seconds: 100.,
        claim_window_seconds: 100.,
    }
}

async fn teardown(dsn: String, schema: String, pool: PgPoolHandle) {
    pool.close().await;
    test_schema::drop(&dsn, &schema).await;
}
