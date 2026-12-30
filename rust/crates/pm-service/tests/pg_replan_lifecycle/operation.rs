//! Structured execution receipts must outlive the graph used for verification.
use super::*;

fn plan() -> Value {
    json!({
        "action":"execute", "node_id":"root", "keep_children":["kept"],
        "glue_proof":"by exact kept", "operation_id":"plan-1", "expected_version":1
    })
}

fn success(reply: Value) -> Value {
    assert_eq!(reply["result"]["isError"], false, "{reply}");
    decode_tool_json(&reply)
}

fn conflict(reply: Value, field: &str) {
    assert_eq!(reply["result"]["isError"], true, "{reply}");
    assert!(
        reply["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains(field),
        "{reply}"
    );
}

#[tokio::test]
async fn lost_structured_response_replays_without_pruning_new_work() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    let api = seed(&pool).await;
    pass(&api);
    let planner = session("planner", "Planner");
    let (service, _) = host(&pool, &api);
    let original = success(call_tool(&service, &planner, "replan_node", plan(), 100.).await);
    assert_eq!(original["version"], 2);
    assert_eq!(original["pruned_children"], json!(["branch"]));

    // A second, legacy execution retains K and introduces independent N.
    let next = json!({
        "node_id":"root", "keep_children":["kept"], "glue_proof":"by exact kept",
        "child_specs":[{"node_id":"new_child", "statement":"True"}]
    });
    let added = success(call_tool(&service, &planner, "replan_node", next, 101.).await);
    assert_eq!(added["new_children"], json!(["new_child"]));
    assert_eq!(added["version"], 3);
    let repo = PgRepositories::new(pool.clone());
    let lease = repo
        .claim_node(
            &ClaimNodeRequest {
                node_id: "new_child".into(),
                agent_id: "Ada:1".into(),
                member_key: "Ada".into(),
                model_id: "model".into(),
                model_family: "family".into(),
                harness: "cli".into(),
                now: 102.,
                lease_ttl_seconds: 600.,
                initial_activity_ttl_seconds: 60.,
                allowed_tiers: vec!["S".into(), "A".into(), "B".into(), "C".into()],
                ..Default::default()
            },
            &|_| false,
        )
        .await
        .unwrap();

    // Reconnect with no local job state and an obsolete expected version.
    let (restarted, _) = host(&pool, &api);
    let retry = |args| call_tool(&restarted, &planner, "replan_node", args, 103.);
    assert_eq!(success(retry(plan()).await), original);
    let mut changed = plan();
    changed["glue_proof"] = json!("by trivial");
    conflict(retry(changed).await, "operation_id");
    let mut changed = plan();
    changed["expected_version"] = json!(3);
    conflict(retry(changed).await, "operation_id");
    let mut stale = plan();
    stale["operation_id"] = json!("unused");
    conflict(retry(stale.clone()).await, "expected_version");
    stale.as_object_mut().unwrap().remove("operation_id");
    conflict(retry(stale).await, "expected_version");

    sqlx::query("UPDATE tasks SET owner_planner='Other' WHERE task_id='t'")
        .execute(pool.pool())
        .await
        .unwrap();
    let denied = retry(plan()).await;
    assert_eq!(denied["result"]["isError"], true, "{denied}");
    assert_eq!(api.enqueue_count(), 2);
    let intact: bool = sqlx::query_scalar(
        "SELECT r.version=3 AND r.replan_count=2 AND n.status='LEASED'
          AND n.claimed_by='Ada:1' AND n.lease_epoch=$1 AND s.outcome='ACTIVE' AND s.ended_at IS NULL
          AND (SELECT count(*) FROM external_verification_jobs)=2
          AND (SELECT count(*) FROM submission_receipts WHERE operation='replan_node')=1
         FROM nodes r, nodes n JOIN contribution_sessions s USING (task_id,node_id,lease_epoch)
         WHERE r.node_id='root' AND n.node_id='new_child' AND n.parent_node_id=r.node_id",
    ).bind(lease.lease_epoch).fetch_one(pool.pool()).await.unwrap();
    assert!(intact);
    pool.close().await;
    cleanup.finish().await;
}

