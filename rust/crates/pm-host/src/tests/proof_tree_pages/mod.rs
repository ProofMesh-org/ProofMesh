use super::{run_with_pg_pool, task_http::Host};
use pm_data::PgPoolHandle;
use serde_json::{json, Value};

// Keep the original test paths under tests::proof_tree_pages.
include!("overview.rs");
include!("navigation.rs");
include!("cursors.rs");
include!("large_tree.rs");
include!("verifying.rs");

#[tokio::test]
async fn proof_tree_pages_over_http() {
    run_with_pg_pool("pm_tree", |db, config| async move {
        // A list can return the right rows even if the binary omitted its indexes.
        let indexes: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_indexes
             WHERE schemaname=current_schema() AND tablename='nodes'
               AND indexname IN ('nodes_active_branch_page', 'nodes_active_task_page', 'nodes_replanned_task')",
        )
        .fetch_one(db.pool())
        .await
        .unwrap();
        assert_eq!(indexes, 3);
        sqlx::raw_sql(FIXTURE).execute(db.pool()).await.unwrap();
        let host = &Host::start(config).await;
        legacy(host).await;
        overview(host).await;
        branches(host).await;
        search_and_path(host).await;
        boundaries(host).await;
        cursors(host, &db).await;
    })
    .await;
}
