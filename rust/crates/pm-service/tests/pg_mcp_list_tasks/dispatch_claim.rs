use super::{fixture, AuthContext, McpSession, PgRepositories, RepositoryPlannerTools, TierConfig};
use pm_data::{ClusterRepository, NodeWriteRepository};
use pm_domain::ClaimNextNodeRequest;
use pm_service::{
    dispatch::DispatchQuery, live::TierSnapshot, mcp::planner_tools::PlannerToolsBackend,
    WorkbenchService,
};

const NOW: f64 = 100.;

fn tiers() -> TierConfig {
    TierConfig {
        tier_overrides: vec![("dispatch-test".into(), "B".into())],
        ..Default::default()
    }
}

fn session() -> McpSession {
    McpSession::from_auth(AuthContext {
        member_id: Some("Tester".into()),
        primary_role: Some("prover".into()),
        roles: ["prover".into()].into(),
        ..Default::default()
    })
}

#[tokio::test]
async fn claim_projection_matches_preview_order_and_eligibility() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    sqlx::raw_sql(
        r#"INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,priority) VALUES
            ('a','Demo.A','True','[]','lean',20), ('b','Demo.B','True','[]','lean',10),
            ('other','Demo.Other','True','[]','lean',100);
        INSERT INTO nodes(task_id,node_id,status,statement,imports) VALUES
            ('b','lower-priority','OPEN','True','[]'), ('other','outside','OPEN','True','[]'),
            ('a','ordinary','OPEN','True','[]'), ('a','shared','OPEN','True','[]'),
            ('a','pruned-only','OPEN','True','[]'), ('a','gone','PRUNED','True','[]'),
            ('a','verified','VERIFIED','True','["Mathlib"]'),
            ('a','decomposed','DECOMPOSED','True','[]'),
            ('a','expired','LEASED','True','[]'), ('a','expired-parent','LEASED','True','[]'),
            ('a','busy','LEASED','True','[]'), ('a','past-deadline','OPEN','True','[]'),
            ('a','waiting','OPEN','True','[]'), ('a','paused','OPEN','True','[]'),
            ('a','blocked-tier','OPEN','True','[]');
        UPDATE nodes SET parent_node_id='ordinary',verified_body='by trivial' WHERE node_id='verified';
        UPDATE nodes SET parent_node_id='pruned-only' WHERE node_id='gone';
        UPDATE nodes SET glue_proof='by trivial' WHERE node_id='decomposed';
        UPDATE nodes SET lease_expires_at=100 WHERE node_id IN ('expired','expired-parent');
        UPDATE nodes SET depends_on='["verified"]',draft_checkpoint='draft',version=3
            WHERE node_id='expired';
        UPDATE nodes SET lease_expires_at=101 WHERE node_id='busy';
        UPDATE nodes SET session_deadline_at=100 WHERE node_id='past-deadline';
        UPDATE nodes SET depends_on='["pruned-only"]' WHERE node_id='waiting';
        UPDATE nodes SET dispatch_paused=1 WHERE node_id='paused';
        UPDATE nodes SET min_tier='S' WHERE node_id='blocked-tier';
        INSERT INTO node_edges(task_id,parent_id,child_id) VALUES
            ('a','shared','verified'), ('a','shared','decomposed'), ('a','pruned-only','gone'),
            ('a','expired-parent','verified'), ('a','busy','verified'),
            ('a','past-deadline','verified'), ('a','paused','verified')"#,
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let repo = PgRepositories::new(pool.clone());
    let ids = vec!["a".to_string(), "b".to_string()];
    let tasks = repo.dispatch_tasks_for("lean", Some(&ids)).await.unwrap();
    assert_eq!(tasks.len(), 2);
    assert!(repo
        .dispatch_tasks_for("lean", Some(&[]))
        .await
        .unwrap()
        .is_empty());

    let mut preview = repo
        .dispatch_read_batch(&ids, NOW, true, false)
        .await
        .unwrap();
    let compact = repo
        .dispatch_read_batch(&ids, NOW, false, false)
        .await
        .unwrap();
    let rows = preview.nodes.get_mut("a").unwrap();
    let shared = rows.iter().find(|n| n.node_id == "shared").unwrap();
    assert_eq!(shared.shared_children, ["verified", "decomposed"]);
    assert!(rows.iter().any(|n| n.has_assembly_body));
    for row in rows.iter_mut() {
        row.has_unlisted_shared_children =
            row.status == "OPEN" && !row.dispatch_paused && !row.shared_children.is_empty();
        row.shared_children.clear();
        row.has_assembly_body = false;
        row.lease_expires_at = None;
    }
    assert_eq!(compact.nodes["a"], *rows);
    assert!(compact.failures.is_empty());

    let workbench = WorkbenchService::new(repo.clone(), tiers());
    let planner = RepositoryPlannerTools::new(repo, "lean").with_workbench(workbench.clone());
    let session = session();
    let snapshot = TierSnapshot::prepare(tiers());
    for ready_only in [true, false] {
        let mut query = DispatchQuery {
            task_ids: Some(ids.clone()),
            ready_only,
            model_id: "dispatch-test".into(),
            limit: 100,
            ..Default::default()
        };
        let full = workbench
            .dispatch_queue(&session.auth, NOW, &query, "lean")
            .await
            .unwrap();
        let expected: Vec<_> = full["queue"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["node_id"].as_str().unwrap())
            .collect();
        // Claims must retain every fallback, even with a one-entry preview limit.
        query.limit = 1;
        let candidates = planner
            .claim_candidates(&session, &query, NOW, &snapshot)
            .await
            .unwrap();
        let ranked: Vec<_> = candidates.iter().map(|n| n.node_id.as_str()).collect();
        assert_eq!(ranked, expected);
        assert_eq!(candidates[0].version, 3);
        if ready_only {
            assert_eq!(ranked, ["expired", "pruned-only", "lower-priority"]);
        } else {
            assert!(ranked.contains(&"shared") && ranked.contains(&"waiting"));
        }
    }
    pool.close().await;
    cleanup.finish().await;
}