#[tokio::test]
async fn version_drift_after_verification_aborts_apply_without_a_receipt() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    let api = seed(&pool).await;
    pass(&api);
    let (service, _) = host(&pool, &api);
    let planner = session("planner", "Planner");
    sqlx::raw_sql(
        "CREATE FUNCTION move_target() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN UPDATE nodes SET version=2 WHERE node_id='root'; RETURN NEW; END; $$;
         CREATE TRIGGER move_after_verdict AFTER UPDATE ON external_verification_jobs
         FOR EACH ROW WHEN (OLD.pending AND NOT NEW.pending) EXECUTE FUNCTION move_target();",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let execute = |args| call_tool(&service, &planner, "replan_node", args, 100.);
    conflict(execute(plan()).await, "version changed");
    // Reservation records the pruning baseline, never a success result.
    let unchanged: bool = sqlx::query_scalar(
        "SELECT version=2 AND replan_count=0
         AND NOT EXISTS (SELECT 1 FROM submission_receipts WHERE operation <> 'replan_prune')
         AND (SELECT count(*) FROM submission_receipts WHERE operation='replan_prune' AND result_json='{}')=1
         AND (SELECT status FROM nodes WHERE node_id='branch')='LEASED'
         FROM nodes WHERE node_id='root'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert!(unchanged);

    // The failed write didn't consume the ID. An ID alone must also replay.
    let mut current = plan();
    current.as_object_mut().unwrap().remove("expected_version");
    let result = success(execute(current.clone()).await);
    assert_eq!(result["version"], 3);
    assert_eq!(success(execute(current).await), result);
    assert_eq!(api.enqueue_count(), 2);
    pool.close().await;
    cleanup.finish().await;
}

#[tokio::test]
async fn receipt_failure_rolls_back_the_graph_and_retry_reuses_the_verdict() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    let api = seed(&pool).await;
    pass(&api);
    let (service, _) = host(&pool, &api);
    let planner = session("planner", "Planner");
    let execute = |now| call_tool(&service, &planner, "replan_node", plan(), now);
    sqlx::query("ALTER TABLE submission_receipts ADD CONSTRAINT reject_plan CHECK (submission_id <> 'plan-1')")
        .execute(pool.pool()).await.unwrap();
    let failed = execute(100.).await;
    assert_eq!(failed["result"]["isError"], true, "{failed}");
    let intact: bool = sqlx::query_scalar(
        "SELECT version=1 AND replan_count=0
         AND (SELECT status FROM nodes WHERE node_id='branch')='LEASED'
         FROM nodes WHERE node_id='root'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert!(intact);
    sqlx::query("ALTER TABLE submission_receipts DROP CONSTRAINT reject_plan")
        .execute(pool.pool())
        .await
        .unwrap();
    let retried = success(execute(101.).await);
    assert_eq!(retried["version"], 2);
    assert_eq!(retried["replanned_at"], 101.);
    assert_eq!(api.enqueue_count(), 1);
    pool.close().await;
    cleanup.finish().await;
}

async fn pending_before_upgrade(pool: &PgPoolHandle, mut args: Value) -> Arc<MockTrustedApi> {
    let api = seed(pool).await;
    let (old, _) = host(pool, &api);
    let planner = session("planner", "Planner");
    // Older hosts used the same verifier key with or without operation_id.
    args.as_object_mut().unwrap().remove("operation_id");
    let waiting = call_tool(&old, &planner, "replan_node", args, 100.).await;
    assert_eq!(decode_tool_json(&waiting)["pending"], true);
    sqlx::raw_sql(
        "DELETE FROM submission_receipts WHERE operation='replan_prune';
         UPDATE external_verification_jobs SET payload_json=(payload_json::jsonb - 'affected_work')::text
             WHERE operation='replan_node'",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    pass(&api);
    api
}

async fn finish_branch(pool: &PgPoolHandle) {
    sqlx::query(
        "UPDATE nodes SET status='VERIFIED', verified_body='by trivial', contributor='Other:1',
             claimed_by=NULL, lease_expires_at=NULL WHERE node_id='branch'",
    )
    .execute(pool.pool())
    .await
    .unwrap();
}

#[tokio::test]
async fn keyed_retry_cannot_rebind_a_pre_upgrade_pruning_decision() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    let api = pending_before_upgrade(&pool, plan()).await;
    finish_branch(&pool).await;
    let planner = session("planner", "Planner");
    let (new, _) = host(&pool, &api);
    let run = |args, now| call_tool(&new, &planner, "replan_node", args, now);
    conflict(run(plan(), 101.).await, "legacy");
    conflict(run(plan(), 102.).await, "legacy");
    assert_eq!(api.enqueue_count(), 1);
    let intact: bool = sqlx::query_scalar(
        "SELECT status='VERIFIED' AND verified_body='by trivial'
         AND (SELECT version=1 FROM nodes WHERE node_id='root')
         AND NOT EXISTS (SELECT 1 FROM submission_receipts WHERE operation IN ('replan_node','replan_prune'))
         FROM nodes WHERE node_id='branch'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert!(intact);
    let mut revised = plan();
    revised["operation_id"] = json!("after-review");
    revised["keep_children"] = json!(["kept", "branch"]);
    revised["glue_proof"] = json!("by exact (And.intro kept branch).left");
    let committed = success(run(revised, 103.).await);
    assert_eq!(committed["pruned_children"], json!([]));
    assert_eq!(committed["version"], 2);
    pool.close().await;
    cleanup.finish().await;
}

#[tokio::test]
async fn keyed_retry_cannot_rebind_after_target_version_advanced() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    let mut original = plan();
    original.as_object_mut().unwrap().remove("expected_version");
    let api = pending_before_upgrade(&pool, original.clone()).await;
    let (new, _) = host(&pool, &api);
    let planner = session("planner", "Planner");
    let run = |args, now| call_tool(&new, &planner, "replan_node", args, now);

    // Another operation advances the target but keeps the other member's work.
    let mut revised = plan();
    revised["operation_id"] = json!("keep-both");
    revised["keep_children"] = json!(["kept", "branch"]);
    revised["glue_proof"] = json!("by exact (And.intro kept branch).left");
    assert_eq!(success(run(revised, 101.).await)["version"], 2);
    finish_branch(&pool).await;
    conflict(run(original, 102.).await, "legacy");
    assert_eq!(api.enqueue_count(), 2);
    let intact: bool = sqlx::query_scalar(
        "SELECT status='VERIFIED' AND verified_body='by trivial'
         AND (SELECT version=2 FROM nodes WHERE node_id='root')
         FROM nodes WHERE node_id='branch'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert!(intact);
    pool.close().await;
    cleanup.finish().await;
}

#[tokio::test]
async fn keyed_retry_cannot_rebind_after_a_leaf_was_decomposed() {
    use pm_domain::{ChildNodeSpec, CommitDecompositionRequest};

    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    let original = json!({
        "action":"execute", "node_id":"branch", "expected_version":1, "operation_id":"plan-2",
        "child_specs":[{"node_id":"replacement","statement":"0 + 1 = 1"}], "glue_proof":"by trivial"
    });
    let api = pending_before_upgrade(&pool, original.clone()).await;
    // Decomposing a leased leaf does not increment its version.
    let child = |id: &str, statement: &str| ChildNodeSpec {
        node_id: id.into(),
        statement: statement.into(),
        difficulty: "normal".into(),
        ..Default::default()
    };
    PgRepositories::new(pool.clone())
        .commit_decomposition(&CommitDecompositionRequest {
            operation: "submit_refinement".into(),
            parent_node_id: "branch".into(),
            agent_id: "Other:1".into(),
            member_key: "Other".into(),
            lease_epoch: Some(4),
            expected_version: Some(1),
            children: vec![child("left", "2 < 3"), child("right", "3 < 5")],
            glue_proof: "by trivial".into(),
            now: 100.5,
            ..Default::default()
        })
        .await
        .unwrap();
    let (new, _) = host(&pool, &api);
    let planner = session("planner", "Planner");
    conflict(
        call_tool(&new, &planner, "replan_node", original, 101.).await,
        "legacy",
    );
    assert_eq!(api.enqueue_count(), 1);
    let intact: bool = sqlx::query_scalar(
        "SELECT version=1 AND status='DECOMPOSED'
         AND (SELECT count(*)=2 FROM nodes WHERE parent_node_id='branch'
              AND node_id IN ('left','right') AND status='OPEN')
         FROM nodes WHERE node_id='branch'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert!(intact);
    pool.close().await;
    cleanup.finish().await;
}
