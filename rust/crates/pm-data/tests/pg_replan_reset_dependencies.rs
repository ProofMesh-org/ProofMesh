//! Bare replan must validate the surviving graph before releasing any leases.
use pm_data::{
    NodeWriteRepository, PgPoolConfig, PgPoolHandle, PgRepositories, PlannerWriteRepository,
};
use pm_domain::{ClaimNodeRequest, DomainError, PlannerActor, ResetNodeReplanRequest};

#[path = "common/test_schema.rs"]
mod test_schema;

// Capture the whole isolated fixture, including versions, replan counts, lease
// budgets, contribution sessions, pending proposals and outgoing shared edges.
async fn reset_state(pool: &PgPoolHandle) -> serde_json::Value {
    sqlx::query_scalar(
        "SELECT jsonb_build_object(
            'tasks', (SELECT jsonb_agg(t ORDER BY task_id) FROM tasks t),
            'nodes', (SELECT jsonb_agg(n ORDER BY node_id) FROM nodes n),
            'edges', (SELECT jsonb_agg(e ORDER BY parent_id,child_id) FROM node_edges e),
            'sessions', (SELECT jsonb_agg(s ORDER BY session_id) FROM contribution_sessions s),
            'proposals', (SELECT jsonb_agg(p ORDER BY proposal_id) FROM replan_proposals p))",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap()
}

#[tokio::test]
async fn bare_reset_rejects_external_references_atomically_and_prunes_internal_dependencies() {
    let Ok(dsn) = std::env::var("PROOFMESH_DATABASE_URL") else {
        assert_ne!(
            std::env::var("PROOFMESH_REQUIRE_PG_TEST").as_deref(),
            Ok("1")
        );
        return;
    };
    let schema = test_schema::create_and_migrate(&dsn, "pm_reset_deps").await;
    let pool = PgPoolHandle::connect(&PgPoolConfig::new(&dsn).with_schema(&schema))
        .await
        .unwrap();
    let repo = PgRepositories::new(pool.clone());
    let planner = PlannerActor {
        role: "planner".into(),
        member_id: Some("owner".into()),
    };
    sqlx::raw_sql(
        r#"INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,owner_planner)
           VALUES ('t','Demo','True','[]','lean','owner');
           INSERT INTO nodes(task_id,node_id,parent_node_id,statement,imports,status,depends_on) VALUES
           ('t','root',NULL,'True','[]','DECOMPOSED','[]'),
           ('t','a','root','True','[]','DECOMPOSED','[]'),
           ('t','b','root','True','[]','DECOMPOSED','[]'),
           ('t','c','root','True','[]','DECOMPOSED','[]'),
           ('t','x','a','True','[]','VERIFIED','[]'),
           ('t','z','a','True','[]','OPEN','["x"]'),
           ('t','y','b','True','[]','OPEN','["x"]'),
           ('t','w','c','True','[]','VERIFIED','[]');
           INSERT INTO node_edges(task_id,parent_id,child_id) VALUES ('t','a','w');
           INSERT INTO replan_proposals(proposal_id,task_id,target_node_id,proposer_member,
                                      child_specs,glue_proof,rationale,target_version,created_at)
           VALUES ('p','t','a','owner','[]','trivial','review',1,1);"#,
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let claim = |id: &str, member: &str, now| ClaimNodeRequest {
        node_id: id.into(),
        agent_id: format!("{member}:1"),
        member_key: member.into(),
        lease_ttl_seconds: 600.,
        max_verify_attempts: Some(3),
        now,
        ..Default::default()
    };
    let reset = |id: &str, now| ResetNodeReplanRequest {
        node_id: id.into(),
        now,
    };
    repo.claim_node(&claim("z", "Ada", 10.), &|_| false)
        .await
        .unwrap();

    // y still needs x. The failed reset must preserve z's live session and
    // leave y claimable, with no change to a's version or remaining resets.
    let before = reset_state(&pool).await;
    let err = repo
        .replan_node(&planner, &reset("a", 11.))
        .await
        .unwrap_err();
    assert!(
        matches!(&err, DomainError::Conflict(msg)
        if msg.contains("dependency x") && msg.contains("referenced by y")),
        "{err:?}"
    );
    assert_eq!(reset_state(&pool).await, before);
    let lease = repo
        .claim_node(&claim("y", "Bo", 12.), &|_| false)
        .await
        .unwrap();
    assert_eq!(lease.status, "LEASED");

    // Remove y by resetting its own branch. A shared edge from c still
    // prevents pruning x even though y's stale depends_on is now irrelevant.
    repo.replan_node(&planner, &reset("b", 13.)).await.unwrap();
    sqlx::query("INSERT INTO node_edges(task_id,parent_id,child_id) VALUES ('t','c','x')")
        .execute(pool.pool())
        .await
        .unwrap();
    let before = reset_state(&pool).await;
    let err = repo
        .replan_node(&planner, &reset("a", 14.))
        .await
        .unwrap_err();
    assert!(
        matches!(&err, DomainError::Conflict(msg)
        if msg.contains("shared by an active parent")),
        "{err:?}"
    );
    assert_eq!(reset_state(&pool).await, before);

    // z and x disappear together. The outgoing a -> w edge is removed, so
    // resetting c can then prune its unreferenced child w as well.
    sqlx::query("DELETE FROM node_edges WHERE parent_id='c' AND child_id='x'")
        .execute(pool.pool())
        .await
        .unwrap();
    let reopened = repo.replan_node(&planner, &reset("a", 15.)).await.unwrap();
    assert_eq!((reopened.status.as_str(), reopened.version), ("OPEN", 2));
    repo.replan_node(&planner, &reset("c", 16.)).await.unwrap();
    let pruned: Vec<String> =
        sqlx::query_scalar("SELECT node_id FROM nodes WHERE status='PRUNED' ORDER BY node_id")
            .fetch_all(pool.pool())
            .await
            .unwrap();
    assert_eq!(pruned, ["w", "x", "y", "z"]);
    pool.close().await;
    test_schema::drop(&dsn, &schema).await;
}
