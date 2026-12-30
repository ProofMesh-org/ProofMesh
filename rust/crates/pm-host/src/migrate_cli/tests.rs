use super::*;
use pm_data::{load_schema_bundle, PgPoolHandle};
use std::time::Duration;

fn args(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_string()).collect()
}

#[test]
fn parses_migrate_flag_and_alias() {
    assert_eq!(parse_args(args(&[])), Ok(CliCommand::Serve));
    assert_eq!(parse_args(args(&["--migrate"])), Ok(CliCommand::Migrate));
    assert_eq!(parse_args(args(&["migrate"])), Ok(CliCommand::Migrate));
    assert_eq!(
        parse_args(args(&["--check-migrations"])),
        Ok(CliCommand::CheckMigrations)
    );
    assert_eq!(
        parse_args(args(&["--prepare-lease-index"])),
        Ok(CliCommand::PrepareLeaseIndex)
    );
    assert!(parse_args(args(&["--prepare-lease-index", "--migrate"])).is_err());
    assert!(parse_args(args(&["--check-migrations", "--prepare-lease-index"])).is_err());
    assert!(parse_args(args(&["--check-migrations", "--migrate"])).is_err());
    assert!(parse_args(args(&["--migrate", "--check-migrations"])).is_err());
}

#[test]
fn migration_schema_matches_host_and_accepts_legacy_environment() {
    let config = MigrationConfig::from_lookup(|key| match key {
        "PROOFMESH_DATABASE_URL" => Some("postgresql:///proofmesh".into()),
        "PROOFMESH_DB_SCHEMA" => Some("tenant_legacy".into()),
        _ => None,
    })
    .expect("legacy schema config");
    assert_eq!(config.pool.schema.as_deref(), Some("tenant_legacy"));

    let error = match MigrationConfig::from_lookup(|key| match key {
        "PROOFMESH_DATABASE_URL" => Some("postgresql:///proofmesh".into()),
        "PROOFMESH_RUST_PG_SCHEMA" => Some("tenant_rust".into()),
        "PROOFMESH_DB_SCHEMA" => Some("tenant_legacy".into()),
        _ => None,
    }) {
        Ok(_) => panic!("conflicting schemas must fail"),
        Err(error) => error,
    };
    assert!(error.contains("conflicting PostgreSQL schemas"));
}

#[test]
fn migration_lock_timeout_defaults_and_accepts_postgres_range() {
    let config = MigrationConfig::from_lookup(|key| match key {
        "PROOFMESH_DATABASE_URL" => Some("postgresql:///proofmesh".into()),
        _ => None,
    })
    .expect("default timeout config");
    assert_eq!(config.lock_timeout_ms, DEFAULT_MIGRATION_LOCK_TIMEOUT_MS);

    assert_eq!(parse_migration_lock_timeout_ms("1").unwrap(), 1);
    assert_eq!(
        parse_migration_lock_timeout_ms(&MAX_MIGRATION_LOCK_TIMEOUT_MS.to_string()).unwrap(),
        MAX_MIGRATION_LOCK_TIMEOUT_MS
    );
}

#[test]
fn migration_lock_timeout_rejects_zero_overflow_and_non_integer() {
    for raw in ["0", "2147483648", "-1", "1.5", "abc", ""] {
        assert!(
            parse_migration_lock_timeout_ms(raw).is_err(),
            "unexpectedly accepted {raw:?}"
        );
    }
}

#[test]
fn migration_statement_timeout_zero_inherits_server_default() {
    let zero = MigrationConfig::from_lookup(|key| match key {
        "PROOFMESH_DATABASE_URL" => Some("postgresql:///proofmesh".into()),
        "PROOFMESH_RUST_PG_STATEMENT_TIMEOUT_MS" => Some("0".into()),
        _ => None,
    })
    .expect("zero statement timeout should map to None");
    assert_eq!(zero.pool.statement_timeout, None);

    let positive = MigrationConfig::from_lookup(|key| match key {
        "PROOFMESH_DATABASE_URL" => Some("postgresql:///proofmesh".into()),
        "PROOFMESH_RUST_PG_STATEMENT_TIMEOUT_MS" => Some("5000".into()),
        _ => None,
    })
    .expect("positive statement timeout should parse");
    assert_eq!(
        positive.pool.statement_timeout,
        Some(Duration::from_millis(5000))
    );
}

