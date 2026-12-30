// Opt-in integration with an isolated local unified verifier and its Lean worker.
#[tokio::test]
#[cfg_attr(
    not(closure_e2e),
    ignore = "requires PostgreSQL 16 and a local lean436 verifier"
)]
async fn auto_close_through_mcp_and_lean() {
    use pm_service::verifier::{
        ExternalVerifierBridge, ExternalVerifierConfig, HttpExternalVerifier, TrustedVerifierConfig,
    };
    let (pool, cleanup) = fixture().await.unwrap();
    let api = HttpExternalVerifier::new(ExternalVerifierConfig {
        trusted: Some(TrustedVerifierConfig {
            url: std::env::var("PM_VERIFY_URL").unwrap(),
            submit_token: std::env::var("PM_VERIFY_SUBMIT_TOKEN").unwrap(),
            receipt_key: std::env::var("PM_VERIFY_RECEIPT_KEY").unwrap(),
            fallback_receipt_keys: vec![],
            pmev_receipt_keys: vec![],
            worker_id: "worker".into(),
            capability: "lean4:l1".into(),
            environment_id: "lean436".into(),
            required_modules: BTreeSet::new(),
            same_host_plans: None,
        }),
        reconcile_interval: std::time::Duration::from_secs(1),
    })
    .unwrap();
    let repo = PgRepositories::new(pool.clone());
    let bridge = Arc::new(ExternalVerifierBridge::new(repo.clone(), Arc::new(api)));
    let mut config = McpConfig::default().with_external_verifier(bridge.clone());
    config.native_decomposition = true;
    let service = McpService::new(repo, config);
    let session = prover_session();
    for (node, mut args, status, remaining) in [
        (
            "root",
            json!({
                "mode":"skeleton", "keep_hole":"h",
                "skeleton_proof":"by\n  have h : (4 = 2 + 2) ∧ True := by sorry\n  exact h.1.symm"
            }),
            "VERIFIED",
            0,
        ),
        (
            "named",
            json!({
                "mode":"refinement", "glue_proof":"by intro n; exact (allNat n).symm",
                "child_specs":[{"node_id":"conj","statement":"True ∧ True"},{"node_id":"allNat","statement":"∀ n : Nat, n + 0 = n"}]
            }),
            "VERIFIED",
            0,
        ),
        (
            "partial",
            json!({
                "mode":"refinement", "keep_child_id":"easy", "glue_proof":"by decide",
                "child_specs":[{"node_id":"easy","statement":"True ∧ True"},{"node_id":"hard","difficulty":"chore","statement":"∀ a b : Nat, a * b = b * a"}]
            }),
            "DECOMPOSED",
            1,
        ),
        // Both standalone drafts pass, but the generated helper collides
        // with an author declaration. Only the original glue can pass L1.
        (
            "fallback",
            json!({
                "mode":"refinement", "glue_proof":"by decide",
                "helpers":"theorem autoClosed'612d31 : True := by trivial",
                "child_specs":[{"node_id":"a-1","statement":"True ∧ True"},{"node_id":"a:2","statement":"1 + 1 = 2"}]
            }),
            "DECOMPOSED",
            2,
        ),
        (
            "punctuated",
            json!({
                "mode":"refinement", "keep_child_id":"child-1",
                "glue_proof":"by have _ := child_slot; have _ := child_10; rw [child_1]; decide",
                "child_specs":[
                    {"node_id":"child-1","statement":"4 = 3 + 1"},
                    {"node_id":"child:slot","statement":"True ∧ True"},
                    {"node_id":"child-10","statement":"∀ a b : Nat, a * b = b * a","difficulty":"chore"}
                ]
            }),
            "DECOMPOSED",
            1,
        ),
    ] {
        insert_task(&pool, node).await;
        insert_leased(&pool, node, node, "Ada:1", 3).await;
        sqlx::query("UPDATE tasks SET imports='[\"Init\"]' WHERE task_id=$1")
            .bind(node)
            .execute(pool.pool())
            .await
            .unwrap();
        if node == "named" {
            sqlx::query(
                "UPDATE nodes SET statement='theorem demo (n : Nat) : n = n + 0' WHERE node_id=$1",
            )
            .bind(node)
            .execute(pool.pool())
            .await
            .unwrap();
        }
        // The task fixture normally uses a placeholder statement. Freeze the
        // actual root before submitting through MCP so it can reach preflight.
        sqlx::query("UPDATE tasks SET frozen_statement=(SELECT statement FROM nodes WHERE node_id=$1) WHERE task_id=$1")
            .bind(node).execute(pool.pool()).await.unwrap();
        args["node_id"] = json!(node);
        args["agent_id"] = json!("Ada:1");
        args["lease_epoch"] = json!(3);
        args["submission_id"] = json!(format!("auto-{node}"));
        let started = std::time::Instant::now();
        let result = ok_payload(&call(&service, &session, "decompose_node", args.clone()).await);
        eprintln!("{node} {:?} {result}", started.elapsed());
        assert_eq!(result["status"], status);
        assert_eq!(result["children"].as_array().unwrap().len(), remaining);
        assert!(result["kept_claim"].is_null());
        let replay = ok_payload(&call(&service, &session, "decompose_node", args).await);
        assert_eq!(replay["replayed"], true);
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM nodes WHERE task_id=$1")
            .bind(node)
            .fetch_one(pool.pool())
            .await
            .unwrap();
        assert_eq!(count, remaining as i64 + 1);
        if remaining == 1 {
            let survivor = if node == "punctuated" {
                "child-10"
            } else {
                "hard"
            };
            let difficulty: String =
                sqlx::query_scalar("SELECT difficulty FROM nodes WHERE task_id=$1 AND node_id=$2")
                    .bind(node)
                    .bind(survivor)
                    .fetch_one(pool.pool())
                    .await
                    .unwrap();
            assert_eq!(difficulty, "normal");
        } else if remaining == 0 {
            let contributor: String =
                sqlx::query_scalar("SELECT contributor FROM nodes WHERE node_id=$1")
                    .bind(node)
                    .fetch_one(pool.pool())
                    .await
                    .unwrap();
            #[cfg(closure_e2e)]
            {
                let mut cursor = String::new();
                for _ in 0..60 {
                    bridge.reconcile_merge(&mut cursor).await.unwrap();
                    let state: String =
                        sqlx::query_scalar("SELECT status FROM tasks WHERE task_id=$1")
                            .bind(node)
                            .fetch_one(pool.pool())
                            .await
                            .unwrap();
                    if state != "ACTIVE" {
                        assert_eq!(state, "PREFLIGHT_PASSED");
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                }
                let rows: Vec<(String,String)> = sqlx::query_as(
                    "SELECT n.contributor, v.verifiable_fact FROM nodes n JOIN verifications v ON n.node_id=v.node_id
                     WHERE n.task_id=$1 AND v.tier='FULL' AND v.ok=1"
                ).bind(node).fetch_all(pool.pool()).await.unwrap();
                assert_eq!(rows.len(), 1, "missing independent preflight for {node}");
                assert_eq!(rows[0].0, contributor);
                assert!(rows[0].1.contains("internal closure closure-"));
            }
            assert_eq!(contributor, "Ada:1");
        }
    }
    pool.close().await;
    cleanup.finish().await;
}
