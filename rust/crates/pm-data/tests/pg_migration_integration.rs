//! PostgreSQL 16 schema-migration integration coverage for `pm-data`.
//!
//! Set `PROOFMESH_DATABASE_URL` to run against a disposable schema on
//! PostgreSQL 16. `PROOFMESH_REQUIRE_PG_TEST=1` turns a missing DSN into a
//! failure instead of a skip. Set both `PROOFMESH_PG_RESTRICTED_DATABASE_URL`
//! and `PROOFMESH_PG_RESTRICTED_SCHEMA` to exercise the existing-schema path as
//! a role without database-level CREATE privilege.

use std::env;

use pm_data::{
    apply_schema_migrations, ensure_migration_schema, load_schema_bundle, MigrationError,
    PgPoolConfig, PgPoolHandle,
};
use sqlx::Row;

#[path = "common/model_tiers.rs"]
mod model_tiers;
#[path = "common/test_schema.rs"]
mod test_schema;

#[path = "pg_migration_integration/dev_0033.rs"]
mod dev_0033;

#[path = "pg_migration_integration/lease_index.rs"]
mod lease_index;

fn dsn_or_skip() -> Option<String> {
    match env::var("PROOFMESH_DATABASE_URL") {
        Ok(dsn) => Some(dsn),
        Err(_) => {
            if env::var("PROOFMESH_REQUIRE_PG_TEST").as_deref() == Ok("1") {
                panic!("PROOFMESH_REQUIRE_PG_TEST=1 requires PROOFMESH_DATABASE_URL");
            }
            eprintln!("Skipping PostgreSQL migration contract (PROOFMESH_DATABASE_URL unset)");
            None
        }
    }
}

fn unique_schema(prefix: &str) -> String {
    test_schema::unique_name(prefix)
}

async fn cleanup_schema(dsn: &str, schema: &str) {
    if let Ok(admin) = PgPoolHandle::connect(&PgPoolConfig::new(dsn)).await {
        let _ = sqlx::query(&format!("DROP SCHEMA IF EXISTS \"{schema}\" CASCADE"))
            .execute(admin.pool())
            .await;
        admin.close().await;
    }
}

async fn recorded_versions(pool: &PgPoolHandle) -> Vec<(i32, String, String)> {
    sqlx::query(
        "SELECT version, name, COALESCE(checksum, '') AS checksum \
         FROM schema_migrations ORDER BY version",
    )
    .fetch_all(pool.pool())
    .await
    .unwrap()
    .into_iter()
    .map(|row| {
        (
            row.get::<i32, _>("version"),
            row.get::<String, _>("name"),
            row.get::<String, _>("checksum"),
        )
    })
    .collect()
}

fn versions_after(bundle: &pm_domain::SchemaMigrationBundle, version: i32) -> Vec<i32> {
    bundle
        .migrations
        .iter()
        .map(|m| m.version)
        .filter(|v| *v > version)
        .collect()
}

async fn migration_snapshot(pool: &PgPoolHandle) -> (Vec<(String, String)>, Vec<String>) {
    let objects: Vec<(String, String)> = sqlx::query_as(
        "SELECT c.relname::text, c.oid::text FROM pg_catalog.pg_class c
         JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
         WHERE n.nspname = current_schema() ORDER BY c.relname",
    )
    .fetch_all(pool.pool())
    .await
    .unwrap();
    let ledger = if objects.iter().any(|(name, _)| name == "schema_migrations") {
        sqlx::query_scalar("SELECT to_jsonb(m)::text FROM schema_migrations m ORDER BY version")
            .fetch_all(pool.pool())
            .await
            .unwrap()
    } else {
        Vec::new()
    };
    (objects, ledger)
}

async fn assert_missing_baseline(pool: &PgPoolHandle, bundle: &pm_domain::SchemaMigrationBundle) {
    let before = migration_snapshot(pool).await;
    let error = apply_schema_migrations(pool, bundle, 6000.)
        .await
        .expect_err("non-empty schema without baseline must reject base replay");
    assert!(
        matches!(&error, MigrationError::Drift(message) if message.contains("baseline version 0")),
        "{error}"
    );
    assert_eq!(migration_snapshot(pool).await, before);
}

