//! #1225: task state and merge generation must follow the graph in the same transaction.
use super::*;
use pm_data::PlannerWriteRepository;
use pm_domain::{ChildNodeSpec, CommitVerifiedProofRequest, ResetNodeReplanRequest};

async fn task_fixture() -> Option<(PgPoolHandle, Cleanup)> {
    let (pool, cleanup) = fixture().await?;
    sqlx::query(
        "INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,owner_planner,merge_version)
         VALUES ('task','Demo','theorem goal : True','[]','lean','owner',1)",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO nodes(task_id,node_id,parent_node_id,statement,imports,status,glue_proof,verified_body)
         VALUES ('task','root',NULL,'theorem goal : True','[]','DECOMPOSED','by trivial',NULL),
                ('task','kept','root','True','[]','VERIFIED',NULL,'by trivial')",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    Some((pool, cleanup))
}

#[derive(Clone, Copy)]
enum Change<'a> {
    Glue,
    Add(&'a str),
    Reset,
}

async fn replan(repo: &PgRepositories, change: Change<'_>) -> Result<(), DomainError> {
    let planner = PlannerActor {
        role: "planner".into(),
        member_id: Some("owner".into()),
    };
    if let Change::Reset = change {
        let req = ResetNodeReplanRequest {
            node_id: "kept".into(),
            now: 99.,
        };
        repo.replan_node(&planner, &req).await?;
    } else {
        let mut children = Vec::new();
        if let Change::Add(id) = change {
            children.push(ChildNodeSpec {
                node_id: id.into(),
                statement: "True".into(),
                difficulty: "normal".into(),
                ..Default::default()
            });
        }
        let api = Arc::new(MockTrustedApi::passing());
        let bridge = Arc::new(ExternalVerifierBridge::new(repo.clone(), api));
        PlannerWriteService::new(repo.clone())
            .with_external_verifier(bridge)
            .execute_replan_decomposition(
                &planner,
                "root",
                vec!["kept".into()],
                vec![],
                children,
                "by exact kept".into(),
                String::new(),
                99.,
            )
            .await?;
    }
    Ok(())
}

pub(super) async fn claim_and_verify(repo: &PgRepositories, id: &str) {
    let claim = ClaimNodeRequest {
        node_id: id.into(),
        member_key: "Ada".into(),
        agent_id: "Ada:1".into(),
        model_id: "model".into(),
        model_family: "family".into(),
        harness: "cli".into(),
        allowed_tiers: vec!["S".into(), "A".into(), "B".into()],
        lease_ttl_seconds: 600.,
        initial_activity_ttl_seconds: 60.,
        now: 100.,
        ..Default::default()
    };
    let lease = repo.claim_node(&claim, &|_| false).await.unwrap();
    let committed = repo
        .commit_verified_proof(&CommitVerifiedProofRequest {
            node_id: lease.node_id,
            agent_id: claim.agent_id,
            member_key: claim.member_key,
            lease_epoch: lease.lease_epoch,
            expected_version: lease.version,
            proof_body: "by trivial".into(),
            now: 101.,
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(committed.task_ready_for_merge);
}

#[tokio::test]
async fn replan_reopens_terminal_tasks_and_advances_once_when_ready() {
    let Some((pool, cleanup)) = task_fixture().await else {
        return;
    };
    let repo = PgRepositories::new(pool.clone());
    for (result, new_id) in [
        (Err("old error"), "first"),
        (Ok(("old source", "old")), "second"),
    ] {
        for change in [Change::Glue, Change::Reset, Change::Add(new_id)] {
            let old = repo.next_merge_task("").await.unwrap().unwrap();
            assert!(repo.finish_merge(&old, result).await.unwrap());
            replan(&repo, change).await.unwrap();
            let state: (String, i32, bool, bool) = sqlx::query_as(
                "SELECT status,merge_version,merged_source IS NULL,merge_error IS NULL FROM tasks",
            )
            .fetch_one(pool.pool())
            .await
            .unwrap();
            let leaf = match change {
                Change::Glue => None,
                Change::Reset => Some("kept"),
                Change::Add(id) => Some(id),
            };
            let expected = old.merge_version + i32::from(leaf.is_none());
            assert_eq!(state, ("ACTIVE".into(), expected, true, true));
            if let Some(id) = leaf {
                assert!(repo.next_merge_task("").await.unwrap().is_none());
                assert!(!repo.finish_merge(&old, Err("late")).await.unwrap());
                claim_and_verify(&repo, id).await;
            }
            assert!(!repo
                .finish_merge(&old, Ok(("stale", "late")))
                .await
                .unwrap());
            let next = repo.next_merge_task("").await.unwrap().unwrap();
            assert_eq!(next.merge_version, old.merge_version + 1);
        }
    }
    pool.close().await;
    cleanup.finish().await;
}

async fn snapshot(pool: &PgPoolHandle) -> serde_json::Value {
    sqlx::query_scalar(
        "SELECT jsonb_build_array((SELECT to_jsonb(t) FROM tasks t),
                                  (SELECT jsonb_agg(n ORDER BY node_id) FROM nodes n))",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap()
}

#[tokio::test]
async fn archive_and_failed_task_update_leave_the_graph_unchanged() {
    let Some((pool, cleanup)) = task_fixture().await else {
        return;
    };
    let repo = PgRepositories::new(pool.clone());
    sqlx::query("UPDATE tasks SET status='ARCHIVED',merged_source='previous'")
        .execute(pool.pool())
        .await
        .unwrap();
    let archived = snapshot(&pool).await;
    for change in [Change::Reset, Change::Glue] {
        assert!(
            matches!(replan(&repo, change).await, Err(DomainError::Conflict(msg)) if msg.contains("archived"))
        );
        assert_eq!(snapshot(&pool).await, archived);
    }

    // Force a failure at the final task UPDATE, after the node writes.
    sqlx::query("UPDATE tasks SET status='PREFLIGHT_PASSED'")
        .execute(pool.pool())
        .await
        .unwrap();
    sqlx::query("ALTER TABLE tasks ADD CONSTRAINT retain_source CHECK (merged_source IS NOT NULL)")
        .execute(pool.pool())
        .await
        .unwrap();
    let previous = snapshot(&pool).await;
    for change in [Change::Reset, Change::Add("extra")] {
        assert!(matches!(
            replan(&repo, change).await,
            Err(DomainError::Internal(_))
        ));
        assert_eq!(snapshot(&pool).await, previous);
    }
    pool.close().await;
    cleanup.finish().await;
}

#[tokio::test]
async fn replan_preserves_dispatch_policy_and_standby() {
    let Some((pool, cleanup)) = task_fixture().await else {
        return;
    };
    let repo = PgRepositories::new(pool.clone());
    for (status, change, expected) in [
        ("MERGED", Change::Glue, "ACTIVE"),
        ("GOLDBACH_PROVED", Change::Reset, "ACTIVE"),
        ("GOLDBACH_STANDBY", Change::Glue, "GOLDBACH_STANDBY"),
    ] {
        sqlx::query("UPDATE tasks SET status=$1,dispatch_enabled=0")
            .bind(status)
            .execute(pool.pool())
            .await
            .unwrap();
        replan(&repo, change).await.unwrap();
        let state: (String, i32) = sqlx::query_as("SELECT status,dispatch_enabled FROM tasks")
            .fetch_one(pool.pool())
            .await
            .unwrap();
        assert_eq!(state, (expected.into(), 0));
    }
    pool.close().await;
    cleanup.finish().await;
}
