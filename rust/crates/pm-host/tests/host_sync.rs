#![cfg(unix)]
#[path = "support/goldbach.rs"]
mod goldbach;

use async_trait::async_trait;
use pm_data::{PgPoolConfig, PgPoolHandle};
use pm_host::host_sync::{tick, Reader};
use pm_service::goldbach::catalogue::ReadError;
use serde_json::{json, Value};
use std::{
    process::Command,
    time::{SystemTime, UNIX_EPOCH},
};
use tokio::sync::Barrier;

fn host_command() -> Command {
    Command::new(goldbach::staged_path(
        "host-cli",
        env!("CARGO_BIN_EXE_pm-host"),
    ))
}

struct Race(Barrier);
#[async_trait]
impl Reader for Race {
    async fn catalogue(&self) -> Result<Value, ReadError> {
        self.0.wait().await;
        Ok(json!({"gaps":[]}))
    }
    async fn detail(&self, _: &str) -> Result<Value, ReadError> {
        panic!("unexpected detail")
    }
}
struct Outage;
#[async_trait]
impl Reader for Outage {
    async fn catalogue(&self) -> Result<Value, ReadError> {
        Err(ReadError::Unavailable)
    }
    async fn detail(&self, id: &str) -> Result<Value, ReadError> {
        Ok(json!({"id":id,"module":"Synthetic","statement":"True","proved":false}))
    }
}
#[tokio::test]
async fn host_tick_preview_apply_restart_and_contention() {
    let Ok(dsn) = std::env::var("PROOFMESH_DATABASE_URL") else {
        assert_ne!(
            std::env::var("PROOFMESH_REQUIRE_PG_TEST").as_deref(),
            Ok("1")
        );
        return;
    };
    let schema = format!(
        "pm_hosttick_{}_{}",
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
    let config = PgPoolConfig::new(&dsn).with_schema(&schema);
    let local = tokio::task::LocalSet::new();
    let task = local.spawn_local(exercise(config));
    let result = local.run_until(task).await;
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
    result.unwrap();
}
async fn exercise(config: PgPoolConfig) {
    let pool = PgPoolHandle::connect_isolated(&config).await.unwrap();
    pm_data::apply_schema_migrations(&pool, &pm_data::load_schema_bundle().unwrap(), 1.)
        .await
        .unwrap();
    let db = pool.pool();
    let race = Race(Barrier::new(2));
    let (a, b) = tokio::join!(
        tick(&pool, &race, 400., true),
        tick(&pool, &race, 400., true)
    );
    assert_ne!(a.is_ok(), b.is_ok());
    assert_eq!(a.or(b).unwrap()["version"], 1);
    sqlx::raw_sql("INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,priority) VALUES ('L-demo','Synthetic','True','[]','lean',60);
        INSERT INTO runtime_settings(name,value,version) VALUES ('goldbach_gateway_sync_state','{}',7),('goldbach_sync_state','{}',8)").execute(db).await.unwrap();
    let fallback = tick(&pool, &Outage, 701., true).await.unwrap();
    assert_eq!(fallback["tier"], "priority");
    assert_eq!(fallback["full_read_failed"], true);
    let snapshot = || {
        sqlx::query_as::<_, (String, i64)>(
            "SELECT value,version FROM runtime_settings WHERE name='goldbach_host_sync_state'",
        )
        .fetch_one(db)
    };
    let before = snapshot().await.unwrap();
    assert_eq!(before.1, 2);
    assert_eq!(
        serde_json::from_str::<Value>(&before.0).unwrap()["last_full_sync_at"],
        400.
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let site = format!("http://{}", listener.local_addr().unwrap());
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };
    let requests = Arc::new(AtomicUsize::new(0));
    let counter = requests.clone();
    let server = tokio::spawn(async move {
        use axum::{routing::get, Json, Router};
        let app=Router::new().route("/api/task", get(move |uri:axum::http::Uri| async move {
            assert_eq!(uri.to_string(),"/api/task?lemma=L-demo");
            use axum::response::IntoResponse;
            match counter.fetch_add(1,Ordering::SeqCst) {
                0|1=>(axum::http::StatusCode::TOO_MANY_REQUESTS,[("retry-after","3600")]).into_response(),
                2=>Json(json!({"id":"L-demo","module":"Synthetic","statement":"False","proved":true})).into_response(),
                _=>Json(json!({"id":"L-demo","module":"Synthetic","statement":"True","proved":true})).into_response(),
            }
        }));
        axum::serve(listener, app).await.unwrap();
    });
    let log = std::env::temp_dir().join(format!("{}.jsonl", config.schema.as_ref().unwrap()));
    std::fs::File::create_new(&log).unwrap();
    let run = |apply: bool, success: bool| {
        let mut cmd = host_command();
        cmd.arg("--sync-goldbach")
            .arg(goldbach::fixture("catalogue-read.sh"))
            .env("PROOFMESH_DATABASE_URL", &config.dsn)
            .env("PROOFMESH_RUST_PG_SCHEMA", config.schema.as_ref().unwrap())
            .env_remove("PROOFMESH_DB_SCHEMA")
            .env("PROOFMESH_CHECKPOINT_LOG", "1")
            .env("PROOFMESH_CHECKPOINT_LOG_PATH", &log)
            .env("GOLDBACH_SITE", &site);
        if apply {
            cmd.arg("--apply");
        }
        let calls = requests.clone();
        tokio::task::spawn_blocking(move || {
            let result = cmd.output().unwrap();
            assert_eq!(
                result.status.success(),
                success,
                "unexpected sync exit {:?}, apply={apply}, loopback requests={}",
                result.status.code(),
                calls.load(Ordering::SeqCst)
            );
            assert!(!String::from_utf8_lossy(&result.stderr).contains("private-marker"));
            if success {
                serde_json::from_slice::<Value>(&result.stdout).unwrap()
            } else {
                Value::Null
            }
        })
    };
    assert_eq!(run(false, true).await.unwrap()["state"], "would_defer");
    assert_eq!(snapshot().await.unwrap(), before);
    let limited = run(true, true).await.unwrap();
    assert_eq!(limited["state"], "deferred");
    let deferred = snapshot().await.unwrap();
    assert_eq!(deferred.1, 3);
    assert_eq!(
        run(true, true).await.unwrap()["retry_after"],
        limited["retry_after"]
    );
    assert_eq!(snapshot().await.unwrap(), deferred);
    sqlx::query("UPDATE runtime_settings SET value=jsonb_set(value::jsonb,'{retry_after}','0')::text,version=version+1 WHERE name='goldbach_host_sync_state'").execute(db).await.unwrap();
    let baseline = snapshot().await.unwrap();
    run(true, false).await.unwrap();
    assert_eq!(snapshot().await.unwrap(), baseline);
    let preview = run(false, true).await.unwrap();
    assert_eq!(preview["checked"], json!(["L-demo"]));
    assert_eq!(preview["missing"], json!(["L-missing"]));
    assert_eq!(snapshot().await.unwrap(), baseline);
    let committed = run(true, true).await.unwrap();
    assert_eq!(committed["operation_id"], "goldbach-host-5-full");
    assert_eq!(committed["state"], "committed");
    assert_eq!(run(true, true).await.unwrap()["tier"], "priority");
    assert_eq!(run(true, true).await.unwrap()["state"], "idle");
    assert_eq!(snapshot().await.unwrap().1, 6);
    assert!(sqlx::query_scalar::<_,bool>("SELECT (SELECT count(*) FROM tasks)=1 AND (SELECT status FROM tasks WHERE task_id='L-demo')='GOLDBACH_PROVED' AND (SELECT count(*) FROM task_notes WHERE task_id='L-demo' AND kind='goldbach_retired_from')=1 AND (SELECT version FROM runtime_settings WHERE name='goldbach_gateway_sync_state')=7 AND (SELECT version FROM runtime_settings WHERE name='goldbach_sync_state')=8").fetch_one(db).await.unwrap());
    let records = std::fs::read_to_string(&log).unwrap();
    std::fs::remove_file(log).unwrap();
    let events: Vec<Value> = records
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|row| row["stage"] == "gb.sync.task.committed")
        .collect();
    assert_eq!(
        events.len(),
        1,
        "checkpoint lines: {}",
        records.lines().count()
    );
    assert_eq!(events[0]["request_id"], committed["operation_id"]);
    assert_eq!(events[0]["task_id"], "L-demo");
    assert_eq!(events[0]["before_state"], "ACTIVE");
    assert_eq!(events[0]["after_state"], "GOLDBACH_PROVED");
    assert_eq!(requests.load(Ordering::SeqCst), 5);
    server.abort();
    pool.close().await;
}