async fn run_contract(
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

async fn run_schema_bootstrap_contract(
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

async fn assert_claim_indexes(pool: &PgPoolHandle) {
    for (table, index, key, predicate) in [
        (
            "nodes",
            "nodes_by_parent",
            "parent_node_id",
            Some("parent_node_id IS NOT NULL"),
        ),
        ("node_edges", "node_edges_by_parent", "parent_id", None),
        (
            "nodes",
            "nodes_leased_by_owner",
            r#""left"(split_part(claimed_by, ':'::text, 1), 64)"#,
            Some("status = 'LEASED'::text"),
        ),
    ] {
        let (first_key, filter): (String, Option<String>) = sqlx::query_as(
            "SELECT pg_get_indexdef(indexrelid, 1, true),
                    btrim(pg_get_expr(indpred, indrelid), '()')
             FROM pg_index
             WHERE indrelid = to_regclass($1) AND indexrelid = to_regclass($2)
               AND indisready AND indisvalid AND indnkeyatts = 1",
        )
        .bind(table)
        .bind(index)
        .fetch_one(pool.pool())
        .await
        .unwrap_or_else(|err| panic!("missing or invalid index {index} on {table}: {err}"));
        assert_eq!(first_key, key, "{index}");
        assert_eq!(filter.as_deref(), predicate, "{index}");
    }
    // Migration 0044: covering summary & history indexes must be ready and valid,
    // and no index on `nodes` may reference `lease_expires_at` (preserving HOT renewals).
    for (table, index) in [
        ("nodes", "nodes_active_summary"),
        ("nodes", "nodes_open_by_task"),
        ("nodes", "nodes_id_task"),
        ("task_notes", "task_notes_task_created"),
        ("contribution_sessions", "contrib_task_activity"),
        ("dispatch_events", "dispatch_events_node_created"),
        ("external_verification_jobs", "ext_verif_jobs_task_updated"),
    ] {
        let valid: bool = sqlx::query_scalar(
            "SELECT EXISTS (
                 SELECT 1 FROM pg_index
                 WHERE indrelid = to_regclass($1) AND indexrelid = to_regclass($2)
                   AND indisready AND indisvalid
             )",
        )
        .bind(table)
        .bind(index)
        .fetch_one(pool.pool())
        .await
        .unwrap();
        assert!(valid, "missing or invalid 0044 index {index} on {table}");
    }
    let lease_expiry_indexed: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM pg_index i
         WHERE i.indrelid = to_regclass('nodes')
           AND pg_get_indexdef(i.indexrelid) LIKE '%lease_expires_at%'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(
        lease_expiry_indexed, 0,
        "nodes indexes must never include lease_expires_at (HOT invariant)"
    );
}

async fn assert_gateway_capture_retired(
    pool: &PgPoolHandle,
    expected_verification_mode: Option<&str>,
) {
    let (trigger_exists, function_exists, verification_mode, verification_fn_exists): (
        bool,
        bool,
        Option<String>,
        bool,
    ) = sqlx::query_as(
        "SELECT EXISTS (SELECT FROM pg_trigger WHERE tgrelid='runtime_settings'::regclass
                        AND tgname='capture_gateway_receipt'),
                to_regprocedure(format('%I.capture_gateway_receipt()',current_schema())) IS NOT NULL,
                (SELECT tgenabled::text FROM pg_trigger WHERE tgrelid='verifications'::regclass
                        AND tgname='capture_verification_result'),
                to_regprocedure(format('%I.capture_verification_result()',current_schema())) IS NOT NULL",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert!(
        !trigger_exists && !function_exists,
        "gateway capture still installed"
    );
    assert_eq!(
        verification_mode.as_deref(),
        expected_verification_mode,
        "unexpected verification trigger mode"
    );
    if expected_verification_mode.is_none() {
        assert!(
            !verification_fn_exists,
            "capture_verification_result() function must be dropped by migration 0038"
        );
    }
}

