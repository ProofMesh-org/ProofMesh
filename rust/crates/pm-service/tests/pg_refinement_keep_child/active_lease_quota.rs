//! Real PG claim gates with a controllable admission snapshot and CommitRuntime.
use super::*;
use pm_service::{account::MemberLeaseLimit, mcp::planner_tools::RepositoryPlannerTools};
use std::sync::atomic::{AtomicI64, Ordering};

struct Limit(AtomicI64);

#[async_trait]
impl MemberLeaseLimit for Limit {
    async fn limit(&self, member: &str) -> Result<i64, DomainError> {
        assert_eq!(member, "Ada");
        Ok(self.0.load(Ordering::Relaxed))
    }
}

async fn setup(pool: &PgPoolHandle) -> (PgRepositories, McpService<PgRepositories>, Arc<Limit>) {
    insert_task(pool, "t").await;
    sqlx::raw_sql(
        "INSERT INTO nodes(task_id,node_id,statement,imports) VALUES ('t','root','2 + 2 = 4','[]');
         INSERT INTO prover_instances(member_id,slot,agent_id,enabled)
         VALUES ('Ada',1,'Ada:1',1),('Ada',2,'Ada:2',1),('Ada',7,'Ada:7',0);",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    for i in 2..=6 {
        insert_leased(pool, "t", &format!("held{i}"), &format!("Ada:{i}"), 1).await;
    }
    let repo = PgRepositories::new(pool.clone());
    let limit = Arc::new(Limit(AtomicI64::new(6)));
    let config = McpConfig {
        member_limit: Some(limit.clone()),
        native_decomposition: true,
        ..Default::default()
    }
    .with_planner_tools(Arc::new(RepositoryPlannerTools::new(repo.clone(), "lean")))
    .with_external_verifier(Arc::new(CommitRuntime::new(repo.clone())));
    (repo.clone(), McpService::new(repo, config), limit)
}

fn instance(slot: i32) -> McpSession {
    let mut session = prover_session();
    session.auth.roles.insert("planner".into());
    session.auth.agent_id = Some(format!("Ada:{slot}"));
    session.auth.instance_enabled = Some(true);
    session
}

#[tokio::test]
async fn targeted_and_auto_claims_share_the_last_slot() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    let (repo, mcp, _limit) = setup(&pool).await;
    // Disjoint eligible nodes ensure contention is only over the member slot.
    insert_task(&pool, "queue").await;
    sqlx::query(
        "INSERT INTO nodes(task_id,node_id,statement,imports) VALUES ('queue','auto','True','[]')",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let direct = json!({"node_id":"root", "model_id":"gpt-6-luna"});
    let auto = json!({"task_id":"queue", "model_id":"gpt-6-luna"});
    let first = instance(1);
    let manual = prover_session();
    let (one, two) = tokio::join!(
        call(&mcp, &first, "claim_node", direct.clone()),
        call(&mcp, &manual, "claim_node", auto.clone())
    );
    let (winner, loser) = if one["isError"] == false {
        (one, two)
    } else {
        (two, one)
    };
    ok_payload(&winner);
    assert!(
        error_text(&loser).contains("LEASE_LIMIT_REACHED"),
        "{loser}"
    );
    assert_eq!(repo.list_active_leases("Ada", NOW).await.unwrap().len(), 6);

    for (slot, code) in [(2, "INSTANCE_BUSY"), (7, "INSTANCE_STOPPING")] {
        for args in [direct.clone(), auto.clone()] {
            let reply = call(&mcp, &instance(slot), "claim_node", args).await;
            assert!(error_text(&reply).contains(code), "{reply}");
        }
    }

    pool.close().await;
    cleanup.finish().await;
}

#[tokio::test]
async fn retained_children_use_the_admission_limit_and_replace_the_parent_slot() {
    for mut args in [
        refinement_args(json!("c1")),
        json!({
            "mode":"skeleton", "node_id":"root", "agent_id":"Ada:1", "keep_hole":"h",
            "skeleton_proof":"by\n  have h : (4 = 2 + 2) ∧ True := by sorry\n  exact h.1.symm",
            "submission_id":"keep-h"
        }),
    ] {
        let Some((pool, cleanup)) = fixture().await else {
            return;
        };
        let (repo, mcp, limit) = setup(&pool).await;
        insert_leased(&pool, "t", "sh", "Bob:1", 1).await;
        let session = instance(1);
        let claim = json!({"node_id":"root", "model_id":"gpt-6-luna"});
        let parent = call(&mcp, &session, "claim_node", claim).await;
        let before = repo.list_active_leases("Ada", NOW).await.unwrap();
        args["lease_epoch"] = ok_payload(&parent)["lease_epoch"].clone();

        limit.0.store(5, Ordering::Relaxed);
        let rejected = call(&mcp, &session, "decompose_node", args.clone()).await;
        assert!(error_text(&rejected).contains("LEASE_LIMIT_REACHED"));
        assert_eq!(repo.list_active_leases("Ada", NOW).await.unwrap(), before);

        limit.0.store(6, Ordering::Relaxed);
        let accepted = ok_payload(&call(&mcp, &session, "decompose_node", args.clone()).await);
        assert_eq!(accepted["kept_claim"]["claimed_by"], "Ada:1");
        let active = repo.list_active_leases("Ada", NOW).await.unwrap();
        assert_eq!(active.len(), 6);
        assert!(!active.iter().any(|lease| lease.node_id == "root"));

        // Replaying a committed receipt consumes no new slot after a reduction.
        limit.0.store(5, Ordering::Relaxed);
        let replay = ok_payload(&call(&mcp, &session, "decompose_node", args).await);
        assert_eq!(replay["replayed"], true);
        assert_eq!(
            replay["kept_claim"]["node_id"],
            accepted["kept_claim"]["node_id"]
        );
        assert_eq!(repo.list_active_leases("Ada", NOW).await.unwrap(), active);
        pool.close().await;
        cleanup.finish().await;
    }
}
