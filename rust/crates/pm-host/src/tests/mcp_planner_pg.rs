use super::{build_host_router, call, lookup, HostConfig};
use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use pm_data::{PgPoolConfig, PgPoolHandle};
use serde_json::{json, Value};

fn test_dsn() -> Option<String> {
    let required = std::env::var("PROOFMESH_REQUIRE_PG_TEST").ok().as_deref() == Some("1");
    match std::env::var("PROOFMESH_DATABASE_URL") {
        Ok(dsn) if !dsn.trim().is_empty() => Some(dsn),
        _ if required => {
            panic!("PROOFMESH_REQUIRE_PG_TEST=1 requires PROOFMESH_DATABASE_URL to be set")
        }
        _ => None,
    }
}

#[tokio::test]
async fn host_mcp_and_planner_routes_execute_end_to_end_in_postgres() {
    let Some(dsn) = test_dsn() else {
        return;
    };
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
        .await
        .unwrap();
    let suffix: String = sqlx::query_scalar("SELECT replace(gen_random_uuid()::text, '-', '')")
        .fetch_one(admin.pool())
        .await
        .unwrap();
    let schema = format!("pm_mcp_planner_{suffix}");
    pm_data::ensure_migration_schema(&admin, &schema)
        .await
        .unwrap();
    let config = HostConfig::from_lookup(lookup(&[
        ("PROOFMESH_DATABASE_URL", &dsn),
        ("PROOFMESH_RUST_PG_SCHEMA", &schema),
        ("PROOFMESH_RUST_ROUTES", "mcp,planner,admin-control"),
        ("PROOFMESH_RUST_HOST_TOKEN", "tok-host"),
        (
            "PROOFMESH_RUST_MEMBER_TOKENS",
            "Ada:tok-ada:prover;PlanA:tok-plan:planner;Ops:tok-admin:admin",
        ),
        (
            "PROOFMESH_IMPORT_SIGNATURE_INDEX",
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/fixtures/signature-index.json"
            ),
        ),
        (
            "PROOFMESH_TOOLKIT_CATALOG",
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/fixtures/toolkit-catalog.json"
            ),
        ),
    ]))
    .unwrap();
    let rolled_back = HostConfig::from_lookup(lookup(&[
        ("PROOFMESH_DATABASE_URL", &dsn),
        ("PROOFMESH_RUST_PG_SCHEMA", &schema),
        ("PROOFMESH_RUST_ROUTES", "runtime"),
        ("PROOFMESH_RUST_HOST_TOKEN", "tok-host"),
    ]))
    .unwrap();
    let fixture = PgPoolConfig::new(dsn).with_schema(&schema);
    let local = tokio::task::LocalSet::new();
    let test = local.spawn_local(check_mcp_planner(config, rolled_back, fixture));
    let result = local.run_until(test).await;
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
    admin.close().await;
    result.unwrap();
}

