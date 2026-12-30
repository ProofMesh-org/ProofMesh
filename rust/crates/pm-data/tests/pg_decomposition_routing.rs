//! Issue #1135: exercise the locked status reads and both child INSERTs on PostgreSQL.
use pm_data::{
    ExternalVerifierRepository, NodeWriteRepository, PgPoolConfig, PgPoolHandle, PgRepositories,
    PlannerWriteRepository,
};
use pm_domain::{
    ApplyReplanDecompositionRequest, ChildNodeSpec, CommitDecompositionRequest,
    CommitVerifiedProofRequest, PlannerActor,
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
            let existing: Vec<_> = keep_children
                .iter()
                .chain(&shared_child_ids)
                .cloned()
                .collect();
            let children = vec![new_child(id.clone())];
            let affected = repo
                .preflight_replan_prune(&pm_domain::ReplanPreflightRequest {
                    target_node_id: root.clone(),
                    expected_version: Some(version),
                    keep_children: keep_children.clone(),
                    shared_child_ids: shared_child_ids.clone(),
                    children: children.clone(),
                    operation: "replan_node".into(),
                    glue_proof: "by decide".into(),
                    glue_helpers: String::new(),
                })
                .await
                .unwrap();
            assert_eq!(
                affected.is_some(),
                version == 2 && kept_status == "VERIFIED"
            );
            let context = repo
                .load_decomposition_verification_context(&root, &existing)
                .await
                .unwrap()
                .unwrap();
            repo.apply_replan_decomposition(
                &planner,
                &ApplyReplanDecompositionRequest {
                    target_node_id: root.clone(),
                    expected_version: Some(version),
                    expected_context_digest:
                        pm_domain::DecompositionVerificationContext::replan_write_digest(
                            context.replan_context_digest().unwrap(),
                            affected.as_deref(),
                        ),
                    keep_children,
                    shared_child_ids,
                    children,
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

#[tokio::test]
async fn pure_shared_child_decomposition_bumps_merge_version_when_task_becomes_terminal() {
    let Ok(dsn) = std::env::var("PROOFMESH_DATABASE_URL") else {
        assert_ne!(
            std::env::var("PROOFMESH_REQUIRE_PG_TEST").as_deref(),
            Ok("1")
        );
        return;
    };
    let schema = test_schema::create_and_migrate(&dsn, "pm_decomp_merge_ver").await;
    let pool = PgPoolHandle::connect(&PgPoolConfig::new(&dsn).with_schema(&schema))
        .await
        .unwrap();
    let repo = PgRepositories::new(pool.clone());

    let merge_version = |task_id: &'static str| {
        let db = pool.pool().clone();
        async move {
            sqlx::query_scalar::<_, i32>("SELECT merge_version FROM tasks WHERE task_id = $1")
                .bind(task_id)
                .fetch_one(&db)
                .await
                .unwrap()
        }
    };

    // Case 1: Pure shared-child decomposition referencing only an already-VERIFIED
    // shared sibling closes the task -> merge_version bumps 0 -> 1 and next_merge_task finds it.
    sqlx::query(
        "INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,owner_planner)
         VALUES ('pure_done','PureDone','2 + 2 = 4','[]','lean','owner')",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO nodes(task_id,node_id,parent_node_id,statement,imports,status,
                           claimed_by,lease_expires_at,lease_epoch,verified_body,glue_proof)
         VALUES ('pure_done','pd_root',NULL,'2 + 2 = 4','[]','DECOMPOSED',NULL,NULL,0,NULL,'by decide'),
                ('pure_done','pd_shared','pd_root','2 < 3','[]','VERIFIED',NULL,NULL,0,'by decide',NULL),
                ('pure_done','pd_last','pd_root','3 < 5','[]','LEASED','Ada:1',200,1,NULL,NULL)",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    assert_eq!(merge_version("pure_done").await, 0);
    assert!(repo.next_merge_task("").await.unwrap().is_none());

    repo.commit_decomposition(&CommitDecompositionRequest {
        operation: "submit_refinement".into(),
        parent_node_id: "pd_last".into(),
        agent_id: "Ada:1".into(),
        member_key: "Ada".into(),
        lease_epoch: Some(1),
        expected_version: Some(1),
        children: vec![],
        shared_child_ids: vec!["pd_shared".into()],
        glue_proof: "by decide".into(),
        now: 100.0,
        ..Default::default()
    })
    .await
    .unwrap();
    assert_eq!(merge_version("pure_done").await, 1);
    let next = repo
        .next_merge_task("")
        .await
        .unwrap()
        .expect("completed pure-shared task must be queued for merge");
    assert_eq!(next.task_id, "pure_done");
    assert_eq!(next.merge_version, 1);

    // Case 2: Pure shared-child decomposition while another node in the task is
    // still OPEN must NOT bump merge_version.
    sqlx::query(
        "INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,owner_planner)
         VALUES ('pure_open_sib','PureOpenSib','2 + 2 = 4','[]','lean','owner')",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO nodes(task_id,node_id,parent_node_id,statement,imports,status,
                           claimed_by,lease_expires_at,lease_epoch,verified_body,glue_proof)
         VALUES ('pure_open_sib','pos_root',NULL,'2 + 2 = 4','[]','DECOMPOSED',NULL,NULL,0,NULL,'by decide'),
                ('pure_open_sib','pos_a','pos_root','3 < 5','[]','LEASED','Ada:1',200,1,NULL,NULL),
                ('pure_open_sib','pos_b','pos_root','4 < 6','[]','OPEN',NULL,NULL,0,NULL,NULL),
                ('pure_open_sib','pos_shared','pos_root','2 < 3','[]','VERIFIED',NULL,NULL,0,'by decide',NULL)",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    repo.commit_decomposition(&CommitDecompositionRequest {
        operation: "submit_refinement".into(),
        parent_node_id: "pos_a".into(),
        agent_id: "Ada:1".into(),
        member_key: "Ada".into(),
        lease_epoch: Some(1),
        expected_version: Some(1),
        children: vec![],
        shared_child_ids: vec!["pos_shared".into()],
        glue_proof: "by decide".into(),
        now: 100.0,
        ..Default::default()
    })
    .await
    .unwrap();
    assert_eq!(merge_version("pure_open_sib").await, 0);

    // Case 3: Concurrent final completion — sibling A completes via commit_verified_proof
    // while sibling B completes via pure shared-child commit_decomposition.
    // Strict `nodes (asc) -> tasks` lock order prevents deadlock and bumps merge_version once.
    sqlx::query(
        "INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,owner_planner)
         VALUES ('pure_race','PureRace','2 + 2 = 4','[]','lean','owner')",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO nodes(task_id,node_id,parent_node_id,statement,imports,status,
                           claimed_by,lease_expires_at,lease_epoch,verified_body,glue_proof)
         VALUES ('pure_race','pr_root',NULL,'2 + 2 = 4','[]','DECOMPOSED',NULL,NULL,0,NULL,'by decide'),
                ('pure_race','pr_a','pr_root','4 < 6','[]','LEASED','Ada:1',200,1,NULL,NULL),
                ('pure_race','pr_b','pr_root','3 < 5','[]','LEASED','Bo:1',200,1,NULL,NULL),
                ('pure_race','pr_shared','pr_root','2 < 3','[]','VERIFIED',NULL,NULL,0,'by decide',NULL)",
    )
    .execute(pool.pool())
    .await
    .unwrap();

    let repo_a = repo.clone();
    let repo_b = repo.clone();
    let proof_req = CommitVerifiedProofRequest {
        node_id: "pr_a".into(),
        agent_id: "Ada:1".into(),
        member_key: "Ada".into(),
        lease_epoch: 1,
        expected_version: 1,
        proof_body: "by decide".into(),
        helpers: String::new(),
        imports: vec![],
        now: 100.0,
        ..Default::default()
    };
    let decomp_req = CommitDecompositionRequest {
        operation: "submit_refinement".into(),
        parent_node_id: "pr_b".into(),
        agent_id: "Bo:1".into(),
        member_key: "Bo".into(),
        lease_epoch: Some(1),
        expected_version: Some(1),
        children: vec![],
        shared_child_ids: vec!["pr_shared".into()],
        glue_proof: "by decide".into(),
        now: 100.0,
        ..Default::default()
    };
    let (res_a, res_b) = tokio::join!(
        repo_a.commit_verified_proof(&proof_req),
        repo_b.commit_decomposition(&decomp_req),
    );
    res_a.unwrap();
    res_b.unwrap();
    assert_eq!(merge_version("pure_race").await, 1);

    pool.close().await;
    test_schema::drop(&dsn, &schema).await;
}
