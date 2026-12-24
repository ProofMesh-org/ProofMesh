//! Issue #1135: exercise the locked status reads and both child INSERTs on PostgreSQL.
use pm_data::{
    NodeWriteRepository, PgPoolConfig, PgPoolHandle, PgRepositories, PlannerWriteRepository,
};
use pm_domain::{
    ApplyReplanDecompositionRequest, ChildNodeSpec, CommitDecompositionRequest, PlannerActor,
};

#[path = "common/test_schema.rs"]
mod test_schema;

async fn routing(pool: &PgPoolHandle, id: &str) -> (String, String, String) {
    sqlx::query_as("SELECT difficulty, min_tier, preferred_tier FROM nodes WHERE node_id = $1")
        .bind(id)
        .fetch_one(pool.pool())
        .await
        .unwrap()
}

#[tokio::test]
async fn refinement_and_replan_route_from_shared_and_kept_child_status() {
    let Ok(dsn) = std::env::var("PROOFMESH_DATABASE_URL") else {
        assert_ne!(
            std::env::var("PROOFMESH_REQUIRE_PG_TEST").as_deref(),
            Ok("1")
        );
        return;
    };
    let schema = test_schema::create_and_migrate(&dsn, "pm_routing").await;
    let pool = PgPoolHandle::connect(&PgPoolConfig::new(&dsn).with_schema(&schema))
        .await
        .unwrap();
    let repo = PgRepositories::new(pool.clone());
    let planner = PlannerActor {
        role: "planner".into(),
        member_id: Some("owner".into()),
    };
    for (task, shared_status, shared_expected, kept_status, kept_expected) in [
        ("done", "VERIFIED", "hard", "OPEN", "normal"),
        ("busy", "OPEN", "normal", "VERIFIED", "hard"),
    ] {
        sqlx::query(
            "INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,owner_planner)
             VALUES ($1,'Demo','2 + 2 = 4','[]','lean','owner')",
        )
        .bind(task)
        .execute(pool.pool())
        .await
        .unwrap();
        let root = format!("{task}_root");
        let shared = format!("{task}_shared");
        let kept = format!("{task}_kept");
        sqlx::query(
            "INSERT INTO nodes(task_id,node_id,statement,imports,status,difficulty,min_tier,
                               preferred_tier,claimed_by,lease_expires_at,lease_epoch)
             VALUES ($1,$2,'2 + 2 = 4','[]','LEASED','hard','B','S','Ada:1',200,1),
                    ($1,$3,'2 < 3','[]',$4,'chore','C','A',NULL,NULL,0)",
        )
        .bind(task)
        .bind(&root)
        .bind(&shared)
        .bind(shared_status)
        .execute(pool.pool())
        .await
        .unwrap();
        let new_child = |node_id| ChildNodeSpec {
            node_id,
            statement: "0 + 1 = 1".into(),
            difficulty: "normal".into(),
            ..Default::default()
        };
        let shared_route = routing(&pool, &shared).await;
        repo.commit_decomposition(&CommitDecompositionRequest {
            operation: "submit_refinement".into(),
            parent_node_id: root.clone(),
            agent_id: "Ada:1".into(),
            member_key: "Ada".into(),
            lease_epoch: Some(1),
            expected_version: Some(1),
            children: vec![new_child(kept.clone())],
            shared_child_ids: vec![shared.clone()],
            glue_proof: "by decide".into(),
            now: 100.,
            ..Default::default()
        })
        .await
        .unwrap();
        let inherited = |difficulty: &str| (difficulty.to_owned(), "B".to_owned(), "S".to_owned());
        assert_eq!(
            routing(&pool, &kept).await,
            inherited(shared_expected),
            "refinement with {shared_status} shared child"
        );
        assert_eq!(routing(&pool, &shared).await, shared_route);

        // The kept child and shared node have opposite statuses. First drop the
        // shared edge, then drop the kept subtree and reuse the shared node.
        // Counting stale edges or soon-to-be-pruned nodes changes the result.
        sqlx::query("UPDATE nodes SET status=$1 WHERE node_id=$2")
            .bind(kept_status)
            .bind(&kept)
            .execute(pool.pool())
            .await
            .unwrap();
        for (version, keep_children, shared_child_ids, expected) in [
            (1, vec![kept.clone()], vec![], kept_expected),
            (2, vec![], vec![shared.clone()], shared_expected),
        ] {
            let id = format!("{task}_new_{version}");
            repo.apply_replan_decomposition(
                &planner,
                &ApplyReplanDecompositionRequest {
                    target_node_id: root.clone(),
                    expected_version: Some(version),
                    keep_children,
                    shared_child_ids,
                    children: vec![new_child(id.clone())],
                    glue_proof: "by decide".into(),
                    glue_helpers: String::new(),
                    parent_imports: vec![],
                    proposal_id: None,
                    reviewer: None,
                    review_note: String::new(),
                    now: 101.,
                },
            )
            .await
            .unwrap();
            assert_eq!(
                routing(&pool, &id).await,
                inherited(expected),
                "replan v{version}, kept={kept_status}, shared={shared_status}"
            );
            assert_eq!(routing(&pool, &shared).await, shared_route);
            assert_eq!(routing(&pool, &kept).await, inherited(shared_expected));
        }
    }
    pool.close().await;
    test_schema::drop(&dsn, &schema).await;
}
