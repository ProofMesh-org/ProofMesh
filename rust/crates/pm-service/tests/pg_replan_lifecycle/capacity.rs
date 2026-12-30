//! Regression for #1323. Actual PostgreSQL locks, mock trusted Lean transport.
use super::*;

async fn seed_budget(pool: &PgPoolHandle) {
    sqlx::raw_sql(
        "INSERT INTO tasks(task_id, module_name, frozen_statement, imports, backend, owner_planner)
         VALUES ('t', 'Demo.Capacity', 'True', '[]', 'lean', 'Planner');
         INSERT INTO nodes(task_id, node_id, parent_node_id, status, statement, imports, glue_proof, verified_body) VALUES
         ('t','root',NULL,'DECOMPOSED','True','[]','by trivial',NULL),
         ('t','a','root','DECOMPOSED','True','[]','by exact a_ok',NULL),
         ('t','b','root','DECOMPOSED','True','[]','by exact b_ok',NULL),
         ('t','a_ok','a','VERIFIED','True','[]',NULL,'by trivial'),
         ('t','b_ok','b','VERIFIED','True','[]',NULL,'by trivial'),
         ('t','open_leaf','root','OPEN','True','[]',NULL,NULL);
         UPDATE nodes SET glue_helpers = '-- ' || repeat('字',19999) WHERE node_id IN ('a','b');"
    ).execute(pool.pool()).await.unwrap();
    let repo = PgRepositories::new(pool.clone());
    let (base, _) = repo.lean_fragment_usage("t").await.unwrap().unwrap();
    sqlx::query("UPDATE nodes SET glue_helpers = '-- ' || repeat('p',$1) WHERE node_id='root'")
        .bind((2_200_000 - base - 3) as i32)
        .execute(pool.pool())
        .await
        .unwrap();
    assert_eq!(
        repo.lean_fragment_usage("t").await.unwrap(),
        Some((2_200_000, "single_file".into()))
    );
}

fn ok(resp: &Value) -> Value {
    assert_eq!(resp["result"]["isError"], false, "{resp}");
    decode_tool_json(resp)
}

#[tokio::test]
async fn capacity_warns_before_work_and_distinguishes_the_single_file_limit() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    seed_budget(&pool).await;
    let api = Arc::new(MockTrustedApi::passing());
    let config = catalog_config(&PgRepositories::new(pool.clone())).await;
    let (service, _) = host_with_config(&pool, &api, config);
    let planner = session("planner", "Planner");
    let prover = session("prover", "Ada");
    let listing = ok(&call_tool(
        &service,
        &prover,
        "list_work",
        json!({"view":"open_nodes","task_id":"t"}),
        100.0,
    )
    .await);
    let capacity = &listing["submission_capacity"];
    assert_eq!(capacity["used_bytes"], 2_200_000);
    assert_eq!(capacity["over_by_bytes"], 102_848);
    assert_eq!(capacity["limit_bytes"], 2_097_152);
    assert_eq!(capacity["merge_mode"], "single_file");
    assert_eq!(capacity["advisory_only"], true);
    assert!(capacity["warning"].as_str().unwrap().contains("multi_file"));
    let claim = ok(&call_tool(
        &service,
        &prover,
        "claim_node",
        json!({"node_id":"open_leaf","agent_id":"Ada:1","model_id":"gpt-6.2-astra"}),
        101.0,
    )
    .await);
    assert_eq!(&claim["submission_capacity"], capacity);
    let args = json!({"view":"overview","task_id":"t","node_id":"a",
        "capacity_preview":{"keep_children":["a_ok"],"glue_proof_bytes":13}});
    let denied = call_tool(&service, &prover, "inspect_task", args.clone(), 103.0).await;
    assert_eq!(denied["error"]["code"], -32003, "{denied}");
    let preview = ok(&call_tool(&service, &planner, "inspect_task", args, 104.0).await);
    assert_eq!(&preview["submission_capacity"], capacity);
    let row = &preview["nodes"][0];
    assert_eq!(row["body_bytes"], 13);
    assert_eq!(row["helper_bytes"], 60_000);
    assert_eq!(row["kept_bytes"], 14);
    assert_eq!(row["statement_bytes"], 4);
    assert_eq!(row["projection"]["before_bytes"], 2_200_000);
    assert_eq!(row["projection"]["projected_bytes"], 2_140_000);
    assert_eq!(row["projection"]["fits_single_file_budget"], false);
    assert_eq!(row["projection"]["replan_budget_allowed"], true);
    assert!(!preview.to_string().contains("by exact"));
    assert_eq!(api.enqueue_count(), 0);

    // A capacity preview is advisory. Check both sides of the 2 MiB boundary,
    // including the declarations supplied with a proposed replacement.
    sqlx::query("UPDATE nodes SET glue_helpers=left(glue_helpers,-102848) WHERE node_id='root'")
        .execute(pool.pool())
        .await
        .unwrap();
    for (n, fits) in [(60_000, true), (60_001, false)] {
        let args = json!({"view":"overview","task_id":"t","node_id":"a",
            "capacity_preview":{"keep_children":["a_ok"],"glue_proof_bytes":13,
                "new_child_statement_bytes":n}});
        let view = ok(&call_tool(&service, &planner, "inspect_task", args, 105.0).await);
        let p = &view["nodes"][0]["projection"];
        assert_eq!(p["fits_single_file_budget"], fits);
        assert_eq!(p["replan_budget_allowed"], fits);
        assert_eq!(p["projected_bytes"], 2_097_152 - 60_000 + n);
    }
    assert_eq!(api.enqueue_count(), 0);
    let unchanged: bool = sqlx::query_scalar(
        "SELECT version=1 AND replan_count=0
        AND NOT EXISTS (SELECT 1 FROM external_verification_jobs) FROM nodes WHERE node_id='a'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert!(unchanged);
    // At exactly 2 MiB of stored fragments this small leaf must still enqueue.
    let queued = ok(&call_tool(
        &service,
        &prover,
        "submit_proof",
        json!({"node_id":"open_leaf","agent_id":"Ada:1","lease_epoch":claim["lease_epoch"],
               "submission_id":"capacity-check","proof_body":"by trivial"}),
        106.0,
    )
    .await);
    assert_eq!(queued["status"], "QUEUED");
    assert_eq!(api.enqueue_count(), 1);
    pool.close().await;
    cleanup.finish().await;
}

