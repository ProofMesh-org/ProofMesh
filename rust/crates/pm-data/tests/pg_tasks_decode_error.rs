//! #807 review: corrupt task JSON (`tags` / `co_planners`) must map to a
//! fixed decode error on the way to workbench and MCP, never raw PostgreSQL
//! error text (SQLSTATE / "invalid input syntax" / column details).

#[path = "common/bootstrap.rs"]
mod bootstrap;

use pm_data::{DataError, PgPoolConfig, PgPoolHandle, PgRepositories, TaskRepository};
use pm_domain::TaskListFilter;
use std::time::{SystemTime, UNIX_EPOCH};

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
async fn corrupt_task_json_maps_to_a_fixed_decode_error() {
    let Some(dsn) = test_dsn() else {
        return;
    };
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let schema = format!(
        "pm_taskjson_{}_{}",
        std::process::id(),
        nanos % 1_000_000_000
    );
    bootstrap::migrate(&PgPoolConfig::new(&dsn).with_schema(&schema)).await;

    let pool = PgPoolHandle::connect(&PgPoolConfig::new(&dsn).with_schema(&schema))
        .await
        .expect("connect test schema");
    let repo = PgRepositories::new(pool.clone());

    sqlx::query(
        "INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,owner_planner,co_planners,tags,merged_source) \
         VALUES ('t-bad-tags','Demo','True','[\"Mathlib\"]','lean','owner','[]','{not-json','')",
    )
    .execute(pool.pool())
    .await
    .expect("seed corrupt tags task");

    // Corrupt `tags` breaks the summary JSON conversion (22P02).
    let err = repo
        .task_summaries(1_700_000_000.0, &TaskListFilter::default())
        .await
        .expect_err("corrupt tags must fail the summary query");
    assert!(
        matches!(err, DataError::Decode(ref message) if message == "decode failed"),
        "{err:?}"
    );
    let text = err.to_string();
    assert!(!text.contains("invalid input syntax"), "{text}");
    assert!(!text.contains("22P02"), "{text}");
    assert!(!text.contains("json"), "{text}");

    // Corrupt `co_planners` is hit by the managed-member filter branch.
    sqlx::query(
        "INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,owner_planner,co_planners,tags,merged_source) \
         VALUES ('t-bad-planners','Demo','True','[\"Mathlib\"]','lean','someone-else','{oops','[]',''), \
                ('t-good','Demo','True','[\"Mathlib\"]','lean','owner','[]','[]','')",
    )
    .execute(pool.pool())
    .await
    .expect("seed corrupt co_planners task");
    // Remove the tags-corrupt row so the co_planners conversion is reached.
    sqlx::query("DELETE FROM tasks WHERE task_id = 't-bad-tags'")
        .execute(pool.pool())
        .await
        .expect("clean tags row");
    let err = repo
        .task_summaries(
            1_700_000_000.0,
            &TaskListFilter {
                managed_member: Some("owner".into()),
            },
        )
        .await
        .expect_err("corrupt co_planners must fail the summary query");
    assert!(
        matches!(err, DataError::Decode(ref message) if message == "decode failed"),
        "{err:?}"
    );
    let text = err.to_string();
    assert!(!text.contains("invalid input syntax"), "{text}");
    assert!(!text.contains("json"), "{text}");

    sqlx::query(&format!("DROP SCHEMA IF EXISTS \"{schema}\" CASCADE"))
        .execute(pool.pool())
        .await
        .expect("drop test schema");
}
