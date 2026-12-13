#[path = "cases/transaction.rs"]
mod transaction;

use pm_data::{
    apply_schema_migrations, ensure_migration_schema, load_schema_bundle, PgPoolConfig,
    PgPoolHandle,
};
use serde_json::Value;
use sha2::{Digest, Sha256};
use sqlx::{sqlite::SqliteConnectOptions, Connection, SqliteConnection};
use std::{
    path::Path,
    process::{Command, Output},
    sync::atomic::{AtomicUsize, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

fn cli_command() -> Command {
    let binary = std::env::var_os("PM_NATIVE_TEST_DIR")
        .map(|dir| Path::new(&dir).join("pm-sqlite-import"))
        .unwrap_or_else(|| Path::new(env!("CARGO_BIN_EXE_pm-sqlite-import")).to_owned());
    Command::new(binary)
}

fn invoke(path: &Path, schema: &str, mode: &str) -> Output {
    cli_command()
        .args(["--sqlite"])
        .arg(path)
        .args(["--schema", schema, "--batch-size", "1", mode])
        .output()
        .unwrap()
}
fn success(out: Output) -> Value {
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap()
}
async fn snapshot(path: &Path, sql: &str) {
    let mut conn = SqliteConnection::connect_with(
        &SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true),
    )
    .await
    .unwrap();
    sqlx::raw_sql(sql).execute(&mut conn).await.unwrap();
    conn.close().await.unwrap();
}
#[tokio::test]
async fn source_only_preflight_is_read_only() {
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("snapshot.db");
    snapshot(&file,"CREATE TABLE runtime_settings(name TEXT,value TEXT,version INT); INSERT INTO runtime_settings VALUES('test','private-value',1)").await;
    let prior = std::fs::read(&file).unwrap();
    let report = success(invoke(&file, "unused", "--dry-run"));
    assert_eq!(report["source"]["runtime_settings"][0], 1);
    assert!(!report.to_string().contains("private-value"));
    assert_eq!(std::fs::read(&file).unwrap(), prior);
    std::fs::write(tmp.path().join("snapshot.db-wal"), []).unwrap();
    assert!(!invoke(&file, "unused", "--dry-run").status.success());
    let missing = tmp.path().join("absent.db");
    assert!(!invoke(&missing, "unused", "--import").status.success());
    assert!(!missing.exists());
}

#[tokio::test]
async fn atomic_import_and_read_only_verification() {
    isolated(exercise).await;
}

#[tokio::test]
async fn legacy_settings_respect_snapshot_precedence() {
    isolated(exercise_settings).await;
}

async fn isolated(case: impl AsyncFnOnce(&str, PgPoolHandle) + 'static) {
    let Ok(dsn) = std::env::var("PROOFMESH_DATABASE_URL") else {
        assert_ne!(
            std::env::var("PROOFMESH_REQUIRE_PG_TEST").as_deref(),
            Ok("1")
        );
        eprintln!("Skipping PostgreSQL importer scenario (PROOFMESH_DATABASE_URL unset)");
        return;
    };
    // Parallel cases can observe the same clock tick in this process.
    static NEXT_CASE: AtomicUsize = AtomicUsize::new(0);
    let schema = format!(
        "pm_import_{}_{}_{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos(),
        NEXT_CASE.fetch_add(1, Ordering::Relaxed)
    );
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
        .await
        .unwrap();
    let version: String = sqlx::query_scalar("SHOW server_version_num")
        .fetch_one(admin.pool())
        .await
        .unwrap();
    assert_eq!(
        version.parse::<u32>().unwrap() / 10000,
        16,
        "PG16 integration fixture required"
    );
    ensure_migration_schema(&admin, &schema).await.unwrap();
    let pool = PgPoolHandle::connect(&PgPoolConfig::new(&dsn).with_schema(&schema))
        .await
        .unwrap();
    let work = tokio::task::LocalSet::new();
    let name = schema.clone();
    let test = work.spawn_local(async move {
        apply_schema_migrations(&pool, &load_schema_bundle().unwrap(), 1.)
            .await
            .unwrap();
        case(&name, pool).await;
    });
    let result = work.run_until(test).await;
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
    result.unwrap();
}
async fn exercise(schema: &str, pool: PgPoolHandle) {
    let db = pool.pool();
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("fixture.db");
    snapshot(&file, include_str!("fixtures/empty.sql")).await;
    success(invoke(&file, schema, "--import"));
    let file = tmp.path().join("boundary.db");
    snapshot(&file, include_str!("fixtures/boundary.sql")).await;
    let checksum = || Sha256::digest(std::fs::read(&file).unwrap());
    let prior = checksum();
    sqlx::query("SELECT setval('global_notices_id_seq',37,true)")
        .execute(db)
        .await
        .unwrap();
    // runtime_settings follows global_notices in the copy order.
    sqlx::query(
        "ALTER TABLE runtime_settings ADD CONSTRAINT fixture_abort CHECK(name <> 'fixture')",
    )
    .execute(db)
    .await
    .unwrap();
    let failed = invoke(&file, schema, "--import");
    assert!(!failed.status.success());
    assert!(
        String::from_utf8_lossy(&failed.stderr).contains("check constraint failed"),
        "{}",
        String::from_utf8_lossy(&failed.stderr)
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM global_notices")
            .fetch_one(db)
            .await
            .unwrap(),
        0
    );
    assert_eq!(
        sqlx::query_as::<_, (i64, bool)>("SELECT last_value,is_called FROM global_notices_id_seq")
            .fetch_one(db)
            .await
            .unwrap(),
        (37, true)
    );
    sqlx::query("ALTER TABLE runtime_settings DROP CONSTRAINT fixture_abort")
        .execute(db)
        .await
        .unwrap();
    let mut raced = std::thread::scope(|scope| {
        let run = || invoke(&file, schema, "--import");
        let other = scope.spawn(run);
        [run(), other.join().unwrap()]
    });
    raced.sort_by_key(|output| !output.status.success());
    let [winner, loser] = raced;
    assert!(!loser.status.success());
    assert!(String::from_utf8_lossy(&loser.stderr).contains("non-empty target"));
    let report = success(winner);
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT node_id FROM nodes ORDER BY seq")
            .fetch_all(db)
            .await
            .unwrap(),
        ["root", "child"]
    );
    assert_eq!(report["sequences"]["global_notices.id"], 56);
    assert_eq!(
        sqlx::query_scalar::<_, String>(
            "SELECT hardware::text FROM verifier_workers WHERE worker_id='anonymous'"
        )
        .fetch_one(db)
        .await
        .unwrap(),
        "null"
    );
    assert_eq!(
        sqlx::query_scalar::<_, Vec<u8>>("SELECT inventory FROM verifier_inventory_parts")
            .fetch_one(db)
            .await
            .unwrap(),
        [0, 255, 24]
    );
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT tier FROM verifier_admissions")
            .fetch_one(db)
            .await
            .unwrap(),
        "basic"
    );
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT parent_node_id FROM nodes WHERE node_id='child'")
            .fetch_one(db)
            .await
            .unwrap(),
        "root"
    );
    assert_eq!(report["tables"]["proposal_attempts"]["rows"], 2);
    assert_eq!(report["tables"]["verifier_worker_owners"]["rows"], 3);
    assert_eq!(
        sqlx::query_scalar::<_, String>(
            "SELECT member_id FROM verifier_worker_owners WHERE worker_id='active'"
        )
        .fetch_one(db)
        .await
        .unwrap(),
        "original"
    );
    assert_eq!(sqlx::query_scalar::<_,String>("SELECT tgenabled::text FROM pg_trigger WHERE tgrelid='verification_jobs'::regclass AND tgname='capture_verification_event'").fetch_one(db).await.unwrap(),"D");
    assert!(!invoke(&file, schema, "--import").status.success());
    let verified = success(invoke(&file, schema, "--verify-only"));
    assert_eq!(report["tables"], verified["tables"]);
    sqlx::query(
        "UPDATE verifier_worker_owners SET member_id='changed' WHERE worker_id='anonymous'",
    )
    .execute(db)
    .await
    .unwrap();
    assert!(!invoke(&file, schema, "--verify-only").status.success());
    assert_eq!(prior, checksum());
}