#[tokio::test]
async fn capacity_preview_protects_shared_branches_and_transitive_keeps() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    seed_budget(&pool).await;
    sqlx::raw_sql(r#"
        UPDATE tasks SET merge_mode='multi_file' WHERE task_id='t';
        INSERT INTO nodes(task_id,node_id,parent_node_id,status,statement,imports,verified_body,verified_helpers)
        VALUES ('t','c','a','VERIFIED','True','[]','by trivial','-- 字'),
               ('t','gone','a','PRUNED','True','[]','by trivial',repeat('p',50000));
        INSERT INTO node_edges(task_id,parent_id,child_id) VALUES ('t','b','a_ok');
        UPDATE nodes SET depends_on='["c"]' WHERE node_id='a_ok';
        UPDATE nodes SET depends_on='["a_ok"]' WHERE node_id='b';
    "#).execute(pool.pool()).await.unwrap();
    let api = Arc::new(MockTrustedApi::passing());
    let (service, _) = host(&pool, &api);
    let planner = session("planner", "Planner");
    let inspect = |args: Value| call_tool(&service, &planner, "inspect_task", args, 110.0);
    let mut args = json!({"view":"overview","task_id":"t","capacity_preview":{},"limit":2});
    let page = ok(&inspect(args.clone()).await);
    assert_eq!(page["nodes"].as_array().unwrap().len(), 2);
    assert_eq!(page["active_nodes"], 7);
    assert_eq!(page["submission_capacity"]["used_bytes"], 2_200_020);
    assert_eq!(page["submission_capacity"]["merge_mode"], "multi_file");
    assert_eq!(
        PgRepositories::new(pool.clone())
            .lean_fragment_usage("t")
            .await
            .unwrap(),
        Some((2_200_020, "multi_file".into()))
    );
    args["node_id"] = json!("a");
    args["capacity_preview"] = json!({"glue_proof_bytes":13});
    let view = ok(&inspect(args.clone()).await);
    let a = &view["nodes"][0];
    assert_eq!(a["additional_keep_children"], json!(["a_ok", "c"]));
    assert_eq!(a["pinned_branch_bytes"], 34);
    assert_eq!(a["max_reclaimable_bytes"], 60_013);
    assert_eq!(a["affected_verified_ids"], json!([]));
    assert!(a.get("projection").is_none());
    args["capacity_preview"]["keep_children"] = json!(["a_ok"]);
    let partial = ok(&inspect(args.clone()).await);
    assert_eq!(
        partial["nodes"][0]["additional_keep_children"],
        json!(["c"])
    );
    args["capacity_preview"]["keep_children"] = json!(["a_ok", "c"]);
    let valid = ok(&inspect(args.clone()).await);
    let kept = &valid["nodes"][0];
    assert_eq!(kept["kept_bytes"], 34);
    assert_eq!(kept["projection"]["projected_bytes"], 2_140_020);
    args["node_id"] = json!("b");
    args["capacity_preview"] = json!({});
    let view = ok(&inspect(args.clone()).await);
    let b = &view["nodes"][0];
    assert_eq!(b["external_reference_bytes"], 14); // same child by both edge types
    assert_eq!(b["affected_verified_ids"], json!(["b_ok"]));
    assert_eq!(b["cross_link_count"], 2);
    for invalid in [
        json!({"keep_children":["a_ok"]}),
        json!({"glue_proof_bytes":-1}),
        json!({"glue_proof":"by trivial"}),
        json!(true),
    ] {
        args["capacity_preview"] = invalid;
        let err = inspect(args.clone()).await;
        assert_eq!(err["result"]["isError"], true, "{err}");
    }
    assert_eq!(api.enqueue_count(), 0);
    pool.close().await;
    cleanup.finish().await;
}

