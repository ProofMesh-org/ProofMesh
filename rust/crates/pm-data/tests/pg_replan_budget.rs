//! Recheck the real input against the latest task state at each write boundary.
use pm_data::{
    DataError, ExternalVerifierRepository, NodeWriteRepository, PgPoolConfig, PgPoolHandle,
    PgRepositories, PlannerWriteRepository,
};
use pm_domain::{
    ApplyReplanDecompositionRequest, CreateExternalVerificationJobRequest, DomainError,
    PlannerActor, ReplanPreflightRequest, ResetNodeReplanRequest, MAX_TASK_SOURCE_BYTES,
};
use serde_json::{json, Value};

#[path = "common/test_schema.rs"]
mod test_schema;

fn planner() -> PlannerActor {
    PlannerActor {
        role: "planner".into(),
        member_id: Some("owner".into()),
    }
}

async fn fixture() -> Option<(PgPoolHandle, String, String)> {
    let Ok(dsn) = std::env::var("PROOFMESH_DATABASE_URL") else {
        assert_ne!(
            std::env::var("PROOFMESH_REQUIRE_PG_TEST").as_deref(),
            Ok("1")
        );
        return None;
    };
    let schema = test_schema::create_and_migrate(&dsn, "pm_replan_budget").await;
    let pool = PgPoolHandle::connect(&PgPoolConfig::new(&dsn).with_schema(&schema))
        .await
        .unwrap();
    sqlx::raw_sql(
        "INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,owner_planner,merge_version)
         VALUES ('t','Demo','True','[]','lean','owner',1);
         INSERT INTO nodes(task_id,node_id,parent_node_id,status,statement,imports,glue_proof,verified_body)
         VALUES ('t','root',NULL,'DECOMPOSED','True','[]','by trivial',NULL),
                ('t','a','root','DECOMPOSED','True','[]','by trivial',NULL),
                ('t','b','root','DECOMPOSED','True','[]','by trivial',NULL),
                ('t','x','a','VERIFIED','True','[]',NULL,'by trivial'),
                ('t','y','b','VERIFIED','True','[]',NULL,'by trivial');"
    ).execute(pool.pool()).await.unwrap();
    Some((pool, dsn, schema))
}

async fn set_usage(pool: &PgPoolHandle, bytes: usize) {
    let repo = PgRepositories::new(pool.clone());
    let current = repo.lean_fragment_usage("t").await.unwrap().unwrap().0;
    sqlx::query(
        "UPDATE nodes SET glue_helpers=glue_helpers || repeat('p',$1) WHERE node_id='root'",
    )
    .bind((bytes - current) as i32)
    .execute(pool.pool())
    .await
    .unwrap();
}

fn plan(target: &str, keep: &str) -> ReplanPreflightRequest {
    ReplanPreflightRequest {
        operation: "replan_node".into(),
        expected_version: None,
        target_node_id: target.into(),
        keep_children: vec![keep.into()],
        shared_child_ids: vec![],
        children: vec![],
        glue_proof: "by trivial".into(),
        glue_helpers: "-- λ".into(), // 5 bytes
    }
}

async fn apply(
    repo: &PgRepositories,
    input: &ReplanPreflightRequest,
) -> Result<Value, DomainError> {
    let ctx = repo
        .load_decomposition_verification_context(&input.target_node_id, &input.keep_children)
        .await
        .unwrap()
        .unwrap();
    repo.apply_replan_decomposition(
        &planner(),
        &ApplyReplanDecompositionRequest {
            target_node_id: input.target_node_id.clone(),
            expected_version: Some(1),
            expected_context_digest: ctx.replan_context_digest().unwrap(),
            keep_children: input.keep_children.clone(),
            shared_child_ids: vec![],
            children: vec![],
            glue_proof: input.glue_proof.clone(),
            glue_helpers: input.glue_helpers.clone(),
            parent_imports: vec![],
            proposal_id: None,
            reviewer: None,
            review_note: String::new(),
            now: 1.,
        },
    )
    .await
}

#[tokio::test]
async fn concurrent_preflighted_replans_cannot_spend_the_same_headroom() {
    let Some((pool, dsn, schema)) = fixture().await else {
        return;
    };
    let repo = PgRepositories::new(pool.clone());
    set_usage(&pool, MAX_TASK_SOURCE_BYTES - 5).await;
    let a = plan("a", "x");
    let b = plan("b", "y");
    repo.preflight_replan(&a).await.unwrap();
    repo.preflight_replan(&b).await.unwrap();
    // Hold the task row until both transactions own their disjoint nodes.
    // A check performed before waiting for this lock would spend the same
    // five bytes twice. SKIP LOCKED observes both locks without waiting on either.
    let mut gate = pool.pool().begin().await.unwrap();
    sqlx::query("SELECT task_id FROM tasks WHERE task_id='t' FOR UPDATE")
        .execute(&mut *gate)
        .await
        .unwrap();
    let release = async {
        loop {
            let free: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM nodes WHERE node_id IN ('a','b') FOR UPDATE SKIP LOCKED)",
            ).fetch_one(pool.pool()).await.unwrap();
            if !free {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        gate.commit().await.unwrap();
    };
    let (left, right, ()) = tokio::time::timeout(std::time::Duration::from_secs(15), async {
        tokio::join!(apply(&repo, &a), apply(&repo, &b), release)
    })
    .await
    .expect("both replans must reach the task lock");
    let failure = match (left, right) {
        (Ok(_), Err(DomainError::Conflict(msg))) | (Err(DomainError::Conflict(msg)), Ok(_)) => msg,
        results => panic!("expected only one commit: {results:?}"),
    };
    let error: Value = serde_json::from_str(&failure).unwrap();
    assert_eq!(error["current_bytes"], MAX_TASK_SOURCE_BYTES);
    assert_eq!(error["projected_bytes"], MAX_TASK_SOURCE_BYTES + 5);
    let untouched: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM nodes WHERE node_id IN ('a','b')
        AND version=1 AND replan_count=0 AND glue_helpers=''",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(untouched, 1);
    assert_eq!(
        repo.lean_fragment_usage("t").await.unwrap().unwrap().0,
        MAX_TASK_SOURCE_BYTES
    );
    pool.close().await;
    test_schema::drop(&dsn, &schema).await;
}

