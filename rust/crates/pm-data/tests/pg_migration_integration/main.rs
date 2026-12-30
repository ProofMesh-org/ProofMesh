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

mod bootstrap;
mod cooldown;
mod dev_0033;
mod fresh;
mod lease_index;
#[path = "../common/model_tiers.rs"]
mod model_tiers;
#[path = "../common/test_schema.rs"]
mod test_schema;
mod upgrades;

use bootstrap::{run_restricted_role_contract, run_schema_bootstrap_contract};
use fresh::run_contract;
use upgrades::{run_legacy_repair_contract, run_task_pause_reason_contract};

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

#[tokio::test]
async fn upgrade_0048_adopts_one_live_final_without_reviving_expired_or_draft_jobs() {
    let Some(dsn) = dsn_or_skip() else { return };
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
        .await
        .unwrap();
    let schema = test_schema::create(&admin, "pm_upgrade_final").await;
    admin.close().await;
    let pool = PgPoolHandle::connect(&PgPoolConfig::new(&dsn).with_schema(&schema))
        .await
        .unwrap();
    let bundle = load_schema_bundle().unwrap();
    let mut previous = bundle.clone();
    previous.migrations.retain(|m| m.version <= 47);
    apply_schema_migrations(&pool, &previous, 1.).await.unwrap();
    sqlx::raw_sql(
        "INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend)
         VALUES ('t','Demo','True','[]','lean');
         INSERT INTO nodes(node_id,task_id,statement,imports,status,lease_epoch,claimed_by,lease_expires_at)
         SELECT id,'t','True','[]','LEASED',1,'Ada:1',CASE WHEN id='expired' THEN 1 ELSE 9000000000 END
         FROM unnest(ARRAY['live','draft','expired','unknown']) AS id;
         INSERT INTO external_verification_jobs(job_id,operation,node_id,task_id,node_version,
          lease_epoch,agent_id,member_id,authenticated_member,submission_id,request_digest,
          payload_json,verifier_target,verifier_request_id,verifier_request_json,created_at,updated_at)
         SELECT 'vj_'||md5(i::text),CASE WHEN id='draft' THEN 'verify_draft' ELSE 'submit_proof' END,
               id,'t',1,1,'Ada:1','Ada','Ada',i::text,'digest','{}','trusted',
               CASE WHEN i IN (1,5) THEN 'pending-' ELSE 'accepted-' END||i,'{}',i,i
         FROM (VALUES(1,'live'),(2,'live'),(3,'expired'),(4,'draft'),(5,'unknown')) AS jobs(i,id)"
    ).execute(pool.pool()).await.unwrap();
    apply_schema_migrations(&pool, &bundle, 2.).await.unwrap();
    // Adoption and the later tree indexes must succeed in the same upgrade.
    let indexes: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM pg_index
         WHERE indrelid='nodes'::regclass AND indisvalid
           AND indexrelid IN ('nodes_active_branch_page'::regclass,
                              'nodes_active_task_page'::regclass,
                              'nodes_replanned_task'::regclass)",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(indexes, 3);
    assert!(apply_schema_migrations(&pool, &bundle, 3.)
        .await
        .unwrap()
        .applied_versions
        .is_empty());
    let adopted:Vec<(String,String)>=sqlx::query_as(
        "SELECT n.node_id,j.submission_id FROM nodes n JOIN external_verification_jobs j ON j.job_id=n.verifying_job_id
         WHERE n.status='VERIFYING' ORDER BY n.node_id"
    ).fetch_all(pool.pool()).await.unwrap();
    assert_eq!(
        adopted,
        vec![("live".into(), "2".into()), ("unknown".into(), "5".into())]
    );
    pool.close().await;
    cleanup_schema(&dsn, &schema).await;
}