fn replacement(id: &str, helpers: &str) -> Value {
    json!({
        "node_id":id, "keep_children":[format!("{id}_ok")],
        "glue_proof":format!("by exact {id}_ok"), "glue_helpers":helpers,
    })
}

#[tokio::test]
async fn over_limit_recovery_requires_strict_reductions_until_single_file_fits() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    seed_budget(&pool).await;
    // An external edge pins a_ok. Keeping it must not double charge it or
    // count it as freed. Make the graph terminal so merge can run after A.
    sqlx::raw_sql(
        "INSERT INTO node_edges(task_id,parent_id,child_id) VALUES ('t','b','a_ok');
        UPDATE nodes SET status='PRUNED' WHERE node_id='open_leaf'",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let api = Arc::new(MockTrustedApi::passing());
    let (service, bridge) = host(&pool, &api);
    let planner = session("planner", "Planner");
    let repo = PgRepositories::new(pool.clone());
    let execute = |args| call_tool(&service, &planner, "replan_node", args, 100.);
    for extra in [0, 1] {
        let helper = format!("-- {}{}", "字".repeat(19_999), "x".repeat(extra));
        let rejected = execute(replacement("a", &helper)).await;
        assert_eq!(rejected["result"]["isError"], true, "{rejected}");
        let err = decode_tool_json(&rejected);
        assert_eq!(err["error_code"], "REPLAN_SOURCE_BUDGET_EXCEEDED");
        assert_eq!(err["current_bytes"], 2_200_000);
        assert_eq!(err["projected_bytes"], 2_200_000 + extra);
        assert_eq!(err["limit_bytes"], 2_097_152);
        assert!(err["error"].as_str().unwrap().contains("strictly reduce"));
    }
    let mut prune = replacement("a", "");
    prune["keep_children"] = json!([]);
    prune["child_specs"] = json!([{"node_id":"unused","statement":"True"}]);
    let denied = execute(prune).await;
    assert!(
        denied["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("shared"),
        "{denied}"
    );
    assert_eq!(api.enqueue_count(), 0);
    let jobs: i64 = sqlx::query_scalar("SELECT count(*) FROM external_verification_jobs")
        .fetch_one(pool.pool())
        .await
        .unwrap();
    assert_eq!(jobs, 0);

    // A proposal verifies the glue but must leave the graph untouched
    // until an independent planner verifies it again and applies it.
    let mut proposal = replacement("a", "");
    proposal["action"] = json!("propose");
    proposal["rationale"] = json!("remove redundant helpers and retain the shared proof");
    let proposed = ok(&call_tool(
        &service,
        &session("prover", "Ada"),
        "replan_node",
        proposal,
        101.,
    )
    .await);
    assert_eq!(
        repo.lean_fragment_usage("t").await.unwrap().unwrap().0,
        2_200_000
    );
    let first = PlannerWriteService::new(repo.clone())
        .with_external_verifier(bridge)
        .approve_replan_proposal(
            &PlannerActor {
                role: "planner".into(),
                member_id: Some("Planner".into()),
            },
            Some("t"),
            proposed["proposal_id"].as_str().unwrap(),
            "",
            102.,
        )
        .await
        .unwrap();
    assert_eq!(first["proposal_status"], "APPROVED");
    assert_eq!(first["version"], 2);
    assert_eq!(first["replan_budget"]["projected_bytes"], 2_140_000);
    assert_eq!(
        repo.lean_fragment_usage("t").await.unwrap().unwrap().0,
        2_140_000
    );
    let task = repo.next_merge_task("").await.unwrap().unwrap();
    assert!(!repo
        .promote_task_to_multi_file("t", task.merge_version)
        .await
        .unwrap());
    let state: (String, String, bool) = sqlx::query_as(
        "SELECT status,merge_mode,merged_source IS NULL FROM tasks WHERE task_id='t'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(state, ("MERGE_FAILED".into(), "single_file".into(), true));

    // Direct planner execution uses the same checks as approval.
    let second = ok(&execute(replacement("b", "")).await);
    assert_eq!(second["replan_budget"]["current_bytes"], 2_140_000);
    assert_eq!(second["replan_budget"]["projected_bytes"], 2_080_000);
    assert_eq!(
        repo.lean_fragment_usage("t").await.unwrap().unwrap().0,
        2_080_000
    );
    assert_eq!(api.enqueue_count(), 3);
    // At normal size again, a small increase is accepted. New child
    // declarations also count toward the limit.
    let helper = format!("-- {}", "x".repeat(17_152 - 3));
    let mut too_big = replacement("a", &helper);
    too_big["child_specs"] = json!([{"node_id":"new_child","statement":"True"}]);
    let denied = decode_tool_json(&execute(too_big).await);
    assert_eq!(denied["projected_bytes"], 2_097_156);
    assert_eq!(api.enqueue_count(), 3);
    let exact = ok(&execute(replacement("a", &helper)).await);
    assert_eq!(exact["replan_budget"]["projected_bytes"], 2_097_152);
    assert_eq!(api.enqueue_count(), 4);
    pool.close().await;
    cleanup.finish().await;
}

#[tokio::test]
async fn approval_rechecks_budget_after_leaf_completion_during_missing_status_probe() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    seed_budget(&pool).await;
    // An equal replacement is admissible at the limit. The unrelated open
    // leaf contributes no bytes until its proof is committed.
    sqlx::raw_sql(
        "UPDATE nodes SET glue_helpers='' WHERE node_id='a';
         UPDATE nodes SET glue_helpers=left(glue_helpers,-42848) WHERE node_id='root'",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let repo = PgRepositories::new(pool.clone());
    assert_eq!(
        repo.lean_fragment_usage("t").await.unwrap().unwrap().0,
        2_097_152
    );
    let (service, _) = host(&pool, &Arc::new(MockTrustedApi::passing()));
    let mut proposal = replacement("a", "");
    proposal["action"] = json!("propose");
    proposal["rationale"] = json!("retain the same child and glue");
    let proposed = ok(&call_tool(
        &service,
        &session("prover", "Ada"),
        "replan_node",
        proposal,
        98.,
    )
    .await);
    let id = proposed["proposal_id"].as_str().unwrap();
    let api = Arc::new(MockTrustedApi {
        probe_barrier: Some(tokio::sync::Barrier::new(2)),
        ..MockTrustedApi::passing()
    });
    let planner = PlannerWriteService::new(repo.clone()).with_external_verifier(Arc::new(
        ExternalVerifierBridge::new(repo.clone(), api.clone()),
    ));
    let reviewer = PlannerActor {
        role: "planner".into(),
        member_id: Some("Planner".into()),
    };
    let finish_leaf = async {
        let barrier = api.probe_barrier.as_ref().unwrap();
        barrier.wait().await;
        task_status::claim_and_verify(&repo, "open_leaf").await;
        barrier.wait().await;
    };
    let (result, ()) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(
            planner.approve_replan_proposal(&reviewer, Some("t"), id, "", 99.),
            finish_leaf
        )
    })
    .await
    .expect("approval should probe after preflight");
    assert_eq!(
        api.enqueue_count(),
        0,
        "approval enqueued after the task grew"
    );
    let DomainError::Conflict(reason) = result.unwrap_err() else {
        panic!("expected a budget conflict")
    };
    let error: Value = serde_json::from_str(&reason).unwrap();
    assert_eq!(error["error_code"], "REPLAN_SOURCE_BUDGET_EXCEEDED");
    assert_eq!(error["current_bytes"], 2_097_166);
    assert_eq!(error["projected_bytes"], 2_097_166);
    let state: (String, i32, i32) = sqlx::query_as(
        "SELECT p.status,n.version,n.replan_count FROM replan_proposals p
         JOIN nodes n ON n.node_id=p.target_node_id WHERE p.proposal_id=$1",
    )
    .bind(id)
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(state, ("PENDING".into(), 1, 0));
    pool.close().await;
    cleanup.finish().await;
}

#[path = "capacity/legacy.rs"]
mod legacy;
#[path = "capacity/race_prune.rs"]
mod race_prune;
#[path = "capacity/recovery.rs"]
mod recovery;