#[tokio::test]
async fn stale_preflight_cannot_admit_a_job_or_mutate_an_oversized_graph() {
    let Some((pool, dsn, schema)) = fixture().await else {
        return;
    };
    let repo = PgRepositories::new(pool.clone());
    let mut input = plan("a", "x");
    input.glue_helpers.clear();
    repo.preflight_replan(&input).await.unwrap();
    set_usage(&pool, MAX_TASK_SOURCE_BYTES + 1).await;
    let job = CreateExternalVerificationJobRequest {
        job_id: "test".into(),
        operation: input.operation.clone(),
        node_id: "a".into(),
        task_id: "t".into(),
        node_version: 1,
        lease_epoch: 0,
        agent_id: "owner".into(),
        member_id: "owner".into(),
        authenticated_member: Some("owner".into()),
        instance_session: None,
        submission_id: "s".into(),
        explicit_submission: false,
        request_digest: "d".into(),
        payload_json: json!({"input":input}).to_string(),
        verifier_target: "trusted".into(),
        verifier_request_id: "r".into(),
        verifier_request_json: "{}".into(),
        lease_ttl_seconds: 0.,
        now: 1.,
        ..Default::default()
    };
    let Err(DataError::Conflict(reason)) = repo.reserve_external_job(&job).await else {
        panic!("expected a reservation conflict")
    };
    assert!(reason.contains("REPLAN_SOURCE_BUDGET_EXCEEDED"), "{reason}");
    assert_eq!(
        apply(&repo, &input).await.unwrap_err(),
        DomainError::Conflict(reason)
    );
    let intact: bool = sqlx::query_scalar(
        "SELECT version=1 AND replan_count=0
        AND NOT EXISTS (SELECT 1 FROM external_verification_jobs) FROM nodes WHERE node_id='a'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert!(intact);
    repo.replan_node(
        &planner(),
        &ResetNodeReplanRequest {
            node_id: "x".into(),
            now: 2.,
        },
    )
    .await
    .unwrap();
    set_usage(&pool, MAX_TASK_SOURCE_BYTES + 1).await;
    let err = repo
        .replan_node(
            &planner(),
            &ResetNodeReplanRequest {
                node_id: "x".into(),
                now: 3.,
            },
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("strictly reduce"));
    pool.close().await;
    test_schema::drop(&dsn, &schema).await;
}

#[tokio::test]
async fn recovery_cannot_publish_oversized_stored_or_rendered_source() {
    let Some((pool, dsn, schema)) = fixture().await else {
        return;
    };
    let repo = PgRepositories::new(pool.clone());
    set_usage(&pool, MAX_TASK_SOURCE_BYTES + 1).await;
    sqlx::query("UPDATE tasks SET single_file_recovery=TRUE")
        .execute(pool.pool())
        .await
        .unwrap();
    let exact = "λ".repeat(MAX_TASK_SOURCE_BYTES / 2);
    for (source, expected) in [
        ("short", "MERGE_FAILED"),
        (&format!("{exact}x"), "MERGE_FAILED"),
        (&exact, "PREFLIGHT_PASSED"),
    ] {
        let task = repo.next_merge_task("").await.unwrap().unwrap();
        assert!(repo
            .finish_merge(&task, Ok((source, "test")))
            .await
            .unwrap());
        let (status, stored, recovery): (String, Option<i32>, bool) = sqlx::query_as(
            "SELECT status, octet_length(merged_source), single_file_recovery FROM tasks",
        )
        .fetch_one(pool.pool())
        .await
        .unwrap();
        assert_eq!(status, expected);
        assert_eq!(recovery, expected == "MERGE_FAILED");
        assert_eq!(stored, (!recovery).then_some(MAX_TASK_SOURCE_BYTES as i32));
        if recovery {
            sqlx::raw_sql(
                "UPDATE tasks SET status='ACTIVE',merge_version=merge_version+1;
                UPDATE nodes SET glue_helpers=left(glue_helpers,-1) WHERE node_id='root'",
            )
            .execute(pool.pool())
            .await
            .unwrap();
        }
    }
    pool.close().await;
    test_schema::drop(&dsn, &schema).await;
}
