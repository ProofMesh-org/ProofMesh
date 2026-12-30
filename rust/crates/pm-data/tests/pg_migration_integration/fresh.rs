use super::*;

pub(super) async fn run_contract(
    dsn: &str,
    bundle: &pm_domain::SchemaMigrationBundle,
    schema: &str,
    race_schema: &str,
) {
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(dsn))
        .await
        .unwrap();

    // Ordinary pools require the schema to exist and never create it.
    sqlx::query(&format!("CREATE SCHEMA \"{schema}\""))
        .execute(admin.pool())
        .await
        .unwrap();
    let config = PgPoolConfig::new(dsn).with_schema(schema);
    let pool = PgPoolHandle::connect(&config).await.unwrap();
    let current_schema: String = sqlx::query_scalar("SELECT current_schema()::text")
        .fetch_one(pool.pool())
        .await
        .unwrap();
    assert_eq!(current_schema, schema);

    // An empty database bootstraps the current base shape and every migration.
    let fresh = apply_schema_migrations(&pool, bundle, 1234.5)
        .await
        .expect("fresh apply");
    let versions = versions_after(bundle, bundle.baseline.version);
    let latest = *versions.last().unwrap();
    assert_eq!(fresh.applied_versions, versions);
    assert!(fresh.adopted_versions.is_empty());
    assert_eq!(fresh.highest_version, latest);
    assert!(!fresh.baseline_recorded);

    let recorded = recorded_versions(&pool).await;
    assert_eq!(
        recorded.iter().map(|row| row.0).collect::<Vec<_>>(),
        std::iter::once(0)
            .chain(versions.iter().copied())
            .collect::<Vec<_>>()
    );
    assert_eq!(recorded[0], (0, "base-ddl".to_string(), String::new()));

    assert_claim_indexes(&pool).await;

    // Base DDL + all migrations leave core tables (including
    // internal_score_events per DEC-07 Option A and active failure_aggregates)
    // present and all retired legacy/verifier/patrol/outbox/exploration tables
    // dropped (including after a second migrate run).
    for relation in [
        "nodes",
        "nodes_leased_by_id",
        "tasks",
        "schema_migrations",
        "runtime_settings",
        "global_notices",
        "internal_score_events",
        "failure_aggregates",
        "external_verification_jobs",
        "pm_delivery_verifications",
        "github_device_flows",
        "task_merge_retries",
        "lease_preemption_requests",
    ] {
        let found: Option<String> = sqlx::query_scalar("SELECT to_regclass($1)::text")
            .bind(relation)
            .fetch_one(pool.pool())
            .await
            .unwrap();
        assert!(found.is_some(), "missing relation {relation}");
    }
    for retired in [
        "oauth_clients",
        "oauth_authorization_codes",
        "oauth_tokens",
        "invite_codes",
        "github_requests",
        "github_policy",
        "github_legacy_usage",
        "github_devices",
        "github_audit",
        "verifier_worker_owners",
        "verifier_worker_instances",
        "verifier_workers",
        "verifier_legacy_handoffs",
        "verifier_member_cooldowns",
        "verifier_health_events",
        "verifier_inventory_parts",
        "verifier_admissions",
        "verifier_admission_challenges",
        "verification_result_cache",
        "verifier_consistency",
        "verifier_member_circuits",
        "proofmesh_metrics",
        "verifier_modules",
        "certificate_jobs",
        "public_verification_jobs",
        "verification_jobs",
        "verification_attempts",
        "verification_attempt_receipts",
        "module_build_jobs",
        "verifier_host",
        "patrol_candidates",
        "node_summary_changes",
        "failure_evidence",
        "proposal_attempts",
        "submission_attempts",
        "node_event_outbox",
        "exploration_settings",
        "exploration_decisions",
        "explorations",
        "exploration_grants",
        "exploration_events",
    ] {
        let found: Option<String> = sqlx::query_scalar("SELECT to_regclass($1)::text")
            .bind(retired)
            .fetch_one(pool.pool())
            .await
            .unwrap();
        assert!(found.is_none(), "retired table {retired} must be dropped");
    }
    let pat_columns: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM information_schema.columns \
          WHERE table_schema = current_schema() AND table_name = 'member_tokens' \
            AND column_name IN ('label', 'expires_at')",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(pat_columns, 2, "migration 25 PAT columns missing");
    let retired_columns: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM information_schema.columns \
          WHERE table_schema = current_schema() \
            AND ((table_name = 'member_tokens' AND column_name = 'invite_id') \
              OR (table_name = 'github_members' AND column_name = 'legacy_blocked'))",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(
        retired_columns, 0,
        "migration 25 retired identity columns must be dropped"
    );
    let audit_trigger_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) \
           FROM pg_trigger t \
           JOIN pg_class c ON c.oid = t.tgrelid \
           JOIN pg_namespace n ON n.oid = c.relnamespace \
          WHERE t.tgname = 'internal_score_events_append_only_trigger' \
            AND NOT t.tgisinternal \
            AND n.nspname = current_schema() \
            AND c.relname = 'internal_score_events'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(
        audit_trigger_count, 1,
        "append-only audit trigger was not installed"
    );
    assert_gateway_capture_retired(&pool, None).await;
    let retired_summary_trigger_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) \
           FROM pg_trigger t \
           JOIN pg_class c ON c.oid = t.tgrelid \
           JOIN pg_namespace n ON n.oid = c.relnamespace \
          WHERE t.tgname = 'summary_on_insert' \
            AND NOT t.tgisinternal \
            AND n.nspname = current_schema() \
            AND c.relname = 'nodes'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(
        retired_summary_trigger_count, 0,
        "summary_on_insert trigger must be dropped by migration 0020"
    );

    // A second run observes every recorded version and is a no-op.
    let second = apply_schema_migrations(&pool, bundle, 2000.0)
        .await
        .expect("second apply");
    assert!(second.applied_versions.is_empty());
    assert!(second.adopted_versions.is_empty());
    assert_eq!(second.highest_version, latest);
    assert!(second.baseline_recorded);
    model_tiers::check(&pool, bundle).await;
    for retired in [
        "verification_jobs",
        "patrol_candidates",
        "node_summary_changes",
        "submission_attempts",
        "node_event_outbox",
        "explorations",
    ] {
        let resurrected: Option<String> = sqlx::query_scalar("SELECT to_regclass($1)::text")
            .bind(retired)
            .fetch_one(pool.pool())
            .await
            .unwrap();
        assert!(
            resurrected.is_none(),
            "second apply must not resurrect dropped table {retired}"
        );
    }

    // Empty-board housekeeping must really acquire leadership. A standby
    // returning zero would not demonstrate that the migrated schema works.
    use pm_data::{LeaseReclaimer, PgRepositories};
    let repo = PgRepositories::new(pool.clone());
    for now in [2001., 2002.] {
        let report = repo.reclaim_if_leader(now).await.unwrap();
        assert!(report.acquired_lock);
        assert_eq!(report.total_reclaimed(), 0);
    }
    assert_eq!(recorded_versions(&pool).await, recorded);

    // A local successor catches accidental caps on the number of pending migrations.
    // Never write the test-only definition into the distributed bundle.
    let mut extended = bundle.clone();
    let name = "test-append-only";
    let sql = "CREATE TABLE IF NOT EXISTS migration_append_test(id INTEGER PRIMARY KEY)";
    extended
        .migrations
        .push(pm_domain::SchemaMigrationDefinition {
            version: latest + 1,
            name: name.into(),
            sql: sql.into(),
            checksum: pm_data::migration_checksum(name, sql),
        });
    let appended = apply_schema_migrations(&pool, &extended, 2400.)
        .await
        .unwrap();
    assert_eq!(appended.applied_versions, [latest + 1]);
    let present: bool = sqlx::query_scalar(
        "SELECT to_regclass(current_schema() || '.migration_append_test') IS NOT NULL",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert!(
        present,
        "the appended migration must execute during upgrade"
    );

    // A row recorded by an older build without checksums is adopted in place.
    sqlx::query("UPDATE schema_migrations SET checksum='' WHERE version=2")
        .execute(pool.pool())
        .await
        .unwrap();
    let adopted = apply_schema_migrations(&pool, &extended, 3000.0)
        .await
        .expect("adopt apply");
    assert!(adopted.applied_versions.is_empty());
    assert_eq!(adopted.adopted_versions, vec![2]);
    assert_eq!(adopted.highest_version, latest + 1);

    // Drift: editing an applied migration must fail with version and both
    // checksums, and must roll the attempt back untouched.
    sqlx::query("UPDATE schema_migrations SET checksum='corrupted-checksum' WHERE version=1")
        .execute(pool.pool())
        .await
        .unwrap();
    let error = apply_schema_migrations(&pool, &extended, 4000.0)
        .await
        .expect_err("drift must fail");
    match error {
        MigrationError::Drift(message) => {
            assert!(message.contains('1'), "drift message: {message}");
            assert!(
                message.contains("corrupted-checksum"),
                "drift message: {message}"
            );
            assert!(
                message.contains(&bundle.migrations[0].checksum),
                "drift message: {message}"
            );
        }
        other => panic!("expected drift, got {other:?}"),
    }
    let still_corrupted: String =
        sqlx::query_scalar("SELECT checksum FROM schema_migrations WHERE version=1")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(still_corrupted, "corrupted-checksum");
    pool.close().await;

    // Two pools racing on one fresh schema serialize on the advisory lock and
    // together apply each version exactly once.
    sqlx::query(&format!("CREATE SCHEMA {race_schema}"))
        .execute(admin.pool())
        .await
        .unwrap();
    let race_config = PgPoolConfig::new(dsn).with_schema(race_schema);
    let first_pool = PgPoolHandle::connect(&race_config).await.unwrap();
    let second_pool = PgPoolHandle::connect(&race_config).await.unwrap();
    let (first, second) = tokio::join!(
        apply_schema_migrations(&first_pool, bundle, 5000.0),
        apply_schema_migrations(&second_pool, bundle, 5000.0),
    );
    let first = first.expect("first concurrent apply");
    let second = second.expect("second concurrent apply");
    assert_eq!(
        first.applied_versions.len() + second.applied_versions.len(),
        versions.len(),
        "exactly one racer must apply every migration"
    );
    assert!(
        first.applied_versions.is_empty() || second.applied_versions.is_empty(),
        "one racer must observe the other's committed rows"
    );
    assert_eq!(first.highest_version, latest);
    assert_eq!(second.highest_version, latest);
    let race_rows = recorded_versions(&first_pool).await;
    assert_eq!(race_rows, recorded, "concurrent and fresh ledgers differ");
    second_pool.close().await;

    // Restore simulations on the disposable, fully migrated schema. Losing
    // just version 0 used to recreate retired tables and report a no-op.
    sqlx::query("DELETE FROM schema_migrations WHERE version = 0")
        .execute(first_pool.pool())
        .await
        .unwrap();
    assert_missing_baseline(&first_pool, bundle).await;

    // A missing ledger or a newly created empty one cannot authorize base
    // replay in a schema that still contains application tables.
    sqlx::query("ALTER TABLE schema_migrations RENAME TO saved_migrations")
        .execute(first_pool.pool())
        .await
        .unwrap();
    assert_missing_baseline(&first_pool, bundle).await;
    sqlx::raw_sql(&bundle.migration_table_sql)
        .execute(first_pool.pool())
        .await
        .unwrap();
    assert_missing_baseline(&first_pool, bundle).await;
    first_pool.close().await;
    admin.close().await;
}
