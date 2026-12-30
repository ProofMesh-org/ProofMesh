#[tokio::test]
async fn assembled_source_over_2mib_auto_promotes_and_settles_via_multi_merge_service() {
    let Some((admin, pool, schema)) = merge_fixture().await else {
        return;
    };
    let repo = PgRepositories::new(pool.clone());
    // Replace default small task with a 3-node task (~2.2 MiB total, well under
    // the 16 MiB read budget but above the 2 MiB single-file verifier limit).
    sqlx::query("DELETE FROM nodes WHERE task_id = 'L-test'")
        .execute(pool.pool())
        .await
        .unwrap();
    sqlx::query("DELETE FROM tasks WHERE task_id = 'L-test'")
        .execute(pool.pool())
        .await
        .unwrap();
    let pad_body = format!("by\n  -- {}\n  trivial", "a".repeat(1_150_000));
    sqlx::query(
        "INSERT INTO tasks(task_id, module_name, frozen_statement, imports, allowed_imports, backend, merge_version)
         VALUES ('L-big', 'Demo.Big', 'theorem big_root : True', '[\"Init\"]', '[\"Init\"]', 'lean', 1)",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO nodes(task_id, node_id, parent_node_id, status, statement, imports, glue_proof)
         VALUES ('L-big', 'big-root', NULL, 'DECOMPOSED', 'theorem big_root : True', '[\"Init\"]', 'by exact child_a')",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    for child in ["child_a", "child_b"] {
        sqlx::query(
            "INSERT INTO nodes(task_id, node_id, parent_node_id, status, statement, imports, verified_body)
             VALUES ('L-big', $1, 'big-root', 'VERIFIED', 'True', '[\"Init\"]', $2)",
        )
        .bind(child)
        .bind(&pad_body)
        .execute(pool.pool())
        .await
        .unwrap();
    }

    // 1. Single-file merge sees > 2 MiB assembled source and auto-promotes to multi_file.
    let verifier = Arc::new(Verifier::default());
    let metrics = Arc::new(pm_service::metrics::LeanImportMetrics::default());
    let bridge = ExternalVerifierBridge::new(repo.clone(), verifier.clone())
        .with_import_metrics(metrics.clone());
    let mut cursor = String::new();
    bridge.reconcile_merge(&mut cursor).await.unwrap();
    assert_eq!(verifier.2.load(Ordering::SeqCst), 0);
    let (status, mode, merged_src, merge_err): (String, String, Option<String>, Option<String>) =
        sqlx::query_as(
            "SELECT status, merge_mode, merged_source, merge_error FROM tasks WHERE task_id = 'L-big'",
        )
        .fetch_one(pool.pool())
        .await
        .unwrap();
    assert_eq!(status, "ACTIVE");
    assert_eq!(mode, MERGE_MODE_MULTI_FILE);
    assert!(merged_src.is_none());
    assert!(merge_err.is_none());
    assert!(repo.next_merge_task("").await.unwrap().is_none());

    // 2. MultiMergeService lists the promoted task and streams its export frames.
    let primary_key = "multi-merge-primary-key-0123456789abcdef";
    let fallback_key = "multi-merge-fallback-key-fedcba9876543210";
    let svc = MultiMergeService::new(
        Arc::new(repo.clone()),
        MultiMergeConfig {
            auth_token: "multi-merge-bearer-token-0123456789abcdef".into(),
            receipt_key: primary_key.into(),
            fallback_receipt_keys: vec![fallback_key.into()],
        },
    )
    .with_import_metrics(metrics.clone());
    let check_samples = |expected: u64| {
        let mut body = String::new();
        metrics.append_metrics(&mut body);
        assert!(body.contains(&format!(
            "proofmesh_rust_lean_imports_total{{path=\"multi_file\",profile=\"stdlib_only\"}} {expected}\n"
        )));
        assert!(body
            .lines()
            .filter(|line| line.contains("path=\"single_file\""))
            .all(|line| line.ends_with(" 0")));
    };
    let pending = svc.list_pending_tasks().await.unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].task_id, "L-big");
    assert_eq!(pending[0].merge_version, 1);
    assert_eq!(pending[0].node_count, 3);

    let mut rx = svc.export_task_stream("L-big", Some(1)).await.unwrap();
    let mut header = None;
    let mut nodes = Vec::new();
    while let Some(frame) = rx.recv().await {
        match frame.unwrap() {
            MultiMergeExportFrame::Header(h) => header = Some(h),
            MultiMergeExportFrame::Node(n) => nodes.push(n),
        }
    }
    let header = header.expect("header frame");
    assert_eq!(nodes.len(), 3);

    // 3. Compute the exact deterministic manifest digest from the streamed frames.
    let plan = MultiFileTaskPlan::from_header(&header).unwrap();
    let topo: Vec<MultiMergeTopologyNode> = nodes
        .iter()
        .map(|n| MultiMergeTopologyNode {
            id: n.id.clone(),
            seq: n.seq,
            root: n.root,
            statement: n.statement.clone(),
            imports: n.imports.clone(),
            deps: n.deps.clone(),
            children: n.children.clone(),
            decomposed: n.decomposed,
            has_body: n.body.is_some(),
        })
        .collect();
    let validated = validate_and_order_topology(&topo, &header.frozen_statement).unwrap();
    let mut builder = MultiFileManifestBuilder::new(plan.clone());
    if let Some(shared) = render_shared_module(&plan).unwrap() {
        builder.push_auxiliary(&shared);
    }
    let contract_file = render_contract_module(&plan).unwrap();
    builder.push_auxiliary(&contract_file);
    for node in &nodes {
        let rendered = render_node_module(&plan, node, &validated.seq_by_id).unwrap();
        builder.push_node(&node.id, node.seq, &rendered);
    }
    let root_file =
        render_root_module(&plan, validated.root_seq, &validated.root_statement).unwrap();
    builder.push_auxiliary(&root_file);
    let audit_file = render_audit_module(&plan).unwrap();
    builder.push_auxiliary(&audit_file);
    let summary = builder.finish();
    let manifest_sha256 = summary.manifest_sha256.clone();

    let base_receipt = MultiMergeReceiptPayload {
        schema_version: 1,
        task_id: "L-big".into(),
        merge_version: 1,
        module_name: "Demo.Big".into(),
        frozen_statement_sha256: plan.frozen_statement_sha256.clone(),
        manifest_sha256: manifest_sha256.clone(),
        node_count: summary.node_count,
        total_source_bytes: summary.total_source_bytes,
        outcome: "passed".into(),
        failure_class: None,
        axioms: vec!["propext".into()],
        toolchain: "leanprover/lean4:v4.36.0".into(),
        baseline_manifest_sha256: "c".repeat(64),
        worker_id: "xupt-lake-01".into(),
        elapsed_ms: 12_500,
        detail: None,
        artifact_uri: None,
    };

    // 4. Negative security checks before valid settle.
    let bad_mac =
        sign_multi_merge_receipt(&base_receipt, "wrong-key-0123456789abcdef0123456789").unwrap();
    assert!(matches!(
        svc.settle_task("L-big", bad_mac).await,
        Err(DomainError::Unauthorized(_))
    ));

    let mut tampered = base_receipt.clone();
    tampered.manifest_sha256 = "0".repeat(64);
    let tampered_signed = sign_multi_merge_receipt(&tampered, primary_key).unwrap();
    assert!(matches!(
        svc.settle_task("L-big", tampered_signed).await,
        Err(DomainError::Conflict(_))
    ));

    let mut stale_ver = base_receipt.clone();
    stale_ver.merge_version = 2;
    let stale_signed = sign_multi_merge_receipt(&stale_ver, primary_key).unwrap();
    assert!(matches!(
        svc.settle_task("L-big", stale_signed).await,
        Err(DomainError::Conflict(_))
    ));

    let mut bad_axiom = base_receipt.clone();
    bad_axiom.axioms = vec!["sorryAx".into()];
    let bad_axiom_signed = sign_multi_merge_receipt(&bad_axiom, primary_key).unwrap();
    assert!(matches!(
        svc.settle_task("L-big", bad_axiom_signed).await,
        Err(DomainError::BadRequest(_))
    ));

    let mut infra = base_receipt.clone();
    infra.outcome = "infra_fault".into();
    infra.failure_class = Some("timeout".into());
    infra.axioms.clear();
    let infra_signed = sign_multi_merge_receipt(&infra, primary_key).unwrap();
    let infra_resp = svc.settle_task("L-big", infra_signed).await.unwrap();
    assert!(!infra_resp.applied);
    assert_eq!(infra_resp.status, "ACTIVE");
    check_samples(0);

    // 5. Valid passed receipt (signed with fallback key to verify rotation) settles atomically.
    let valid_signed = sign_multi_merge_receipt(&base_receipt, fallback_key).unwrap();
    let settled = svc
        .settle_task("L-big", valid_signed.clone())
        .await
        .unwrap();
    assert!(settled.ok);
    assert!(settled.applied);
    assert_eq!(settled.status, "PREFLIGHT_PASSED");
    assert_eq!(settled.manifest_sha256, manifest_sha256);
    assert!(
        !svc.settle_task("L-big", valid_signed)
            .await
            .unwrap()
            .applied
    );
    check_samples(3);

    let (final_status, final_src, final_manifest): (String, Option<String>, Option<String>) =
        sqlx::query_as(
            "SELECT status, merged_source, merged_manifest_json FROM tasks WHERE task_id = 'L-big'",
        )
        .fetch_one(pool.pool())
        .await
        .unwrap();
    assert_eq!(final_status, "PREFLIGHT_PASSED");
    assert!(final_src.is_none());
    let manifest_val: serde_json::Value =
        serde_json::from_str(final_manifest.as_deref().unwrap()).unwrap();
    assert_eq!(manifest_val["manifest_sha256"], manifest_sha256);
    assert_eq!(manifest_val["worker_id"], "xupt-lake-01");

    let audit_row: (String, i32, i32) = sqlx::query_as(
        "SELECT verifiable_fact, ok, compiler_checked FROM verifications WHERE node_id = 'big-root' LIMIT 1",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert!(audit_row.0.contains("xupt-lake-01"), "{}", audit_row.0);
    assert!(audit_row.0.contains(&manifest_sha256), "{}", audit_row.0);
    assert_eq!((audit_row.1, audit_row.2), (1, 1));
    assert!(svc.list_pending_tasks().await.unwrap().is_empty());

    // 6. Proof rejection on a multi_file task transitions it to MERGE_FAILED with merge_error.
    sqlx::query(
        "UPDATE tasks SET status='ACTIVE', merge_version=2, merged_manifest_json=NULL, merge_error=NULL WHERE task_id='L-big'",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let mut header_v2 = header.clone();
    header_v2.merge_version = 2;
    let plan_v2 = MultiFileTaskPlan::from_header(&header_v2).unwrap();
    let mut builder_v2 = MultiFileManifestBuilder::new(plan_v2.clone());
    if let Some(shared) = render_shared_module(&plan_v2).unwrap() {
        builder_v2.push_auxiliary(&shared);
    }
    builder_v2.push_auxiliary(&render_contract_module(&plan_v2).unwrap());
    for node in &nodes {
        let rendered = render_node_module(&plan_v2, node, &validated.seq_by_id).unwrap();
        builder_v2.push_node(&node.id, node.seq, &rendered);
    }
    builder_v2.push_auxiliary(
        &render_root_module(&plan_v2, validated.root_seq, &validated.root_statement).unwrap(),
    );
    builder_v2.push_auxiliary(&render_audit_module(&plan_v2).unwrap());
    let summary_v2 = builder_v2.finish();

    let mut rejected = base_receipt;
    rejected.merge_version = 2;
    rejected.manifest_sha256 = summary_v2.manifest_sha256;
    rejected.outcome = "failed".into();
    rejected.failure_class = Some("proof_rejected".into());
    rejected.axioms.clear();
    rejected.detail = Some("audit kernel check rejected".into());
    let rej_signed = sign_multi_merge_receipt(&rejected, primary_key).unwrap();
    let rej_resp = svc.settle_task("L-big", rej_signed).await.unwrap();
    assert!(rej_resp.applied);
    assert_eq!(rej_resp.status, "MERGE_FAILED");
    check_samples(6);
    let err_text: Option<String> =
        sqlx::query_scalar("SELECT merge_error FROM tasks WHERE task_id = 'L-big'")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert!(err_text
        .as_deref()
        .unwrap_or("")
        .contains("audit kernel check rejected"));

    // Sanity check unused import constant.
    assert_eq!(MERGE_MODE_SINGLE_FILE, "single_file");

    pool.close().await;
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
}