async fn exercise_settings(schema: &str, pool: PgPoolHandle) {
    let db = pool.pool();
    let tmp = tempfile::tempdir().unwrap();
    let external = tmp.path().join("external.db");
    snapshot(&external, include_str!("fixtures/historical.sql")).await;
    snapshot(
        &external,
        "INSERT INTO runtime_settings VALUES('policy','{}',4)",
    )
    .await;
    let sidecar = tmp.path().join("external.db.goldbach-pool.json");
    let invoke_external = |mode: &str| {
        cli_command()
            .arg("--sqlite")
            .arg(&external)
            .args(["--schema", schema, mode, "--legacy-state-dir"])
            .arg(tmp.path())
            .output()
            .unwrap()
    };
    std::fs::write(&sidecar, "[]").unwrap();
    assert!(!invoke_external("--import").status.success());
    #[cfg(unix)]
    {
        std::fs::remove_file(&sidecar).unwrap();
        std::os::unix::fs::symlink(&external, &sidecar).unwrap();
        assert!(!invoke_external("--dry-run").status.success());
        std::fs::remove_file(&sidecar).unwrap();
    }
    std::fs::write(&sidecar, r#"{"ids":["fixture"]}"#).unwrap();
    std::fs::write(tmp.path().join("proofmesh.state.goldbach-pool.json"), "{}").unwrap();
    std::fs::write(
        tmp.path().join("proofmesh.state.goldbach-policy.json"),
        r#"{"mode":"disabled"}"#,
    )
    .unwrap();
    assert_eq!(
        success(invoke_external("--dry-run"))["legacy_keys"],
        serde_json::json!(["policy", "pool"])
    );
    success(invoke_external("--import"));
    success(invoke_external("--verify-only"));
    let settings: Vec<(String, String, i64)> = sqlx::query_as(
        "SELECT name,value,version FROM runtime_settings
        WHERE name IN ('policy','pool') ORDER BY name",
    )
    .fetch_all(db)
    .await
    .unwrap();
    assert_eq!(
        settings,
        vec![
            ("policy".into(), "{}".into(), 4),
            ("pool".into(), r#"{"ids":["fixture"]}"#.into(), 1)
        ]
    );
    std::fs::write(&sidecar, "{}").unwrap();
    assert!(!invoke_external("--verify-only").status.success());
}