async fn run_restricted_role_contract(dsn: &str, schema: &str) {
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

async fn run_legacy_repair_contract(
    dsn: &str,
    bundle: &pm_domain::SchemaMigrationBundle,
    schema: &str,
) {
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(dsn))
        .await
        .unwrap();
    sqlx::query(&format!("CREATE SCHEMA \"{schema}\""))
        .execute(admin.pool())
        .await
        .unwrap();
    admin.close().await;

    let pool = PgPoolHandle::connect(&PgPoolConfig::new(dsn).with_schema(schema))
        .await
        .unwrap();
    sqlx::raw_sql(&bundle.base_schema)
        .execute(pool.pool())
        .await
        .unwrap();
    sqlx::raw_sql(&bundle.migration_table_sql)
        .execute(pool.pool())
        .await
        .unwrap();
    sqlx::raw_sql(&bundle.migration_table_upgrade_sql)
        .execute(pool.pool())
        .await
        .unwrap();
    sqlx::query("INSERT INTO schema_migrations(version,name,applied_at,checksum) VALUES(0,'base-ddl',1.0,'')")
        .execute(pool.pool()).await.unwrap();
    for migration in &bundle.migrations[..5] {
        sqlx::query(
            "INSERT INTO schema_migrations(version,name,applied_at,checksum) VALUES($1,$2,1.0,$3)",
        )
        .bind(migration.version)
        .bind(&migration.name)
        .bind(&migration.checksum)
        .execute(pool.pool())
        .await
        .unwrap();
    }
    sqlx::query("INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend) VALUES('repair_task','Demo','True','[]','lean')")
        .execute(pool.pool()).await.unwrap();
    sqlx::query("INSERT INTO nodes(node_id,task_id,statement,imports,status,version,claimed_by,lease_epoch,lease_expires_at,model_id,model_family,harness,harness_version) VALUES('repair_node','repair_task','True','[]','LEASED',3,'agent :session',7,9999999999,'model-x','family-x','codex','v1')")
        .execute(pool.pool()).await.unwrap();
    // Historical agent suffixes can exceed a B-tree entry. Migration 0041
    // must index this lease without imposing a new limit on claimed_by.
    sqlx::query(
        "INSERT INTO nodes(node_id,task_id,statement,imports,status,claimed_by,lease_epoch,lease_expires_at)
         SELECT 'long_agent','repair_task','True','[]','LEASED',
                'member:' || string_agg(md5(i::text), '' ORDER BY i), 1, 1234.5
         FROM generate_series(1,256) AS ids(i)",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    sqlx::query("INSERT INTO replan_proposals(proposal_id,task_id,target_node_id,proposer_member,child_specs,glue_proof,rationale,target_version,created_at) VALUES('repair_proposal','repair_task','repair_node','member','[]','by trivial','old version',2,1.0)")
        .execute(pool.pool()).await.unwrap();
    sqlx::query("INSERT INTO verifier_workers(worker_id,member_id,backend,last_heartbeat_at) VALUES('repair_worker','worker-owner','lean',1.0)")
        .execute(pool.pool()).await.unwrap();
    let applied = apply_schema_migrations(&pool, bundle, 2.0).await.unwrap();
    assert_eq!(applied.applied_versions, versions_after(bundle, 5));
    let dropped_owner_table: Option<String> =
        sqlx::query_scalar("SELECT to_regclass('verifier_worker_owners')::text")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert!(
        dropped_owner_table.is_none(),
        "migration 0026 must drop verifier_worker_owners after historical repair"
    );
    let proposal_status: String = sqlx::query_scalar(
        "SELECT status FROM replan_proposals WHERE proposal_id='repair_proposal'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(proposal_status, "SUPERSEDED");
    let session: (String, String, i32, String, String) = sqlx::query_as("SELECT agent_id,member_key,lease_epoch,model_family,harness FROM contribution_sessions WHERE node_id='repair_node' AND outcome='ACTIVE'")
        .fetch_one(pool.pool()).await.unwrap();
    assert_eq!(
        session,
        (
            "agent :session".into(),
            "agent".into(),
            7,
            "family-x".into(),
            "codex".into()
        )
    );
    apply_schema_migrations(&pool, bundle, 3.0).await.unwrap();
    let session_count: i64 = sqlx::query_scalar("SELECT count(*) FROM contribution_sessions WHERE node_id='repair_node' AND lease_epoch=7 AND outcome='ACTIVE'")
        .fetch_one(pool.pool()).await.unwrap();
    assert_eq!(session_count, 1, "repair migration must be idempotent");
    assert_leased_nodes_index(&pool, schema).await;
    pool.close().await;
}

async fn assert_leased_nodes_index(pool: &PgPoolHandle, schema: &str) {
    use pm_data::{queue_channel_for_schema, LeaseReclaimer, PgRepositories};

    // Check the physical key, predicate and absence of INCLUDE columns
    // independently of the planner's cost estimates on this tiny fixture.
    let valid: bool = sqlx::query_scalar(
        "SELECT indisvalid AND indisready AND indnatts = 1
             AND pg_get_indexdef(indexrelid, 1, false) = 'node_id'
             AND pg_get_expr(indpred, indrelid) = '(status = ''LEASED''::text)'
         FROM pg_index
         WHERE indexrelid = 'nodes_leased_by_id'::regclass AND indrelid = 'nodes'::regclass",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert!(valid, "expected a partial index on leased node IDs only");

    let repo = PgRepositories::new(pool.clone())
        .with_notify_channel(queue_channel_for_schema(Some(schema)));
    for (now, expected) in [(1234.0, 0), (1234.5, 1), (1235.0, 0)] {
        let report = repo.reclaim_if_leader(now).await.unwrap();
        assert!(report.acquired_lock);
        assert_eq!(report.expired_nodes, expected);
    }
    let leased: Vec<String> =
        sqlx::query_scalar("SELECT node_id FROM nodes WHERE status = 'LEASED'")
            .fetch_all(pool.pool())
            .await
            .unwrap();
    assert_eq!(leased, ["repair_node"]);
}

async fn run_task_pause_reason_contract(
    dsn: &str,
    bundle: &pm_domain::SchemaMigrationBundle,
    schema: &str,
) {
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(dsn))
        .await
        .unwrap();
    sqlx::query(&format!("CREATE SCHEMA \"{schema}\""))
        .execute(admin.pool())
        .await
        .unwrap();
    admin.close().await;

    let pool = PgPoolHandle::connect(&PgPoolConfig::new(dsn).with_schema(schema))
        .await
        .unwrap();
    let mut pre_0039 = bundle.clone();
    pre_0039.migrations.retain(|m| m.version <= 38);
    apply_schema_migrations(&pool, &pre_0039, 100.0)
        .await
        .expect("apply migrations <= 38");

    sqlx::query(
        "INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,tags,dispatch_enabled) \
         VALUES('paused_task','Demo.Paused','True','[]','lean','[\"number-theory\", \"goldbach:catalogue-paused\"]',1), \
               ('active_task','Demo.Active','True','[]','lean','[\"number-theory\"]',1)",
    )
    .execute(pool.pool())
    .await
    .unwrap();

    let upgraded = apply_schema_migrations(&pool, bundle, 101.0)
        .await
        .expect("upgrade through migration 0039");
    assert_eq!(upgraded.applied_versions, versions_after(bundle, 38));

    let paused: (i32, Option<String>, String) = sqlx::query_as(
        "SELECT dispatch_enabled, pause_reason, tags FROM tasks WHERE task_id = 'paused_task'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(paused.0, 0);
    assert_eq!(paused.1.as_deref(), Some("catalogue_paused"));
    assert_eq!(
        serde_json::from_str::<Vec<String>>(&paused.2).unwrap(),
        vec!["number-theory"]
    );

    let active: (i32, Option<String>, String) = sqlx::query_as(
        "SELECT dispatch_enabled, pause_reason, tags FROM tasks WHERE task_id = 'active_task'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(active.0, 1);
    assert_eq!(active.1, None);
    assert_eq!(
        serde_json::from_str::<Vec<String>>(&active.2).unwrap(),
        vec!["number-theory"]
    );

    // Re-running migration application and the 0039 SQL directly must both be idempotent.
    let rerun = apply_schema_migrations(&pool, bundle, 102.0)
        .await
        .expect("idempotent second migrate");
    assert!(rerun.applied_versions.is_empty());
    let sql_0039 = bundle
        .migrations
        .iter()
        .find(|m| m.version == 39)
        .expect("migration 39 present")
        .sql
        .as_str();
    sqlx::raw_sql(sql_0039)
        .execute(pool.pool())
        .await
        .expect("migration 0039 SQL is idempotent");

    let paused_after: (i32, Option<String>, String) = sqlx::query_as(
        "SELECT dispatch_enabled, pause_reason, tags FROM tasks WHERE task_id = 'paused_task'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(paused_after, paused);
    let active_after: (i32, Option<String>, String) = sqlx::query_as(
        "SELECT dispatch_enabled, pause_reason, tags FROM tasks WHERE task_id = 'active_task'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(active_after, active);

    pool.close().await;
}

#[test]
fn postgres_schema_migrations_contract() {
    let Some(dsn) = dsn_or_skip() else {
        return;
    };
    let bundle = load_schema_bundle().unwrap();
    let schema = unique_schema("pm_migrate");
    let bootstrap_schema = unique_schema("pm_migrate_bootstrap");
    let race_schema = unique_schema("pm_migrate_race");
    let repair_schema = unique_schema("pm_migrate_repair");
    let pause_reason_schema = unique_schema("pm_migrate_pause_reason");
    let dev_33_schema = unique_schema("pm_migrate_dev_33");
    let research_schema = unique_schema("pm_migrate_research_dev_33");
    let restricted = match (
        env::var("PROOFMESH_PG_RESTRICTED_DATABASE_URL"),
        env::var("PROOFMESH_PG_RESTRICTED_SCHEMA"),
    ) {
        (Ok(dsn), Ok(schema)) => Some((dsn, schema)),
        (Err(_), Err(_)) => None,
        _ => panic!(
            "set both PROOFMESH_PG_RESTRICTED_DATABASE_URL and PROOFMESH_PG_RESTRICTED_SCHEMA"
        ),
    };
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("build test runtime");

    // Clean up on failure as well as on success: a failed assertion must not
    // leave a `pm_migrate_*` schema behind to pollute later runs.
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        runtime.block_on(async {
            run_contract(&dsn, &bundle, &schema, &race_schema).await;
            run_schema_bootstrap_contract(&dsn, &bundle, &bootstrap_schema).await;
            run_legacy_repair_contract(&dsn, &bundle, &repair_schema).await;
            run_task_pause_reason_contract(&dsn, &bundle, &pause_reason_schema).await;
            dev_0033::run(&dsn, &bundle, &dev_33_schema, false).await;
            dev_0033::run(&dsn, &bundle, &research_schema, true).await;
            if let Some((restricted_dsn, restricted_schema)) = &restricted {
                run_restricted_role_contract(restricted_dsn, restricted_schema).await;
            }
        })
    }));
    runtime.block_on(async {
        cleanup_schema(&dsn, &race_schema).await;
        cleanup_schema(&dsn, &schema).await;
        cleanup_schema(&dsn, &bootstrap_schema).await;
        cleanup_schema(&dsn, &repair_schema).await;
        cleanup_schema(&dsn, &pause_reason_schema).await;
        cleanup_schema(&dsn, &dev_33_schema).await;
        cleanup_schema(&dsn, &research_schema).await;
    });
    if let Err(payload) = result {
        std::panic::resume_unwind(payload);
    }
}
