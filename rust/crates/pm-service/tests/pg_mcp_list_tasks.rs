//! #807 review follow-up: end-to-end regression from a PostgreSQL record with
//! corrupt task JSON through the native MCP `list_tasks` tool. The response
//! must be `isError:true` with the fixed `internal_error` text, never the raw
//! PostgreSQL / JSON decoder message.

use pm_data::{PgPoolConfig, PgPoolHandle, PgRepositories};
use pm_service::auth::AuthContext;
use pm_service::mcp::planner_tools::RepositoryPlannerTools;
use pm_service::mcp::{McpConfig, McpOutcome, McpService, McpSession};
use serde_json::json;
use std::collections::BTreeSet;
use std::sync::Arc;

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

async fn fixture() -> Option<(PgRepositories, Cleanup)> {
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
    let schema = format!("pm_mcp_list_{}", hex::encode(nonce));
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
    pm_data::apply_schema_migrations(
        &pool,
        &pm_data::load_schema_bundle().unwrap(),
        1_700_000_000.,
    )
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,owner_planner,co_planners,tags,merged_source) \
         VALUES ('t-bad','Demo','True','[\"Mathlib\"]','lean','owner','[]','{not-json','')",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    Some((PgRepositories::new(pool), Cleanup { admin, schema }))
}

#[tokio::test]
async fn corrupt_task_json_from_postgres_reaches_native_list_tasks_as_internal_error() {
    let Some((repo, cleanup)) = fixture().await else {
        return;
    };
    let planner_tools = Arc::new(RepositoryPlannerTools::new(repo.clone(), "lean"));
    let config = McpConfig::default().with_planner_tools(planner_tools);
    let service = McpService::new(repo, config);
    let auth = AuthContext {
        primary_role: Some("planner".into()),
        roles: BTreeSet::from(["planner".to_string()]),
        ..Default::default()
    };
    let session = McpSession::from_auth(auth);
    let outcome = service
        .dispatch(
            &session,
            &json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"list_tasks","arguments":{}}}),
            1_700_000_000.0,
        )
        .await;
    let McpOutcome::Reply(response) = outcome else {
        panic!("expected reply, got {outcome:?}");
    };
    assert_eq!(response["result"]["isError"], true, "{response}");
    let text = response["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_default();
    assert_eq!(text, "internal_error", "{response}");
    let full = response.to_string();
    assert!(!full.contains("invalid input syntax"), "{full}");
    assert!(!full.contains("22P02"), "{full}");
    assert!(!full.contains("jsonb"), "{full}");
    assert!(!full.contains("invalid input"), "{full}");
    cleanup.finish().await;
}
