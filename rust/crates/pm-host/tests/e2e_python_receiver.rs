//! Local cross-repo fixture (reviewer X1/A2/X5): real goldbach-web receiver
//! module served over HTTP against a temp SQLite DB, driven by the Rust
//! transport tick and applying the returned verdict into the local ledger.
use pm_data::{PgPoolConfig, PgPoolHandle, PgRepositories};
use serde_json::json;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

async fn setting(pool: &PgPoolHandle, name: &str, v: serde_json::Value) {
    sqlx::query("INSERT INTO runtime_settings(name,value,version) VALUES($1,$2,1) \
                 ON CONFLICT(name) DO UPDATE SET value=excluded.value,version=runtime_settings.version+1")
        .bind(name).bind(v.to_string()).execute(pool.pool()).await.unwrap();
}

#[tokio::test]
async fn rust_transport_lands_whole_points_in_receiver_and_local_ledger() {
    let script = std::env::var("PROOFMESH_E2E_RECEIVER_SCRIPT").unwrap_or_else(|_| {
        format!(
            "{}/tests/fixtures/e2e_goldbach_receiver.py.txt",
            env!("CARGO_MANIFEST_DIR")
        )
    });
    let Ok(dsn) = std::env::var("PROOFMESH_DATABASE_URL") else {
        return;
    };
    let receiver_repo = std::env::var("PROOFMESH_E2E_RECEIVER_REPO")
        .unwrap_or_else(|_| "G:/ProofMesh项目工作区/gw507b".into());
    if !std::path::Path::new(&receiver_repo).is_dir() {
        // The receiver module lives in the goldbach-web worktree; skip where it
        // is not checked out (e.g. the ProofMesh-only CI runner).
        return;
    }
    let tmp = std::env::temp_dir().join(format!("pm_e2e_{}", std::process::id()));
    let _ = std::fs::create_dir_all(&tmp);
    let db = tmp.join("verdicts.sqlite3");
    let _ = std::fs::remove_file(&db);
    let port_file = tmp.join("port.txt");
    let _ = std::fs::remove_file(&port_file);
    let mut child = std::process::Command::new("python")
        .arg(&script)
        .arg(
            std::env::var("PROOFMESH_E2E_RECEIVER_REPO")
                .unwrap_or_else(|_| "G:/ProofMesh项目工作区/gw507b".into()),
        )
        .arg(&db)
        .arg(&port_file)
        .arg("e2e-secret")
        .spawn()
        .expect("spawn receiver");
    let port = (0..50).find_map(|_| {
        std::thread::sleep(Duration::from_millis(100));
        std::fs::read_to_string(&port_file)
            .ok()
            .and_then(|s| s.trim().parse::<u16>().ok())
    });
    let Some(port) = port else {
        let _ = child.kill();
        panic!("receiver did not start");
    };

    let schema = format!(
        "pm_report_{}_{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
        .await
        .unwrap();
    pm_data::ensure_migration_schema(&admin, &schema)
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
    setting(&pool, "goldbach_report_enabled", json!({"enabled": true})).await;
    setting(&pool, "internal_score_ledger", json!({"enabled": true})).await;
    for (uid, login, member) in [(101i64, "alice", "m-a"), (102, "bob", "m-b")] {
        sqlx::query("INSERT INTO github_members(github_id, login, member_id, roles, joined_at, legacy_blocked) VALUES($1,$2,$3,'[]',0,0)")
            .bind(uid).bind(login).bind(member).execute(pool.pool()).await.unwrap();
    }
    let item = json!({
        "receipt_key": "sub-1", "task_id": "L-g1",
        "ratio_vector": {"m-a": 0.6, "m-b": 0.4}, "captured_at": 1.0,
        "confirmed": false, "confirmed_points": 0.0,
        "desk": "D1", "gap": "L-g1", "run_id": 42, "version": 1,
        "total_points": 100.0, "reported": false, "report_attempts": 0, "report_stuck": false,
    });
    setting(
        &pool,
        "problem_pass_staging",
        json!({"schema_version": 2, "captured_at": 1.0, "items": [item]}),
    )
    .await;

    let repo = PgRepositories::new(pool.clone());
    let client = reqwest::Client::new();
    let advanced = pm_host::proofmesh_report::report_tick(
        &pool,
        &repo,
        &client,
        &format!("http://127.0.0.1:{port}"),
        b"e2e-secret",
        101,
        1_700_000_100.,
    )
    .await
    .unwrap();
    assert_eq!(advanced, 1);

    // Local ledger: whole points, not 1e-6 units.
    let events: Vec<(String, f64)> = sqlx::query_as(
        "SELECT member_id, points FROM internal_score_events WHERE source='problem_pass' ORDER BY member_id")
        .fetch_all(pool.pool()).await.unwrap();
    assert_eq!(
        events,
        vec![("m-a".to_string(), 60.0), ("m-b".to_string(), 40.0)]
    );

    // Main-site ledger (real receiver sqlite): authoritative whole points.
    let out = std::process::Command::new("python")
        .args(["-X", "utf8", "-c", "import sqlite3,sys; c=sqlite3.connect(sys.argv[1]); print(list(c.execute('SELECT github_uid, points FROM point_adjustments ORDER BY github_uid')))", db.to_str().unwrap()])
        .output()
        .expect("python query");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let out = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.trim(), "[(101, 60), (102, 40)]");
    let _ = child.kill();
    let _ = child.wait();
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
}
