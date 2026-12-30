#[tokio::test]
async fn http_ping_zero_pg_writes_shared_store_privacy_and_etag_pg() {
    let Some(dsn) = test_dsn() else {
        return;
    };
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
        .await
        .unwrap();
    let schema = create_test_schema(&admin, "pm_1093").await;

    // Run assertions in a child task so a panic still allows best-effort schema
    // cleanup before propagating the original failure (no new dependencies).
    let task_dsn = dsn.clone();
    let task_schema = schema.clone();
    // `spawn_local` avoids `Send` HRTB inference limits on sqlx/axum test futures
    // while still capturing panics into `JoinHandle`'s `JoinError`.
    let outcome = tokio::task::LocalSet::new()
        .run_until(async move {
            tokio::task::spawn_local(run_http_presence_assertions(task_dsn, task_schema)).await
        })
        .await;

    let dropped = sqlx::query(&format!("DROP SCHEMA IF EXISTS \"{schema}\" CASCADE"))
        .execute(admin.pool())
        .await;
    admin.close().await;
    if let Err(err) = outcome {
        let _ = dropped;
        if err.is_panic() {
            std::panic::resume_unwind(err.into_panic());
        }
        panic!("presence pg task failed: {err}");
    }
    dropped.expect("drop pm_1093 test schema");
}
