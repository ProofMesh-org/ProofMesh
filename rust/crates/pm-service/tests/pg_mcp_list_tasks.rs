//! Native task tools against PostgreSQL. Cover the error contract for corrupt
//! task JSON (#807) and validation before creating a task and its root (#785).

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

async fn fixture() -> Option<(PgPoolHandle, Cleanup)> {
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
    Some((pool, Cleanup { admin, schema }))
}

#[tokio::test]
async fn corrupt_task_json_from_postgres_reaches_native_list_tasks_as_internal_error() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    sqlx::query(
        "INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,owner_planner,co_planners,tags,merged_source) \
         VALUES ('t-bad','Demo','True','[\"Mathlib\"]','lean','owner','[]','{not-json','')",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let repo = PgRepositories::new(pool);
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

#[tokio::test]
async fn native_create_rejects_unchecked_preludes_and_stores_blanks_as_empty() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    let repo = PgRepositories::new(pool.clone());
    let planner = Arc::new(RepositoryPlannerTools::new(repo.clone(), "lean"));
    let service = McpService::new(repo, McpConfig::default().with_planner_tools(planner));
    let session = McpSession::from_auth(AuthContext {
        member_id: Some("planner".into()),
        primary_role: Some("admin".into()),
        roles: BTreeSet::from(["admin".to_string()]),
        ..Default::default()
    });
    let create = async |prelude: &str| {
        let request = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "create_task",
                "arguments": {
                    "task_id": "L-share",
                    "root_node_id": "root_share",
                    "module_name": "Demo.Prelude",
                    "frozen_statement": "theorem goal : True",
                    "shared_prelude": prelude
                }
            }
        });
        let outcome = service.dispatch(&session, &request, 1_700_000_000.0).await;
        let McpOutcome::Reply(response) = outcome else {
            panic!("expected MCP reply");
        };
        response
    };
    let invalid = create("def shared : Nat := 1").await;
    assert_eq!(invalid["result"]["isError"], true, "{invalid}");
    assert!(invalid["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("shared_prelude"));
    let counts: (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM tasks WHERE task_id='L-share'),
        (SELECT count(*) FROM nodes WHERE task_id='L-share')",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(counts, (0, 0));
    let created = create(" \n\u{b}\u{c} ").await;
    assert_eq!(created["result"]["isError"], false, "{created}");
    let stored: String =
        sqlx::query_scalar("SELECT shared_prelude FROM tasks WHERE task_id='L-share'")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(stored, "");
    pool.close().await;
    cleanup.finish().await;
}
