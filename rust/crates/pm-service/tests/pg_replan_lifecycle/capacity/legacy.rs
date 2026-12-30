//! A task already promoted to Lake must not lose module isolation during a reduction.
use super::*;
use pm_domain::MultiMergeExportFrame;
use pm_service::verifier::reconciler::MergeSweep;

const OLD_HELPER: &str = "private theorem localFact : True := by trivial";
const OLD_BODY: &str = "by exact localFact";
const ROOT_GLUE: &str = "by exact (And.intro a b).left";

async fn seed_legacy(pool: &PgPoolHandle) {
    seed_budget(pool).await;
    let extra = OLD_HELPER.len() + OLD_BODY.len() + ROOT_GLUE.len() - 2 * "by trivial".len();
    sqlx::raw_sql(
        "UPDATE nodes SET status='PRUNED' WHERE node_id='open_leaf';
         UPDATE tasks SET merge_version=1, imports='[\"Init\"]', allowed_imports='[\"Init\"]' WHERE task_id='t'",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    sqlx::query("UPDATE nodes SET verified_helpers=$1, verified_body=$2 WHERE node_id='a_ok'")
        .bind(OLD_HELPER)
        .bind(OLD_BODY)
        .execute(pool.pool())
        .await
        .unwrap();
    sqlx::query(
        "UPDATE nodes SET glue_proof=$1, glue_helpers='-- ' || repeat('p',$2)
         WHERE node_id='root'",
    )
    .bind(ROOT_GLUE)
    .bind(i32::try_from(2_079_920 - extra - 3).unwrap())
    .execute(pool.pool())
    .await
    .unwrap();
}

#[tokio::test]
async fn already_promoted_legacy_helper_still_routes_after_a_and_b() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    seed_legacy(&pool).await;
    let api = Arc::new(MockTrustedApi::passing());
    let (service, bridge) = host(&pool, &api);
    let repo = PgRepositories::new(pool.clone());
    let planner = session("planner", "Planner");
    // Start with a genuine automatic promotion, before any replanning.
    assert_eq!(
        bridge.reconcile_merge(&mut String::new()).await.unwrap(),
        MergeSweep::Idle
    );
    let mut used = 2_200_000usize;
    assert_eq!(
        repo.lean_fragment_usage("t").await.unwrap(),
        Some((used, "multi_file".into()))
    );
    for (i, node) in ["a", "b"].into_iter().enumerate() {
        let result = ok(&call_tool(
            &service,
            &planner,
            "replan_node",
            replacement(node, ""),
            100.0 + i as f64,
        )
        .await);
        assert_eq!(result["version"], 2);
        assert_eq!(result["pruned_children"], json!([]));
        used -= 60_000;
        assert_eq!(
            repo.lean_fragment_usage("t").await.unwrap(),
            Some((used, "multi_file".into()))
        );
    }
    assert!(repo.next_merge_task("").await.unwrap().is_none());
    let overview = ok(&call_tool(
        &service,
        &planner,
        "inspect_task",
        json!({"view":"overview","task_id":"t"}),
        103.,
    )
    .await);
    let capacity = &overview["merge_capacity"];
    assert!(capacity["estimated_source_bytes"].as_u64().unwrap() < 2_097_152);
    assert_eq!(capacity["effective_merge_mode"], "multi_file");
    assert_eq!(capacity["single_file_recovery"], false);
    assert_eq!(api.enqueue_count(), 2);
    let version = 3;
    let unpublished: bool = sqlx::query_scalar(
        "SELECT NOT single_file_recovery AND merged_source IS NULL
         AND merged_manifest_json IS NULL AND merge_error IS NULL
         AND NOT EXISTS (SELECT 1 FROM verifications WHERE tier='FULL')
         FROM tasks WHERE task_id='t' AND merge_version=$1",
    )
    .bind(version)
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert!(unpublished);
    let pending = repo.list_pending_multi_merge_tasks().await.unwrap();
    assert_eq!(pending.len(), 1);
    let queued = &pending[0];
    assert_eq!(queued.task_id, "t");
    assert_eq!(queued.merge_version, version);
    assert_eq!(queued.status, "ACTIVE");
    assert_eq!(queued.node_count, 5);
    assert_eq!(queued.estimated_bytes, 2_080_000);

    let mut rx = repo
        .stream_multi_merge_export("t", Some(version))
        .await
        .unwrap();
    let Some(Ok(MultiMergeExportFrame::Header(header))) = rx.recv().await else {
        panic!("missing multi-file header");
    };
    assert_eq!(header.merge_version, version);
    let mut seen = BTreeSet::new();
    while let Some(frame) = rx.recv().await {
        let MultiMergeExportFrame::Node(node) = frame.unwrap() else {
            panic!("duplicate multi-file header");
        };
        if node.id == "a_ok" {
            assert_eq!(node.helpers, OLD_HELPER);
            assert_eq!(node.body.as_deref(), Some(OLD_BODY));
        }
        assert!(seen.insert(node.id));
    }
    assert_eq!(seen.len(), 5);
    assert!(seen.contains("a_ok"));
    pool.close().await;
    cleanup.finish().await;
}

#[tokio::test]
async fn promoted_replans_allow_equal_and_growing_replacements() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    seed_legacy(&pool).await;
    let api = Arc::new(MockTrustedApi::passing());
    let (service, bridge) = host(&pool, &api);
    let repo = PgRepositories::new(pool.clone());
    let planner = session("planner", "Planner");
    let preview = |id: &str, size: usize| {
        let args = json!({"view":"overview","task_id":"t","node_id":id,
            "capacity_preview":{"keep_children":[format!("{id}_ok")],
                "glue_proof_bytes":13,"glue_helpers_bytes":size}});
        call_tool(&service, &planner, "inspect_task", args, 100.)
    };
    // Estimated multi-file routing alone must not relax a single-file budget.
    let before = ok(&preview("a", 60_000).await);
    assert_eq!(before["submission_capacity"]["merge_mode"], "single_file");
    assert_eq!(
        before["nodes"][0]["projection"]["replan_budget_allowed"],
        false
    );
    assert_eq!(
        bridge.reconcile_merge(&mut String::new()).await.unwrap(),
        MergeSweep::Idle
    );
    for (id, extra) in [("a", 0usize), ("b", 1)] {
        let helper = format!("-- {}", "p".repeat(59_997 + extra));
        let view = ok(&preview(id, helper.len()).await);
        assert_eq!(view["submission_capacity"]["merge_mode"], "multi_file");
        assert_eq!(view["single_file_recovery"], false);
        let projection = &view["nodes"][0]["projection"];
        assert_eq!(projection["fits_single_file_budget"], false);
        let result = ok(&call_tool(
            &service,
            &planner,
            "replan_node",
            replacement(id, &helper),
            101. + extra as f64,
        )
        .await);
        assert_eq!(projection["replan_budget_allowed"], true);
        let projected = 2_200_000 + extra;
        assert_eq!(projection["projected_bytes"], projected);
        assert_eq!(result["replan_budget"]["current_bytes"], 2_200_000);
        assert_eq!(result["replan_budget"]["projected_bytes"], projected);
        assert_eq!(
            repo.lean_fragment_usage("t").await.unwrap(),
            Some((projected, "multi_file".into()))
        );
    }
    assert_eq!(api.enqueue_count(), 2);
    pool.close().await;
    cleanup.finish().await;
}