async fn check_mcp_planner(config: HostConfig, rolled_back: HostConfig, fixture: PgPoolConfig) {
    let pool = PgPoolHandle::connect(&fixture).await.unwrap();
    pm_data::apply_schema_migrations(
        &pool,
        &pm_data::load_schema_bundle().unwrap(),
        pm_router::now_seconds(),
    )
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,allowed_imports,trusted_module_versions) VALUES
        ('task-1','Conjectures.Test.Task1','theorem t : True','[]','lean','["Mathlib"]','{}'),
        ('pinned','Conjectures.Test.Pinned','theorem pinned_t : True','[]','lean','["Custom.Frozen"]','{"modules":{"Custom.Frozen":{"signature_index_path":"not-loaded.json"}}}')"#,
    )
    .execute(pool.pool())
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO nodes(node_id,task_id,statement,imports,status,version) VALUES
        ('node-1','task-1','theorem t : True','[]','OPEN',1),
        ('pinned-node','pinned','theorem pinned_t : True','["Custom.Frozen"]','OPEN',1)"#,
    )
    .execute(pool.pool())
    .await
    .unwrap();

    let app = build_host_router(&config).await.unwrap();

    for (name, args, expected) in [
        (
            "search_toolkit_catalog",
            json!({"query": "sieve"}),
            "sieve-kit",
        ),
        (
            "search_toolkit_catalog",
            json!({"task_id": "task-1", "query": "sieve"}),
            "sieve-kit",
        ),
        (
            "search_task_imports",
            json!({"task_id": "task-1", "query": "hostSignature"}),
            "hostSignature",
        ),
    ] {
        let req = Request::post("/mcp")
            .header(header::AUTHORIZATION, "Bearer tok-ada")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "tools/call",
                    "params": {"name": name, "arguments": args}
                })
                .to_string(),
            ))
            .unwrap();
        let (status, _, body) = call(app.clone(), req).await;
        assert_eq!(status, StatusCode::OK);
        let rpc: Value = serde_json::from_slice(&body).unwrap();
        let payload: Value =
            serde_json::from_str(rpc["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(
            payload["entries"][0]["id"]
                .as_str()
                .or_else(|| payload["signatures"][0]["name"].as_str()),
            Some(expected)
        );
    }

    // Native get_task_overview succeeds for unpinned tasks and uses the deployment index.
    let overview_req = Request::post("/mcp")
        .header(header::AUTHORIZATION, "Bearer tok-plan")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": {"name": "get_task_overview", "arguments": {"task_id": "task-1"}}
            })
            .to_string(),
        ))
        .unwrap();
    let (status, _, body) = call(app.clone(), overview_req).await;
    assert_eq!(status, StatusCode::OK);
    let rpc: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(rpc["result"]["isError"], false);
    let overview: Value =
        serde_json::from_str(rpc["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(overview["task_id"], "task-1");
    assert_eq!(
        overview["solvability"]["signature_index_revision"],
        "host-test"
    );

    // Pinned tasks must not inherit the deployment signature index in get_task_overview.
    let pinned_overview_req = Request::post("/mcp")
        .header(header::AUTHORIZATION, "Bearer tok-plan")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": {"name": "get_task_overview", "arguments": {"task_id": "pinned"}}
            })
            .to_string(),
        ))
        .unwrap();
    let (status, _, body) = call(app.clone(), pinned_overview_req).await;
    assert_eq!(status, StatusCode::OK);
    let rpc: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(rpc["result"]["isError"], false);
    let pinned_overview: Value =
        serde_json::from_str(rpc["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(pinned_overview["task_id"], "pinned");
    let solv = &pinned_overview["solvability"];
    assert!(solv["signature_index_revision"].is_null());
    assert_eq!(solv["signature_index_ready"], false);
    assert_eq!(solv["modules"][0]["name"], "Custom.Frozen");
    assert_eq!(solv["modules"][0]["signature_index_ready"], false);

    // Pinned tasks without a matching signature index report a tool error natively.
    let pinned_req = Request::post("/mcp")
        .header(header::AUTHORIZATION, "Bearer tok-ada")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": {
                    "name": "get_allowed_import_signatures",
                    "arguments": {"task_id": "pinned"}
                }
            })
            .to_string(),
        ))
        .unwrap();
    let (status, _, body) = call(app.clone(), pinned_req).await;
    assert_eq!(status, StatusCode::OK);
    let rpc: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(rpc["result"]["isError"], true);

    // 1. Native MCP claim_node -> REST enqueue -> REST poll.
    let claim_req = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header(header::AUTHORIZATION, "Bearer tok-ada")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": {
                    "name": "claim_node",
                    "arguments": {"node_id": "node-1", "agent_id": "Ada:0"}
                }
            })
            .to_string(),
        ))
        .expect("claim req");
    let (status, _, body) = call(app.clone(), claim_req).await;
    assert_eq!(status, StatusCode::OK);
    let claim_rpc: Value = serde_json::from_slice(&body).expect("rpc json");
    assert_eq!(claim_rpc["result"]["isError"], false);
    let claim_payload: Value = serde_json::from_str(
        claim_rpc["result"]["content"][0]["text"]
            .as_str()
            .expect("text"),
    )
    .expect("claim payload");
    assert_eq!(claim_payload["node_id"], "node-1");
    assert_eq!(claim_payload["lease_epoch"], 1);

    // 2. REST POST /api/verification-jobs -> 202 + Location -> GET /api/verification-jobs/{id}.
    let enqueue_req = Request::builder()
        .method("POST")
        .uri("/api/verification-jobs")
        .header(header::AUTHORIZATION, "Bearer tok-ada")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            json!({
                "operation": "verify_draft",
                "node_id": "node-1",
                "agent_id": "Ada:0",
                "proof_body": "trivial"
            })
            .to_string(),
        ))
        .expect("enqueue req");
    let (status, headers, body) = call(app.clone(), enqueue_req).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let job: Value = serde_json::from_slice(&body).expect("job json");
    let job_id = job["job_id"].as_str().expect("job_id");
    assert_eq!(
        headers.get(header::LOCATION).and_then(|v| v.to_str().ok()),
        Some(format!("/api/verification-jobs/{job_id}").as_str())
    );

    let poll_req = Request::builder()
        .method("GET")
        .uri(format!("/api/verification-jobs/{job_id}"))
        .header(header::AUTHORIZATION, "Bearer tok-ada")
        .body(Body::empty())
        .expect("poll req");
    let (status, _, body) = call(app.clone(), poll_req).await;
    assert_eq!(status, StatusCode::OK);
    let polled: Value = serde_json::from_slice(&body).expect("polled json");
    assert_eq!(polled["job_id"], job_id);
    assert_eq!(polled["status"], "QUEUED");

    // 3. Retired exploration tools are rejected with JSON-RPC -32602.
    let retired_req = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header(header::AUTHORIZATION, "Bearer tok-ada")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {"name": "list_exploration", "arguments": {"task_id": "task-1"}}
            })
            .to_string(),
        ))
        .expect("retired req");
    let (status, _, body) = call(app.clone(), retired_req).await;
    assert_eq!(status, StatusCode::OK);
    let rpc: Value = serde_json::from_slice(&body).expect("rpc json");
    assert_eq!(rpc["error"]["code"], -32602);

    // 4. Planner create_task -> update_task_policy -> set_node_guidance.
    let set_setting = |expected: i64, value: Value| {
        Request::builder()
            .method("POST")
            .uri("/api/admin/settings")
            .header(header::AUTHORIZATION, "Bearer tok-admin")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({
                    "key": "planner_can_create_tasks",
                    "expected": expected,
                    "value": value
                })
                .to_string(),
            ))
            .expect("settings req")
    };
    assert_eq!(
        call(app.clone(), set_setting(0, json!(false))).await.0,
        StatusCode::OK
    );
    let mcp_create = Request::post("/mcp")
        .header(header::AUTHORIZATION, "Bearer tok-plan")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            json!({
                "jsonrpc": "2.0",
                "id": 7,
                "method": "tools/call",
                "params": {"name": "create_task", "arguments": {}}
            })
            .to_string(),
        ))
        .unwrap();
    assert_eq!(call(app.clone(), mcp_create).await.0, StatusCode::OK);
    assert_eq!(
        call(app.clone(), set_setting(1, Value::Null)).await.0,
        StatusCode::OK
    );

    let create_req = Request::builder()
        .method("POST")
        .uri("/api/tasks")
        .header(header::AUTHORIZATION, "Bearer tok-plan")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            json!({
                "task_id": "T-e2e",
                "root_node_id": "N-e2e",
                "module_name": "Conjectures.Test.E2E",
                "frozen_statement": "theorem e2e : True",
                "priority": 25
            })
            .to_string(),
        ))
        .expect("create req");
    let (status, _, body) = call(app.clone(), create_req).await;
    assert_eq!(status, StatusCode::CREATED);
    let created: Value = serde_json::from_slice(&body).expect("created json");
    assert_eq!(created["task_id"], "T-e2e");
    assert_eq!(created["owner_planner"], "PlanA");

    let policy_req = Request::builder()
        .method("POST")
        .uri("/api/tasks/T-e2e/policy")
        .header(header::AUTHORIZATION, "Bearer tok-plan")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            json!({"priority": 50, "tags": ["smoke"]}).to_string(),
        ))
        .expect("policy req");
    let (status, _, body) = call(app.clone(), policy_req).await;
    assert_eq!(status, StatusCode::OK);
    let policy_json: Value = serde_json::from_slice(&body).expect("policy json");
    assert_eq!(policy_json["priority"], 50);
    assert_eq!(policy_json["tags"], json!(["smoke"]));

    let guidance_req = Request::builder()
        .method("POST")
        .uri("/api/tasks/T-e2e/nodes/N-e2e/guidance")
        .header(header::AUTHORIZATION, "Bearer tok-plan")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(json!({"guidance": "use trivial"}).to_string()))
        .expect("guidance req");
    let (status, _, body) = call(app.clone(), guidance_req).await;
    assert_eq!(status, StatusCode::OK);
    let guidance_json: Value = serde_json::from_slice(&body).expect("guidance json");
    assert_eq!(guidance_json["planner_guidance"], "use trivial");

    let catalogue = "/api/admin/goldbach/catalogue";
    let catalogue_get = |token: Option<&str>| {
        let mut request = Request::builder().uri(catalogue);
        if let Some(token) = token {
            request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }
        request.body(Body::empty()).unwrap()
    };

    // The ordinary task created above is excluded, leaving an empty JSON object.
    let (status, _, body) = call(app.clone(), catalogue_get(Some("tok-host"))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(serde_json::from_slice::<Value>(&body).unwrap(), json!({}));

    let catalogue_post = |token: &str, payload: Value| {
        Request::builder()
            .method("POST")
            .uri(catalogue)
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(payload.to_string()))
            .unwrap()
    };
    let (status, _, _) = call(
        app.clone(),
        catalogue_post(
            "tok-host",
            json!({
                "task_id": "L-test",
                "root_node_id": "N-goldbach",
                "module_name": "Conjectures.Test.Goldbach",
                "frozen_statement": "theorem catalogue_test : True",
                "catalogue_paused": true,
                "dispatch_enabled": false,
                "priority": 25,
                "tags": ["smoke"]
            }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    for (token, expected) in [
        (None, StatusCode::UNAUTHORIZED),
        (Some("invalid"), StatusCode::UNAUTHORIZED),
        (Some("tok-ada"), StatusCode::FORBIDDEN),
    ] {
        let (status, _, body) = call(app.clone(), catalogue_get(token)).await;
        assert_eq!(status, expected);
        let error: Value = serde_json::from_slice(&body).unwrap();
        assert!(error.get("L-test").is_none());
    }

    for token in ["tok-admin", "tok-host", "tok-plan"] {
        let (status, headers, body) = call(app.clone(), catalogue_get(Some(token))).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers[header::CACHE_CONTROL], "no-store");
        assert_eq!(
            serde_json::from_slice::<Value>(&body).unwrap(),
            json!({
                "L-test": {
                    "root": "N-goldbach",
                    "dispatch_enabled": false,
                    "priority": 25,
                    "catalogue_paused": true,
                    "tags": ["smoke"]
                }
            })
        );
    }

    let (status, _, _) = call(
        app.clone(),
        catalogue_post("tok-host", json!({"child_specs": []})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    for method in ["HEAD", "PUT"] {
        let request = Request::builder()
            .method(method)
            .uri(catalogue)
            .body(Body::empty())
            .unwrap();
        let (status, _, _) = call(app.clone(), request).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    let rolled_back_app = build_host_router(&rolled_back).await.unwrap();
    let (status, _, _) = call(rolled_back_app, catalogue_get(Some("tok-host"))).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Wrong task_id on node route -> 404.
    let wrong_task_req = Request::builder()
        .method("POST")
        .uri("/api/tasks/T-other/nodes/N-e2e/guidance")
        .header(header::AUTHORIZATION, "Bearer tok-plan")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(json!({"guidance": "nope"}).to_string()))
        .expect("wrong task req");
    let (status, _, _) = call(app, wrong_task_req).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    pool.close().await;
}
