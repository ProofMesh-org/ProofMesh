use super::presence_pg::{mcp, send, test_dsn};
use super::{build_host_router, create_test_schema, lookup, HostConfig};
use axum::{http::StatusCode, Router};
use pm_data::{PgPoolConfig, PgPoolHandle};
use serde_json::{json, Value};
use std::fs;

const ADMIN: &str = "pm_ops_1120_test_0123456789abcdef0123456789abcdef";
const ADA: &str = "pm_ada_1120_test_0123456789abcdef0123456789abcdef";
const BOB: &str = "pm_bob_1120_test_0123456789abcdef0123456789abcdef";
const RELOAD: &str = "/api/admin/model-tiers/reload";
const QUERY: &str = "/api/models/tiers?model_id=lab-new";
const OVERVIEW: &str = "/api/admin/overview";

async fn get(app: &Router, uri: &str, token: Option<&str>) -> Value {
    let (status, _, body) = send(app, "GET", uri, token, None, &[]).await;
    assert_eq!(status, StatusCode::OK, "{uri}: {body}");
    body
}

async fn reload(app: &Router, token: Option<&str>, expected: StatusCode) -> Value {
    let (status, _, body) = send(app, "POST", RELOAD, token, None, &[]).await;
    assert_eq!(status, expected, "{body}");
    body
}

