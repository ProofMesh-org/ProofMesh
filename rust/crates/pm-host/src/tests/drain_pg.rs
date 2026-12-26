//! Exercise the actual Host wiring, filesystem probe and MCP admission in one process.

use super::presence_pg::{mcp, send, test_dsn};
use super::{build_host_router, lookup, run_with_pg_pool, HostConfig};
use axum::{http::StatusCode, Router};
use serde_json::{json, Value};

const PROVER: &str = "pm_ada_drain_test_0123456789abcdef0123456789abcdef";
const PLANNER: &str = "pm_plan_drain_test_0123456789abcdef0123456789abc";

async fn call(app: &Router, token: &str, name: &str, args: Value, error: bool) -> Value {
    let (status, reply) = mcp(
        app,
        token,
        "tools/call",
        json!({"name":name,"arguments":args}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    let result = &reply["result"];
    assert_eq!(result["isError"], error, "{name}: {reply}");
    let text = result["content"][0]["text"].as_str().unwrap();
    serde_json::from_str(text).unwrap_or_else(|_| json!(text))
}

#[tokio::test]
async fn production_drain_blocks_new_leases_without_interrupting_existing_work() {
    run_with_pg_pool("pm_drain", |pool| async move {
        let dsn = test_dsn().unwrap();
        let schema: String = sqlx::query_scalar("SELECT current_schema()::text")
            .fetch_one(pool.pool())
            .await
            .unwrap();
        sqlx::raw_sql(
            "INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend)
             VALUES ('demo','Demo','P','[]','lean');
             INSERT INTO nodes(node_id,task_id,statement,imports)
             VALUES ('first','demo','P','[]'),('second','demo','Q','[]');",
        )
        .execute(pool.pool())
        .await
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("production-drain");
        let tokens = format!("Ada:{PROVER}:prover;Plan:{PLANNER}:planner");
        let config = HostConfig::from_lookup(lookup(&[
            ("PROOFMESH_DATABASE_URL", &dsn),
            ("PROOFMESH_RUST_PG_SCHEMA", &schema),
            ("PROOFMESH_CAPABILITIES", "runtime,mcp,live"),
            ("PROOFMESH_RUST_BACKGROUND_TASKS", "0"),
            ("PROOFMESH_RUST_MEMBER_TOKENS", &tokens),
            ("PROOFMESH_DRAIN_FILE", path.to_str().unwrap()),
        ]))
        .unwrap();
        let app = &build_host_router(&config).await.unwrap();
        let runtime = || send(app, "GET", "/api/runtime", None, None, &[]);
        let (status, headers, before) = runtime().await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(before["production_drain_enabled"], true);
        assert_eq!(before["production_drain_active"], false);
        assert!(!before.to_string().contains("production-drain"));
        let claim = |node: &str| json!({"node_id":node,"model_id":"gpt-6.2-sol"});
        let granted = call(app, PROVER, "claim_node", claim("first"), false).await;
        let epoch = granted["lease_epoch"].as_i64().unwrap();
        let lease = || {
            sqlx::query_scalar::<_, String>(
                "SELECT row_to_json(n)::text FROM nodes n WHERE node_id='first'",
            )
            .fetch_one(pool.pool())
        };
        let original = lease().await.unwrap();

        std::fs::write(&path, []).unwrap();
        let (status, active_headers, active) = runtime().await;
        assert_eq!(status, StatusCode::OK);
        assert_ne!(headers["etag"], active_headers["etag"]);
        assert_eq!(active["production_drain_active"], true);
        for (token, args) in [
            (PROVER, claim("second")),
            (PROVER, json!({"model_id":"gpt-6.2-sol"})),
            (PLANNER, json!({"node_id":"first","force_takeover":true})),
        ] {
            let denied = call(app, token, "claim_node", args, true).await;
            assert_eq!(denied, "host_draining");
        }
        assert_eq!(lease().await.unwrap(), original);
        for method in ["initialize", "tools/list"] {
            let (status, reply) = mcp(app, PROVER, method, json!({})).await;
            assert_eq!(status, StatusCode::OK);
            assert!(reply["result"].is_object(), "{reply}");
        }
        let renewed = call(
            app,
            PROVER,
            "manage_lease",
            json!({"action":"renew","node_id":"first","lease_epoch":epoch}),
            false,
        )
        .await;
        assert_eq!(renewed["lease_epoch"], epoch);
        let release = json!({"node_id":"first","lease_epoch":epoch,"release":true,
            "submission_id":"drain-checkpoint","note":"handoff"});
        let saved = call(app, PROVER, "save_checkpoint", release.clone(), false).await;
        assert_eq!(saved["released"], true);
        let replay = call(app, PROVER, "save_checkpoint", release, false).await;
        assert_eq!(replay["replayed"], true);

        std::fs::remove_file(&path).unwrap();
        assert_eq!(runtime().await.2["production_drain_active"], false);
        let next = call(app, PROVER, "claim_node", claim("second"), false).await;
        assert_eq!(next["node_id"], "second");
    })
    .await;
}
