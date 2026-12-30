#[tokio::test]
async fn auto_close_settles_only_the_current_plan_and_keeps_the_original_receipt_key() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    let repo = PgRepositories::new(pool.clone());
    let runtime = Arc::new(RecordingRuntime::new());
    let service = service(&pool, &runtime);
    let op = "submit_refinement";
    for (number, node, closed) in [(81, "first", "easy"), (82, "second", "first")] {
        insert_task(&pool, node).await;
        insert_leased(&pool, node, node, "Ada", "Ada", 3).await;
        let id = reserve_job(&repo, number, op, node, node, "Ada", "Ada", 3, "sub", None).await;
        let job = repo.get_external_job(&id).await.unwrap().unwrap();
        let mut req = decomp_req(
            op,
            node,
            "Ada",
            "Ada",
            3,
            "sub",
            &[],
            &[],
            &job.request_digest,
        );
        req.glue_proof = "by trivial".into();
        let binding = r#"{"request_id":"inline"}"#;
        let payload = json!({"auto_close":[closed],"original":req});
        repo.replace_decomposition_plan(&job, "inline", binding, &payload.to_string(), NOW + 1.)
            .await
            .unwrap()
            .unwrap();
        let stale = repo
            .commit_decomposition_and_complete_job(&req, &id, "{}", None, NOW + 2.)
            .await
            .unwrap();
        assert!(stale.pending);
        // A second reconciler can report an enqueue error after the first
        // has already switched this same job to another formal request.
        let late = repo
            .complete_external_job(
                &id,
                &job.verifier_request_json,
                r#"{"ok":false,"execution_class":"ENV_FAULT"}"#,
                false,
                NOW + 3.,
            )
            .await
            .unwrap()
            .unwrap();
        assert!(late.pending && late.result_json.is_none());
        assert_eq!(late.verifier_request_json, binding);
        let runs: i64 = sqlx::query_scalar("SELECT count(*) FROM verifications WHERE node_id=$1")
            .bind(node)
            .fetch_one(pool.pool())
            .await
            .unwrap();
        assert_eq!(runs, 0);
        let settled = repo
            .commit_decomposition_and_complete_job(&req, &id, binding, None, NOW + 10.)
            .await
            .unwrap();
        assert!(!settled.pending);
        let status = query_status(
            &service,
            &prover_session("Ada"),
            sub_args(op, node, 3, "sub"),
        )
        .await;
        if node == "second" {
            assert_eq!(status["status"], "failed", "{status}");
            let state: String =
                sqlx::query_scalar("SELECT status FROM nodes WHERE node_id='second'")
                    .fetch_one(pool.pool())
                    .await
                    .unwrap();
            assert_eq!(state, "LEASED");
            continue;
        }
        assert_eq!(status["result"]["status"], "VERIFIED", "{status}");
        assert_eq!(status["result"]["children"], json!([]));
        let row: (String,String,i32,String,i64) = sqlx::query_as(
            "SELECT n.verified_body,s.outcome,t.merge_version,v.tier,(SELECT count(*) FROM nodes)
             FROM nodes n JOIN contribution_sessions s USING(node_id,task_id)
             JOIN tasks t USING(task_id) JOIN verifications v USING(node_id) WHERE n.node_id='first'"
        ).fetch_one(pool.pool()).await.unwrap();
        assert_eq!(
            row,
            ("by trivial".into(), "VERIFIED".into(), 1, "L1".into(), 1)
        );
    }
    pool.close().await;
    cleanup.finish().await;
}
