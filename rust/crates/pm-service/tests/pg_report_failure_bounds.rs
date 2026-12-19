//! PG16 regression for #805: oversized `report_failure` fields are rejected at
//! the MCP boundary and leave `negative_cache` unchanged; a boundary-sized
//! report lands as exactly one row whose text columns stay within the
//! read-side budgets.

use pm_data::{load_schema_bundle, PgPoolConfig, PgPoolHandle, PgRepositories};
use pm_service::{
    auth::AuthContext,
    mcp::{McpConfig, McpOutcome, McpService, McpSession},
};
use serde_json::{json, Value};
use sqlx::PgPool;

struct Cleanup {
    admin: PgPoolHandle,
    schema: String,
}

impl Cleanup {
    async fn finish(self) {
        sqlx::query(&format!("DROP SCHEMA {} CASCADE", self.schema))
            .execute(self.admin.pool())
            .await
            .unwrap();
        self.admin.close().await;
    }
}

async fn fixture(name: &str) -> Option<(PgPoolHandle, PgRepositories, Cleanup)> {
    let Ok(dsn) = std::env::var("PROOFMESH_DATABASE_URL") else {
        assert_ne!(
            std::env::var("PROOFMESH_REQUIRE_PG_TEST").as_deref(),
            Ok("1"),
            "PROOFMESH_REQUIRE_PG_TEST=1 requires PROOFMESH_DATABASE_URL"
        );
        return None;
    };
    let mut nonce = [0u8; 8];
    getrandom::getrandom(&mut nonce).unwrap();
    let schema = format!("pm_rf805_{name}_{}", hex::encode(nonce));
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
        .await
        .unwrap();
    sqlx::query(&format!("CREATE SCHEMA {schema}"))
        .execute(admin.pool())
        .await
        .unwrap();
    let pool = PgPoolHandle::connect(&PgPoolConfig::new(&dsn).with_schema(&schema))
        .await
        .unwrap();
    pm_data::apply_schema_migrations(&pool, &load_schema_bundle().unwrap(), 1_700_000_000.)
        .await
        .unwrap();
    let repo = PgRepositories::new(pool.clone());
    Some((pool, repo, Cleanup { admin, schema }))
}

fn unwrap_reply(outcome: McpOutcome) -> Value {
    match outcome {
        McpOutcome::Reply(v) => v,
        other => panic!("expected Reply, got {other:?}"),
    }
}

fn tool_json(reply: &Value) -> Value {
    let text = reply["result"]["content"][0]["text"]
        .as_str()
        .expect("tool content text");
    serde_json::from_str(text).expect("valid tool json")
}

fn auth_for(member: &str, role: &str) -> AuthContext {
    AuthContext {
        member_id: Some(member.into()),
        roles: [role.to_string()].into(),
        primary_role: Some(role.into()),
        ..Default::default()
    }
}

async fn scalar(pool: &PgPool, sql: &str) -> i64 {
    sqlx::query_scalar(sql)
        .fetch_one(pool)
        .await
        .expect("scalar query")
}

async fn claim_for_report(
    pool: &PgPoolHandle,
    svc: &McpService<PgRepositories>,
    prover: &McpSession,
) -> i64 {
    sqlx::query(
        "INSERT INTO tasks(task_id, module_name, frozen_statement, imports, backend, priority)
         VALUES ('t805', 'Bounds.Task', 'True', '[]', 'lean', 10)",
    )
    .execute(pool.pool())
    .await
    .expect("seed task");
    sqlx::query(
        "INSERT INTO nodes(task_id, node_id, status, statement, imports)
         VALUES ('t805', 'n805', 'OPEN', 'True', '[]')",
    )
    .execute(pool.pool())
    .await
    .expect("seed node");

    let now = 2_000.0;

    let claimed = tool_json(&unwrap_reply(
        svc.dispatch(
            prover,
            &json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {
                "name": "claim_node",
                "arguments": {"node_id": "n805", "agent_id": "ada:2"}
            }}),
            now + 10.0,
        )
        .await,
    ));
    claimed["lease_epoch"].as_i64().expect("lease epoch")
}

