//! #1288: submit finite counts through MCP, then review the same failure via the Planner API.

use super::presence_pg::{mcp, send, test_dsn};
use super::{build_host_router, create_test_schema, lookup, HostConfig};
use axum::{http::StatusCode, Router};
use pm_data::{PgPoolConfig, PgPoolHandle};
use serde_json::{json, Value};

const PROVER: &str = "pm_prover_1288_test_0123456789abcdef0123456789abcdef";
const PLANNER: &str = "pm_planner_1288_test_0123456789abcdef0123456789abcdef";

async fn tool(app: &Router, name: &str, args: Value, error: bool) -> Value {
    let (status, body) = mcp(
        app,
        PROVER,
        "tools/call",
        json!({"name":name,"arguments":args}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{name}: {body}");
    let result = &body["result"];
    assert_eq!(result["isError"], error, "{name}: {body}");
    let text = result["content"][0]["text"].as_str().unwrap();
    serde_json::from_str(text).unwrap_or_else(|_| json!(text))
}

async fn history(app: &Router) -> Value {
    tool(
        app,
        "inspect_task",
        json!({"task_id":"counts","node_id":"leaf","view":"failures"}),
        false,
    )
    .await
}

fn check_evidence(page: &Value, id: i64, disposition: &str) {
    let entries = page["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 1, "{page}");
    let row = &entries[0];
    assert_eq!(row["id"], id);
    assert_eq!(row["failure_class"], "STATEMENT_FALSE");
    assert_eq!(row["is_current_version"], true);
    let evidence = &row["count_counterexample"];
    assert_eq!(evidence["disposition"], disposition);
    assert_eq!(evidence["lhs_lower_bound"], 2);
    assert_eq!(evidence["rhs_upper_bound"], 1);
    let tag = page["untrusted_data_delimiter"].as_str().unwrap();
    for (key, value) in [
        ("instance", "[1, 2]"),
        ("reproduction", "Count both entries"),
    ] {
        assert_eq!(evidence[key], format!("<{tag}>\n{value}\n</{tag}>"));
    }
}

#[tokio::test]
async fn report_count_counterexample_pg() {
    let Some(dsn) = test_dsn() else { return };
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
        .await
        .unwrap();
    let schema = create_test_schema(&admin, "pm_counts").await;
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
        "INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,owner_planner)
         VALUES ('counts','Demo','([1, 2] : List Nat).length ≤ 1','[]','lean','Plan');
         INSERT INTO nodes(node_id,task_id,statement,imports)
         VALUES ('leaf','counts','([1, 2] : List Nat).length ≤ 1','[]'),
                ('ordinary','counts','False','[]');",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    pool.close().await;
    let tokens = format!("Ada:{PROVER}:prover;Plan:{PLANNER}:planner");
    let config = HostConfig::from_lookup(lookup(&[
        ("PROOFMESH_DATABASE_URL", &dsn),
        ("PROOFMESH_RUST_PG_SCHEMA", &schema),
        ("PROOFMESH_RUST_ROUTES", "mcp,planner"),
        ("PROOFMESH_RUST_BACKGROUND_TASKS", "false"),
        ("PROOFMESH_RUST_TIER_OVERRIDES", "count-model=A"),
        ("PROOFMESH_RUST_MEMBER_TOKENS", &tokens),
    ]))
    .unwrap();
    let app = &build_host_router(&config).await.unwrap();
    let claim = |node: &str| json!({"node_id":node,"model_id":"count-model"});
    let lease = tool(app, "claim_node", claim("leaf"), false).await;
    let args = json!({
        "node_id":"leaf", "failure_class":"STATEMENT_FALSE", "lease_epoch":lease["lease_epoch"],
        "tried_approach":"Enumerate the finite input",
        "count_counterexample":{
            "instance":"[1, 2]", "reproduction":"Count both entries",
            "lhs_lower_bound":2, "rhs_upper_bound":1
        }
    });
    let mut equal = args.clone();
    equal["count_counterexample"]["rhs_upper_bound"] = json!(2);
    let mut missing = args.clone();
    missing["count_counterexample"]
        .as_object_mut()
        .unwrap()
        .remove("reproduction");
    let mut no_epoch = args.clone();
    no_epoch.as_object_mut().unwrap().remove("lease_epoch");
    for invalid in [equal, missing, no_epoch] {
        tool(app, "report_failure", invalid, true).await;
    }
    assert_eq!(history(app).await["entries"], json!([]));

    // Reuse the original epoch. A rejected report must not consume the lease.
    let report = tool(app, "report_failure", args, false).await;
    assert_eq!(report["lease_epoch"], lease["lease_epoch"]);
    assert_eq!(report["released"], true);
    assert_eq!(report["status"], "OPEN");
    assert_eq!(report["counterexample_disposition"], "PENDING");
    let id = report["failure_id"].as_i64().unwrap();
    check_evidence(&history(app).await, id, "PENDING");

    let (status, _, review) = send(
        app,
        "POST",
        "/api/tasks/counts/nodes/leaf/review-count-counterexample",
        Some(PLANNER),
        Some(json!({"failure_id":id,"decision":"confirm","review_note":"Reproduced the count"})),
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{review}");
    assert_eq!(review["status"], "NEEDS_REPLAN");
    check_evidence(&history(app).await, id, "CONFIRMED");

    // Plain reports still work without a structured object or explicit epoch.
    tool(app, "claim_node", claim("ordinary"), false).await;
    let plain = tool(
        app,
        "report_failure",
        json!({"node_id":"ordinary","failure_class":"STATEMENT_FALSE","verifiable_fact":"False has no constructor"}),
        false,
    )
    .await;
    assert_eq!(plain["status"], "OPEN");
    assert!(plain.get("counterexample_disposition").is_none());
}
