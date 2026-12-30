use super::{build_host_router, call, create_test_schema, lookup, HostConfig};
use axum::body::Body;
use axum::http::{Request, StatusCode};
use pm_data::{PgPoolConfig, PgPoolHandle};
use pm_domain::{MultiMergeExportFrame, MultiMergeReceiptPayload, MultiMergeTopologyNode};
use pm_service::verifier::assembly::multi_file::{
    render_audit_module, render_contract_module, render_node_module, render_root_module,
    render_shared_module, validate_and_order_topology, MultiFileManifestBuilder, MultiFileTaskPlan,
};
use pm_service::verifier::sign_multi_merge_receipt;
use serde_json::Value;

const MM_TOKEN: &str = "pm_multi_merge_http_token_0123456789abcdef0123";
const MM_KEY: &str = "pm_multi_merge_hmac_key_fedcba98765432109876";

#[tokio::test]
async fn multi_merge_http_routes_enforce_auth_maintenance_and_settle_pg() {
    let Ok(dsn) = std::env::var("PROOFMESH_DATABASE_URL") else {
        assert_ne!(
            std::env::var("PROOFMESH_REQUIRE_PG_TEST").as_deref(),
            Ok("1")
        );
        return;
    };
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
        .await
        .unwrap();
    let schema = create_test_schema(&admin, "pm_multi_merge_http").await;
    let local = tokio::task::LocalSet::new();
    let test = local.spawn_local(run(dsn, schema.clone()));
    let result = local.run_until(test).await;
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
    admin.close().await;
    result.unwrap();
}

