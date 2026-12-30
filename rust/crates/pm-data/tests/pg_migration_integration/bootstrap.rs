use super::*;

pub(super) async fn run_schema_bootstrap_contract(
    dsn: &str,
    bundle: &pm_domain::SchemaMigrationBundle,
    schema: &str,
) {
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(dsn))
        .await
        .expect("unscoped migration connection");
    let configured = PgPoolConfig::new(dsn).with_schema(schema);
    assert!(
        PgPoolHandle::connect(&configured).await.is_err(),
        "ordinary pools must reject a missing schema"
    );

    ensure_migration_schema(&admin, schema)
        .await
        .expect("explicit migration creates a missing schema");
    // Idempotent on an existing schema: this path must not issue
    // CREATE SCHEMA IF NOT EXISTS, which requires database CREATE privilege.
    ensure_migration_schema(&admin, schema)
        .await
        .expect("explicit migration accepts an existing schema");
    admin.close().await;

    let pool = PgPoolHandle::connect(&configured)
        .await
        .expect("configured pool connects after explicit bootstrap");
    let current_schema: String = sqlx::query_scalar("SELECT current_schema()::text")
        .fetch_one(pool.pool())
        .await
        .unwrap();
    assert_eq!(current_schema, schema);
    let mut previous = bundle.clone();
    previous.migrations.retain(|m| m.version <= 9);

    // A pre-checksum ledger alone is enough to detect lost history. With
    // no rows it is safe to upgrade the ledger and bootstrap the schema.
    sqlx::raw_sql(
        "CREATE TABLE schema_migrations (
             version INTEGER PRIMARY KEY, name TEXT NOT NULL, applied_at DOUBLE PRECISION NOT NULL
         );
         INSERT INTO schema_migrations VALUES (1, 'fixture', 1.0);",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    assert_missing_baseline(&pool, &previous).await;
    sqlx::query("DELETE FROM schema_migrations WHERE version = 1")
        .execute(pool.pool())
        .await
        .unwrap();
    let report = apply_schema_migrations(&pool, &previous, 1234.5)
        .await
        .unwrap();
    assert!(!report.baseline_recorded);
    assert_eq!(report.applied_versions, vec![1, 2, 3, 4, 5, 6, 7, 8, 9]);
    sqlx::raw_sql(
        "INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend) VALUES('fixture','Demo','True','[]','lean');
         INSERT INTO nodes(node_id,task_id,statement,imports) VALUES('before','fixture','True','[]');
         ALTER TABLE verifications ENABLE TRIGGER capture_verification_result;
         INSERT INTO verifications(node_id,lease_epoch,tier,backend,ok,guard_ok,duration_ms,lean_error_digest,verifiable_fact,compiler_checked,counts_toward_job_outcome)
         VALUES('before',1,'L1','lean',1,1,1,'','',1,1);",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let mut pre_cutover = bundle.clone();
    pre_cutover.migrations.retain(|m| m.version <= 28);
    let before: String = sqlx::query_scalar("SELECT producer_key::text FROM node_event_outbox")
        .fetch_one(pool.pool())
        .await
        .unwrap();
    let report = apply_schema_migrations(&pool, &pre_cutover, 1235.)
        .await
        .unwrap();
    assert_eq!(report.applied_versions, versions_after(&pre_cutover, 9));
    let trigger_modes:Vec<(String,String)>=sqlx::query_as("SELECT tgname,tgenabled::text FROM pg_trigger WHERE tgrelid IN
        ('verifications'::regclass,'runtime_settings'::regclass) AND tgname LIKE 'capture_%' ORDER BY tgname")
        .fetch_all(pool.pool()).await.unwrap();
    assert_eq!(
        trigger_modes,
        vec![
            ("capture_gateway_receipt".into(), "D".into()),
            ("capture_verification_result".into(), "O".into()),
        ]
    );
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT producer_key::text FROM node_event_outbox")
            .fetch_all(pool.pool())
            .await
            .unwrap(),
        [before]
    );

    // Upgrade an existing 0028 database with capture explicitly enabled. Keep
    // the real 0009 trigger as a positive control for the post-cutover write.
    sqlx::raw_sql(
        r#"ALTER TABLE runtime_settings ENABLE TRIGGER capture_gateway_receipt;
           INSERT INTO runtime_settings(name,value,version) VALUES
           ('goldbach_gateway_jobs','{"jobs":{"t":{"submission_id":"old","state":"accepted"}}}',1);"#,
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let snapshot = "SELECT to_jsonb(e)::text FROM node_event_outbox e ORDER BY cursor_id";
    let history: Vec<String> = sqlx::query_scalar(snapshot)
        .fetch_all(pool.pool())
        .await
        .unwrap();
    assert_eq!(history.len(), 2, "expected verification and gateway events");
    let setting = "SELECT value,version FROM runtime_settings WHERE name='goldbach_gateway_jobs'";
    let original: (String, i64) = sqlx::query_as(setting)
        .fetch_one(pool.pool())
        .await
        .unwrap();

    // First upgrade through 0029 to verify migration 0029 retired gateway
    // capture while preserving historical outbox rows and verification capture.
    let mut cutover_29 = bundle.clone();
    cutover_29.migrations.retain(|m| m.version <= 29);
    let report = apply_schema_migrations(&pool, &cutover_29, 1236.)
        .await
        .unwrap();
    assert_eq!(report.applied_versions, versions_after(&cutover_29, 28));
    assert_gateway_capture_retired(&pool, Some("O")).await;
    assert_eq!(
        sqlx::query_as::<_, (String, i64)>(setting)
            .fetch_one(pool.pool())
            .await
            .unwrap(),
        original
    );
    let next = r#"{"jobs":{"t":{"submission_id":"new","state":"accepted"}}}"#;
    let updated: (String, i64) = sqlx::query_as(
        "UPDATE runtime_settings SET value=$1,version=version+1
         WHERE name='goldbach_gateway_jobs' RETURNING value,version",
    )
    .bind(next)
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(updated, (next.into(), original.1 + 1));
    assert_eq!(
        sqlx::query_scalar::<_, String>(snapshot)
            .fetch_all(pool.pool())
            .await
            .unwrap(),
        history,
        "retirement must preserve historical events and stop new gateway receipts"
    );

    // Then upgrade through latest to verify node_event_outbox,
    // capture_verification_result, and exploration_* are dropped while
    // runtime_settings and internal_score_events remain intact.
    let report = apply_schema_migrations(&pool, bundle, 1237.).await.unwrap();
    assert_eq!(report.applied_versions, versions_after(bundle, 29));
    assert_claim_indexes(&pool).await;
    assert_gateway_capture_retired(&pool, None).await;
    assert_eq!(
        sqlx::query_as::<_, (String, i64)>(setting)
            .fetch_one(pool.pool())
            .await
            .unwrap(),
        updated
    );
    let score_table: Option<String> =
        sqlx::query_scalar("SELECT to_regclass('internal_score_events')::text")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert!(
        score_table.is_some(),
        "internal_score_events must be retained (DEC-07 Option A)"
    );
    pool.close().await;
}

pub(super) async fn run_restricted_role_contract(dsn: &str, schema: &str) {
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(dsn))
        .await
        .expect("restricted-role unscoped connection");
    let has_database_create: bool = sqlx::query_scalar(
        "SELECT pg_catalog.has_database_privilege(current_user, current_database(), 'CREATE')",
    )
    .fetch_one(admin.pool())
    .await
    .unwrap();
    assert!(
        !has_database_create,
        "restricted role unexpectedly has database CREATE"
    );
    let has_schema_usage: bool =
        sqlx::query_scalar("SELECT pg_catalog.has_schema_privilege(current_user, $1, 'USAGE')")
            .bind(schema)
            .fetch_one(admin.pool())
            .await
            .unwrap();
    assert!(
        has_schema_usage,
        "restricted role needs USAGE on the existing schema"
    );

    ensure_migration_schema(&admin, schema)
        .await
        .expect("existing schema does not require database CREATE privilege");
    admin.close().await;
    let pool = PgPoolHandle::connect(&PgPoolConfig::new(dsn).with_schema(schema))
        .await
        .expect("restricted role connects to the existing schema");
    let current_schema: String = sqlx::query_scalar("SELECT current_schema()::text")
        .fetch_one(pool.pool())
        .await
        .unwrap();
    assert_eq!(current_schema, schema);
    pool.close().await;
}