async fn tool(app: &Router, token: &str, name: &str, args: Value, error: bool) -> Value {
    let (status, body) = mcp(
        app,
        token,
        "tools/call",
        json!({"name":name,"arguments":args}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let result = &body["result"];
    assert_eq!(result["isError"], error, "{name}: {body}");
    let text = result["content"][0]["text"].as_str().unwrap();
    serde_json::from_str(text).unwrap_or_else(|_| json!(text))
}

async fn check(app: &Router, token: &str, tier: &str) {
    let http = get(app, QUERY, Some(token)).await;
    assert_eq!(http["classification"]["tier"], tier);
    let queue = get(app, "/api/dispatch/queue?model_id=lab-new", Some(token)).await;
    assert_eq!(queue["caller_tier"], tier);
}

#[tokio::test]
async fn tier_reload_single_pid_pg() {
    let Some(dsn) = test_dsn() else { return };
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
        .await
        .unwrap();
    let schema = create_test_schema(&admin, "pm_tiers").await;
    let local = tokio::task::LocalSet::new();
    let result = local
        .run_until(local.spawn_local(run(dsn, schema.clone())))
        .await;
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
        "INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend)
        VALUES ('demo','Demo','P','[]','lean');
        INSERT INTO nodes(node_id,task_id,statement,imports,min_tier)
        VALUES ('first','demo','P','[]','A'),('second','demo','Q','[]','A');",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("tiers.json");
    fs::write(&path, "{}").unwrap();
    let tokens = format!("Ops:{ADMIN}:admin;Ada:{ADA}:prover;Bob:{BOB}:prover");
    let config = HostConfig::from_lookup(lookup(&[
        ("PROOFMESH_DATABASE_URL", &dsn),
        ("PROOFMESH_RUST_PG_SCHEMA", &schema),
        ("PROOFMESH_RUST_ROUTES", "live,tiers,mcp,admin-control"),
        ("PROOFMESH_RUST_BACKGROUND_TASKS", "false"),
        (
            "PROOFMESH_TOKEN",
            "pm_host_1120_test_0123456789abcdef0123456789abcdef",
        ),
        ("PROOFMESH_RUST_MEMBER_TOKENS", &tokens),
        (
            "PROOFMESH_RUST_MODEL_TIER_OVERRIDES_FILE",
            path.to_str().unwrap(),
        ),
    ]))
    .unwrap();
    let app = &build_host_router(&config).await.unwrap();
    let ops = Some(ADMIN);
    eprintln!("tier reload PID {}", std::process::id());
    check(app, ADA, "U").await;
    // Retired legacy `get_model_tiers` MCP alias stays rejected (`GET /api/models/tiers` replaces it).
    let (status, retired) = mcp(
        app,
        ADA,
        "tools/call",
        json!({"name":"get_model_tiers","arguments":{"model_id":"lab-new"}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{retired}");
    assert_eq!(retired["error"]["code"], -32602, "{retired}");
    let mcp_queue = tool(
        app,
        ADMIN,
        "list_work",
        json!({"view":"dispatch_queue","model_id":"lab-new"}),
        false,
    )
    .await;
    assert_eq!(mcp_queue["caller_tier"], "U");
    let overview = get(app, OVERVIEW, ops).await;
    assert_eq!(overview["config"]["reload_supported"], false);
    assert_eq!(overview["config"]["tier_reload_supported"], true);
    fs::write(&path, r#"{"lab-*":"B"}"#).unwrap();
    reload(app, None, StatusCode::UNAUTHORIZED).await;
    reload(app, Some(ADA), StatusCode::FORBIDDEN).await;
    let global = reload(app, ops, StatusCode::OK).await;
    assert_eq!(global["version"], 2);
    check(app, ADA, "B").await;
    let mcp_queue = tool(
        app,
        ADMIN,
        "list_work",
        json!({"view":"dispatch_queue","model_id":"lab-new"}),
        false,
    )
    .await;
    assert_eq!(mcp_queue["caller_tier"], "B");
    let claim = json!({"node_id":"first","model_id":"lab-new"});
    let denied = tool(app, ADA, "claim_node", claim.clone(), true).await;
    assert!(denied.to_string().contains("minimum tier"), "{denied}");
    fs::write(
        &path,
        r#"{"global":{"lab-*":"B","global-marker":"C"},"members":{"Ada":{"lab-new":"A","private-only":"S"}}}"#,
    )
    .unwrap();
    // Every overlapping read must see both markers or neither.
    let readers = async {
        for _ in 0..12 {
            let response = get(app, QUERY, Some(ADA)).await;
            let catalog = response["tiers"].to_string();
            let personal = catalog.contains("private-only");
            assert_eq!(personal, catalog.contains("global-marker"));
            assert_eq!(
                response["classification"]["tier"],
                if personal { "A" } else { "B" }
            );
            tokio::task::yield_now().await;
        }
    };
    let (one, two, ()) = tokio::join!(
        reload(app, ops, StatusCode::OK),
        reload(app, ops, StatusCode::OK),
        readers
    );
    assert_eq!(one["digest"], two["digest"]);
    let mut versions = [
        one["version"].as_u64().unwrap(),
        two["version"].as_u64().unwrap(),
    ];
    versions.sort();
    assert_eq!(versions, [3, 4]);
    check(app, ADA, "A").await;
    check(app, BOB, "B").await;
    assert!(!get(app, QUERY, Some(BOB))
        .await
        .to_string()
        .contains("private-only"));
    let public = get(app, QUERY, None).await;
    assert_eq!(public["classification"]["tier"], "B");
    assert!(!public.to_string().contains("private-only"));
    tool(app, ADA, "claim_node", claim, false).await;
    let lease = || {
        sqlx::query_scalar::<_, String>(
            "SELECT row_to_json(n)::text FROM nodes n WHERE node_id='first' AND status='LEASED'",
        )
        .fetch_one(pool.pool())
    };
    let old = lease().await.unwrap();
    fs::write(
        &path,
        r#"{"global":{"lab-new":"C"},"members":{"Ada":{"bad":"X"}}}"#,
    )
    .unwrap();
    let error = reload(app, ops, StatusCode::BAD_REQUEST).await;
    assert!(error.to_string().contains("members entry #1"));
    fs::remove_file(&path).unwrap();
    reload(app, ops, StatusCode::BAD_REQUEST).await;
    let active = get(app, OVERVIEW, ops).await;
    assert_eq!(active["tier_reload"]["version"], 4);
    assert_eq!(active["tier_reload"]["digest"], one["digest"]);
    check(app, ADA, "A").await;
    check(app, BOB, "B").await;
    fs::write(&path, "{}").unwrap();
    let reset = reload(app, ops, StatusCode::OK).await;
    assert_eq!(reset["digest"], overview["tier_reload"]["digest"]);
    check(app, ADA, "U").await;
    let mcp_queue = tool(
        app,
        ADMIN,
        "list_work",
        json!({"view":"dispatch_queue","model_id":"lab-new"}),
        false,
    )
    .await;
    assert_eq!(mcp_queue["caller_tier"], "U");
    assert_eq!(lease().await.unwrap(), old);
    fs::write(&path, r#"{"lab-new":"A"}"#).unwrap();
    reload(app, ops, StatusCode::OK).await;
    let next = tool(app, BOB, "claim_node", json!({"model_id":"lab-new"}), false).await;
    assert!(next.to_string().contains("second"), "{next}");
    assert_eq!(lease().await.unwrap(), old);
}