async fn run(dsn: String, schema: String) {
    let pool = PgPoolHandle::connect_isolated(&PgPoolConfig::new(&dsn).with_schema(&schema))
        .await
        .unwrap();
    pm_data::apply_schema_migrations(
        &pool,
        &pm_data::load_schema_bundle().unwrap(),
        pm_router::now_seconds(),
    )
    .await
    .unwrap();
    sqlx::raw_sql(
        "INSERT INTO tasks(task_id, module_name, frozen_statement, imports, allowed_imports, backend, merge_version, merge_mode)
         VALUES ('L-mm-http', 'Demo.Http', 'theorem http_root : True', '[\"Init\"]', '[\"Init\",\"Private.ProjectSecret\"]', 'lean', 1, 'multi_file');
         INSERT INTO nodes(task_id, node_id, parent_node_id, status, statement, imports, verified_body)
         VALUES ('L-mm-http', 'n-root', NULL, 'VERIFIED', 'theorem http_root : True', '[\"Private.ProjectSecret\"]', 'by trivial');",
    )
    .execute(pool.pool())
    .await
    .unwrap();

    // 1. Unconfigured host keeps /internal/multi-merge/* unmounted (404).
    let cfg_disabled = HostConfig::from_lookup(lookup(&[
        ("PROOFMESH_DATABASE_URL", &dsn),
        ("PROOFMESH_RUST_PG_SCHEMA", &schema),
        ("PROOFMESH_CAPABILITIES", "core"),
    ]))
    .unwrap();
    let app_disabled = build_host_router(&cfg_disabled).await.unwrap();
    let (status, _, _) = call(
        app_disabled,
        Request::builder()
            .uri("/internal/multi-merge/tasks")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // 2. Configured host enforces bearer token authentication.
    let cfg = HostConfig::from_lookup(lookup(&[
        ("PROOFMESH_DATABASE_URL", &dsn),
        ("PROOFMESH_RUST_PG_SCHEMA", &schema),
        ("PROOFMESH_CAPABILITIES", "core"),
        (
            "PROOFMESH_RUST_MEMBER_TOKENS",
            "Ops:metrics-test-admin:admin",
        ),
        ("PM_MULTI_MERGE_TOKEN", MM_TOKEN),
        ("PM_MULTI_MERGE_RECEIPT_KEY", MM_KEY),
    ]))
    .unwrap();
    let app = build_host_router(&cfg).await.unwrap();

    let (status_no_auth, _, _) = call(
        app.clone(),
        Request::builder()
            .uri("/internal/multi-merge/tasks")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status_no_auth, StatusCode::UNAUTHORIZED);

    let (status_bad_auth, _, _) = call(
        app.clone(),
        Request::builder()
            .uri("/internal/multi-merge/tasks")
            .header("authorization", "Bearer wrong-token")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status_bad_auth, StatusCode::UNAUTHORIZED);

    // 3. Authorized GET /tasks returns the promoted task.
    let (status_list, _, body_list) = call(
        app.clone(),
        Request::builder()
            .uri("/internal/multi-merge/tasks")
            .header("authorization", format!("Bearer {MM_TOKEN}"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status_list, StatusCode::OK);
    let listed: Value = serde_json::from_slice(&body_list).unwrap();
    assert_eq!(listed["tasks"][0]["task_id"], "L-mm-http");

    // 4. Authorized GET /export streams valid NDJSON frames.
    let (status_exp, headers_exp, body_exp) = call(
        app.clone(),
        Request::builder()
            .uri("/internal/multi-merge/tasks/L-mm-http/export?merge_version=1")
            .header("authorization", format!("Bearer {MM_TOKEN}"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status_exp, StatusCode::OK);
    assert!(headers_exp
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .starts_with("application/x-ndjson"));

    let mut header = None;
    let mut nodes = Vec::new();
    for line in std::str::from_utf8(&body_exp).unwrap().lines() {
        if line.trim().is_empty() {
            continue;
        }
        match serde_json::from_str::<MultiMergeExportFrame>(line).unwrap() {
            MultiMergeExportFrame::Header(h) => header = Some(h),
            MultiMergeExportFrame::Node(n) => nodes.push(n),
        }
    }
    let header = header.expect("header");
    assert_eq!(nodes.len(), 1);

    // Compute deterministic manifest digest and sign receipt.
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

    let payload = MultiMergeReceiptPayload {
        schema_version: 1,
        task_id: "L-mm-http".into(),
        merge_version: 1,
        module_name: "Demo.Http".into(),
        frozen_statement_sha256: plan.frozen_statement_sha256.clone(),
        manifest_sha256: manifest_sha256.clone(),
        node_count: summary.node_count,
        total_source_bytes: summary.total_source_bytes,
        outcome: "passed".into(),
        failure_class: None,
        axioms: vec![],
        toolchain: "leanprover/lean4:v4.36.0".into(),
        baseline_manifest_sha256: "d".repeat(64),
        worker_id: "http-lake-test-01".into(),
        elapsed_ms: 420,
        detail: None,
        artifact_uri: None,
    };
    let signed = sign_multi_merge_receipt(&payload, MM_KEY).unwrap();

    // 5. Maintenance mode blocks /internal/multi-merge/* with 503.
    sqlx::query(
        "INSERT INTO host_maintenance(singleton, enabled, updated_at) VALUES (1, 1, 100.0)
         ON CONFLICT (singleton) DO UPDATE SET enabled = 1, updated_at = 100.0",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    // Fresh router picks up maintenance state immediately (no stale cache).
    let app_maint = build_host_router(&cfg).await.unwrap();
    let (status_maint, _, _) = call(
        app_maint,
        Request::builder()
            .uri("/internal/multi-merge/tasks")
            .header("authorization", format!("Bearer {MM_TOKEN}"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status_maint, StatusCode::SERVICE_UNAVAILABLE);
    sqlx::query("UPDATE host_maintenance SET enabled = 0, updated_at = 101.0 WHERE singleton = 1")
        .execute(pool.pool())
        .await
        .unwrap();

    // 6. Authorized POST /settle transitions the task to PREFLIGHT_PASSED.
    let (status_settle, _, body_settle) = call(
        app.clone(),
        Request::builder()
            .method("POST")
            .uri("/internal/multi-merge/tasks/L-mm-http/settle")
            .header("authorization", format!("Bearer {MM_TOKEN}"))
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&signed).unwrap()))
            .unwrap(),
    )
    .await;
    assert_eq!(
        status_settle,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&body_settle)
    );
    let settled: Value = serde_json::from_slice(&body_settle).unwrap();
    assert_eq!(settled["applied"], true);
    assert_eq!(settled["status"], "PREFLIGHT_PASSED");
    assert_eq!(settled["manifest_sha256"], manifest_sha256);

    // The offline rendering above and repeated scrapes must not add samples.
    for _ in 0..2 {
        let (status, headers, body) = call(
            app.clone(),
            Request::builder()
                .uri("/metrics")
                .header("authorization", "Bearer metrics-test-admin")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers["content-type"], pm_domain::PROMETHEUS_CONTENT_TYPE);
        assert_eq!(headers["cache-control"], "no-store");
        let body = String::from_utf8(body).unwrap();
        assert!(body.contains("# TYPE proofmesh_rust_http_requests_total counter\n"));
        assert!(body.contains("# TYPE proofmesh_rust_lean_imports_total counter\n"));
        let samples: Vec<_> = body
            .lines()
            .filter(|line| line.starts_with("proofmesh_rust_lean_imports_total{"))
            .collect();
        assert_eq!(samples.len(), 35);
        assert_eq!(
            samples.iter().filter(|line| !line.ends_with(" 0")).count(),
            1
        );
        assert!(samples.contains(
            &r#"proofmesh_rust_lean_imports_total{path="multi_file",profile="custom_other"} 1"#
        ));
        assert!(!body.contains("Private") && !body.contains("ProjectSecret"));
        assert!(!body.contains("L-mm-http") && !body.contains("n-root"));
    }

    pool.close().await;
}