#[tokio::test]
async fn migration_entrypoint_repairs_legacy_schema_before_startup() {
    let Ok(dsn) = std::env::var("PROOFMESH_DATABASE_URL") else {
        eprintln!("Skipping pm-host migration-entrypoint contract (PROOFMESH_DATABASE_URL unset)");
        return;
    };
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
        .await
        .unwrap();
    let schema = crate::tests::create_test_schema(&admin, "pm_host_migrate").await;
    admin.close().await;

    let config = MigrationConfig::from_lookup(|key| match key {
        "PROOFMESH_DATABASE_URL" => Some(dsn.clone()),
        "PROOFMESH_DB_SCHEMA" => Some(schema.clone()),
        _ => None,
    })
    .expect("legacy non-public schema config");
    let bundle = load_schema_bundle().expect("embedded migration bundle");
    let latest_version = bundle
        .migrations
        .last()
        .expect("migrations present")
        .version;
    let pool_config = config.pool.clone();
    let pool = PgPoolHandle::connect(&pool_config).await.unwrap();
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
    sqlx::query(
        "INSERT INTO schema_migrations(version,name,applied_at,checksum) VALUES(0,'base-ddl',1.0,'')",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    for migration in &bundle.migrations[..5] {
        sqlx::raw_sql(&migration.sql)
            .execute(pool.pool())
            .await
            .unwrap();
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
    sqlx::query("INSERT INTO nodes(node_id,task_id,statement,imports,status,version,claimed_by,lease_epoch,lease_expires_at,model_id,model_family,harness,harness_version) VALUES('repair_node','repair_task','True','[]','LEASED',3,'agent:session',7,9999999999,'model-x','family-x','codex','v1')")
        .execute(pool.pool()).await.unwrap();
    sqlx::query("INSERT INTO replan_proposals(proposal_id,task_id,target_node_id,proposer_member,child_specs,glue_proof,rationale,target_version,created_at) VALUES('repair_proposal','repair_task','repair_node','member','[]','by trivial','old version',2,1.0)")
        .execute(pool.pool()).await.unwrap();
    sqlx::query("INSERT INTO verifier_workers(worker_id,member_id,backend,last_heartbeat_at) VALUES('repair_worker','worker-owner','lean',1.0)")
        .execute(pool.pool()).await.unwrap();
    pool.close().await;

    let applied = run_migration(&config).await.unwrap_or_else(|failure| {
        panic!(
            "migration entrypoint failed ({}): {}",
            failure.exit_code, failure.message
        )
    });
    assert_eq!(
        applied.applied_versions,
        bundle.migrations[5..]
            .iter()
            .map(|m| m.version)
            .collect::<Vec<_>>()
    );
    assert_eq!(applied.highest_version, latest_version);

    let pool = PgPoolHandle::connect(&pool_config).await.unwrap();
    for table in [
        "verifier_workers",
        "verifier_worker_owners",
        "verification_jobs",
        "public_verification_jobs",
        "certificate_jobs",
        "module_build_jobs",
    ] {
        let exists: Option<String> = sqlx::query_scalar("SELECT to_regclass($1)::text")
            .bind(table)
            .fetch_one(pool.pool())
            .await
            .unwrap();
        assert!(exists.is_none(), "migration 0026 must drop {table}");
    }
    let proposal_status: String = sqlx::query_scalar(
        "SELECT status FROM replan_proposals WHERE proposal_id='repair_proposal'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(proposal_status, "SUPERSEDED");
    let session_count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM contribution_sessions WHERE node_id='repair_node' AND lease_epoch=7 AND outcome='ACTIVE'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(session_count, 1);
    pool.close().await;

    let again = run_migration(&config).await.unwrap();
    assert!(again.applied_versions.is_empty());
    assert_eq!(again.highest_version, latest_version);
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
        .await
        .unwrap();
    sqlx::query(&format!("DROP SCHEMA IF EXISTS \"{schema}\" CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
    admin.close().await;
}