#[tokio::test]
async fn postgres_report_failure_rejects_oversized_fields_without_row_growth() {
    let Some((pool, repo, cleanup)) = fixture("bounds").await else {
        return;
    };
    let svc = McpService::new(repo, McpConfig::default());
    let prover = McpSession::from_auth(auth_for("ada", "prover"));
    let epoch = claim_for_report(&pool, &svc, &prover).await;
    let now = 2_000.0;

    let limits = [
        ("model_family", 160usize),
        ("strategy_fingerprint", 96),
        ("tried_approach", 240),
        ("lean_error_digest", 300),
        ("verifiable_fact", 180),
        ("recommended_action", 180),
    ];
    for (field, limit) in limits {
        let mut arguments = json!({
            "node_id": "n805", "agent_id": "ada:2", "lease_epoch": epoch,
            "failure_class": "LOCAL_STUCK", "release": true
        });
        arguments[field] = json!("x".repeat(limit + 1));
        let rejected = unwrap_reply(
            svc.dispatch(
                &prover,
                &json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {
                    "name": "report_failure", "arguments": arguments
                }}),
                now + 20.0,
            )
            .await,
        );
        assert_eq!(
            rejected["result"]["isError"], true,
            "oversize {field} must be rejected"
        );
    }
    assert_eq!(
        scalar(pool.pool(), "SELECT COUNT(*) FROM negative_cache").await,
        0,
        "rejected reports must not insert negative_cache rows"
    );

    // A boundary-sized report is accepted as exactly one bounded row.
    let mut arguments = json!({
        "node_id": "n805", "agent_id": "ada:2", "lease_epoch": epoch,
        "failure_class": "LOCAL_STUCK", "release": true
    });
    for (field, limit) in limits {
        arguments[field] = json!("y".repeat(limit));
    }
    let accepted = unwrap_reply(
        svc.dispatch(
            &prover,
            &json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {
                "name": "report_failure", "arguments": arguments
            }}),
            now + 30.0,
        )
        .await,
    );
    assert_eq!(accepted["result"]["isError"], false, "{accepted}");
    assert_eq!(
        scalar(pool.pool(), "SELECT COUNT(*) FROM negative_cache").await,
        1,
        "one accepted report inserts one row"
    );
    let row = sqlx::query_as::<_, (String, String, String, String, String, String)>(
        "SELECT model_family, strategy_fingerprint, tried_approach, lean_error_digest,
                verifiable_fact, recommended_action
           FROM negative_cache",
    )
    .fetch_one(pool.pool())
    .await
    .expect("read back the bounded report");
    let maxes = [160usize, 96, 240, 300, 180, 180];
    for (value, max) in [row.0, row.1, row.2, row.3, row.4, row.5].iter().zip(maxes) {
        assert!(
            value.chars().count() <= max,
            "stored text exceeds the read-side budget"
        );
    }

    cleanup.finish().await;
}

#[tokio::test]
async fn postgres_failure_fingerprint_round_trips_through_history_and_cursor() {
    let Some((pool, repo, cleanup)) = fixture("fingerprint").await else {
        return;
    };
    let svc = McpService::new(repo, McpConfig::default());
    let prover = McpSession::from_auth(auth_for("ada", "prover"));
    let epoch = claim_for_report(&pool, &svc, &prover).await;
    let call = async |name: &str, args: Value| {
        let reply = unwrap_reply(
            svc.dispatch(
                &prover,
                &json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
                "params":{"name":name,"arguments":args}}),
                2_030.0,
            )
            .await,
        );
        assert_eq!(reply["result"]["isError"], false, "{reply}");
        tool_json(&reply)
    };
    let original = "f\u{202e}p\u{7}";
    for fingerprint in [original, "other", "fp", ""] {
        call(
            "report_failure",
            json!({
                "node_id":"n805", "agent_id":"ada:2", "lease_epoch":epoch,
                "failure_class":"LOCAL_STUCK", "release":false, "strategy_fingerprint":fingerprint
            }),
        )
        .await;
    }
    let history = async |fp: &str, before: Option<i64>| {
        let mut args = json!({"task_id":"t805","strategy_fingerprint":fp,"limit":1});
        if let Some(id) = before {
            args["before_id"] = json!(id);
        }
        call("list_failure_history", args).await
    };
    let first = history(original, None).await;
    let id = first["entries"][0]["id"]
        .as_i64()
        .expect("original key matches");
    assert_eq!(history("fp", None).await["entries"][0]["id"], id);
    assert_eq!(first["next_before_id"], id);
    let next = history(original, Some(id)).await;
    assert!(next["entries"][0]["id"].as_i64().unwrap() < id);
    assert_eq!(next["next_before_id"], Value::Null);
    assert_eq!(history("FP", None).await["entries"], json!([]));
    let empty = history("", None).await;
    assert_eq!(empty["entries"].as_array().unwrap().len(), 1);
    assert_eq!(empty["next_before_id"], Value::Null);
    assert_eq!(
        history("\u{200b}", None).await["entries"][0]["id"],
        empty["entries"][0]["id"]
    );
    let all = call("list_failure_history", json!({"task_id":"t805"})).await;
    assert_eq!(all["entries"].as_array().unwrap().len(), 4);
    cleanup.finish().await;
}