#[tokio::test]
async fn concurrent_claims_skip_locked_batch_and_recheck_stale_candidates() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    sqlx::raw_sql(
        "INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend)
         VALUES ('batch','Demo.Batch','True','[]','lean');
         INSERT INTO nodes(task_id,node_id,statement,imports)
         SELECT 'batch','n'||i,'True','[]' FROM generate_series(1,132) i ORDER BY i",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let repo = PgRepositories::new(pool.clone());
    let planner = RepositoryPlannerTools::new(repo.clone(), "lean");
    let query = DispatchQuery {
        model_id: "dispatch-test".into(),
        ready_only: true,
        limit: 1,
        ..Default::default()
    };
    let candidates = planner
        .claim_candidates(&session(), &query, NOW, &TierSnapshot::prepare(tiers()))
        .await
        .unwrap();
    assert_eq!(candidates.len(), 132);
    let mut lock = pool.begin_read_write().await.unwrap();
    let locked = sqlx::query("SELECT node_id FROM nodes ORDER BY seq LIMIT 128 FOR UPDATE")
        .fetch_all(&mut *lock)
        .await
        .unwrap();
    assert_eq!(locked.len(), 128);
    sqlx::raw_sql(
        "UPDATE nodes SET version=version+1 WHERE node_id='n129';
         UPDATE nodes SET dispatch_paused=1 WHERE node_id='n130'",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let request = |member: &str| ClaimNextNodeRequest {
        candidates: candidates.clone(),
        agent_id: format!("{member}:1"),
        member_key: member.into(),
        model_id: query.model_id.clone(),
        lease_ttl_seconds: 1800.,
        initial_activity_ttl_seconds: 600.,
        now: NOW,
        ..Default::default()
    };
    let (first, second) = (request("Alpha"), request("Beta"));
    let claims = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        tokio::join!(repo.claim_next_node(&first), repo.claim_next_node(&second))
    })
    .await;
    lock.rollback().await.unwrap();
    let (a, b) = claims.expect("claims must skip the locked batch");
    let mut claimed = [a.unwrap().unwrap().node_id, b.unwrap().unwrap().node_id];
    claimed.sort();
    assert_eq!(claimed, ["n131", "n132"]);
    pool.close().await;
    cleanup.finish().await;
}

#[tokio::test]
async fn failure_cooldown_preserves_empty_poll_and_distinguishes_no_match() {
    use super::{json, Arc, McpConfig, McpOutcome, McpService, Value};
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    sqlx::raw_sql(
        "INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend)
         VALUES ('t','Demo','True','[]','lean');
         INSERT INTO nodes(task_id,node_id,status,statement,imports)
         VALUES ('t','only','OPEN','True','[]');",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let repo = PgRepositories::new(pool.clone()).with_lease_reclaim_cooldown(60);
    let planner = Arc::new(RepositoryPlannerTools::new(repo.clone(), "lean"));
    let mcp = McpService::new(repo, McpConfig::default().with_planner_tools(planner));
    let user = session();
    let call = async |name: &str, args: Value, now: f64| {
        let request = json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
            "params":{"name":name,"arguments":args}});
        let McpOutcome::Reply(reply) = mcp.dispatch(&user, &request, now).await else {
            panic!("expected MCP reply");
        };
        let result = &reply["result"];
        let text = result["content"][0]["text"].as_str().unwrap();
        if result["isError"] == true {
            return Err(text.to_owned());
        }
        Ok(serde_json::from_str::<Value>(text).unwrap())
    };
    let auto = json!({"task_id":"t","model_id":"gpt-6-luna"});
    let first = call("claim_node", auto.clone(), 100.).await.unwrap();
    assert_eq!(first["node_id"], "only");
    let report = json!({"node_id":"only","lease_epoch":first["lease_epoch"],
        "failure_class":"LOCAL_STUCK","submission_id":"failed-1"});
    assert_eq!(
        call("report_failure", report.clone(), 110.).await.unwrap()["released"],
        true
    );
    assert_eq!(
        call("report_failure", report, 120.).await.unwrap()["replayed"],
        true
    );
    let direct = json!({"node_id":"only","agent_id":"Tester:2","model_id":"gpt-6-luna"});
    let error = call("claim_node", direct.clone(), 120.5).await.unwrap_err();
    assert!(
        error.contains("RECLAIM_COOLDOWN") && error.contains("50 seconds"),
        "{error}"
    );
    let poll = call("claim_node", auto, 120.5).await.unwrap();
    assert!(poll["node_id"].is_null());
    assert_eq!(poll["claimed"], false);
    assert_eq!(poll["dispatched"], false);
    assert_eq!(poll["retry_after_seconds"], 50);
    assert!(poll["reason"]
        .as_str()
        .unwrap()
        .contains("RECLAIM_COOLDOWN"));
    let no_match = call(
        "claim_node",
        json!({"task_id":"absent","model_id":"gpt-6-luna"}),
        121.,
    )
    .await
    .unwrap();
    assert!(no_match.get("retry_after_seconds").is_none());
    let next = call("claim_node", direct, 170.).await.unwrap();
    assert_eq!(
        next["lease_epoch"],
        first["lease_epoch"].as_i64().unwrap() + 1
    );
    pool.close().await;
    cleanup.finish().await;
}
