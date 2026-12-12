//! Real PostgreSQL 16 integration contract for Phase 2 `VerifierWorkerRepository` (#347).

use pm_data::{
    queue_channel_for_schema, DataError, LeaseReclaimer, MetricsRepository, PgPoolConfig,
    PgPoolHandle, PgRepositories, VerifierWorkerRepository,
};
use pm_domain::*;
use serde_json::json;
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const BOOTSTRAP: &str = "
import os, sys
from proofmesh.db import ProofMeshDB
ProofMeshDB(dsn=os.environ['PROOFMESH_DATABASE_URL'], schema=sys.argv[1]).close()
";

fn test_dsn() -> Option<String> {
    let required = std::env::var("PROOFMESH_REQUIRE_PG_TEST").ok().as_deref() == Some("1");
    match std::env::var("PROOFMESH_DATABASE_URL") {
        Ok(dsn) if !dsn.trim().is_empty() => Some(dsn),
        _ if required => {
            panic!("PROOFMESH_REQUIRE_PG_TEST=1 requires PROOFMESH_DATABASE_URL to be set")
        }
        _ => None,
    }
}

fn bootstrap_schema(dsn: &str, schema: &str) {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../..");
    let python = std::env::var_os("PROOFMESH_TEST_PYTHON").unwrap_or_else(|| "python3".into());
    let output = Command::new(python)
        .current_dir(root)
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .env("PROOFMESH_DATABASE_URL", dsn)
        .arg("-c")
        .arg(BOOTSTRAP)
        .arg(schema)
        .output()
        .expect("launch python canonical schema bootstrap");
    assert!(
        output.status.success(),
        "bootstrap failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[tokio::test]
async fn postgres_verifier_worker_repository_contract() {
    let Some(dsn) = test_dsn() else {
        return;
    };
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let schema = format!("pm_w2_{}_{}", std::process::id(), nanos % 1_000_000_000);
    bootstrap_schema(&dsn, &schema);

    let pool = PgPoolHandle::connect(&PgPoolConfig {
        max_connections: 8,
        acquire_timeout: Duration::from_secs(5),
        statement_timeout: Some(Duration::from_secs(10)),
        ..PgPoolConfig::new(&dsn).with_schema(&schema)
    })
    .await
    .expect("connect test schema");
    let repo = PgRepositories::new(pool.clone())
        .with_notify_channel(queue_channel_for_schema(Some(&schema)));

    let now = 1_700_000_000.0;

    // 1. Register worker heartbeat + verify owner binding conflict.
    let rec = repo
        .upsert_worker_heartbeat(&UpsertWorkerHeartbeat {
            worker_id: "w-pg-1".into(),
            member_id: Some("alice".into()),
            trusted: true,
            backend: "lean".into(),
            worker_version: "2.14.0".into(),
            max_concurrency: 4,
            active_jobs: 0,
            memory_tier: "16g".into(),
            available_memory_bytes: Some(16_000_000_000),
            capabilities_json: r#"{"protocol_version":2,"kinds":["L1","L2"]}"#.into(),
            hardware: Some(json!({"collected_at": now, "cpu": {"model": "EPYC"}})),
            hardware_at: Some(now),
            now,
        })
        .await
        .expect("upsert worker heartbeat");
    assert_eq!(rec.worker_id, "w-pg-1");
    assert_eq!(rec.member_id.as_deref(), Some("alice"));
    assert_eq!(rec.memory_tier, "16g");
    assert_eq!(rec.hardware.as_ref().unwrap()["cpu"]["model"], "EPYC");
    assert_eq!(rec.hardware_at, Some(now));
    assert!(rec.trusted);

    // A reclaimer racing an upload must skip the owner's staging area. Once the
    // heartbeat releases the lock, each tick removes at most 256 expired pages.
    sqlx::query("INSERT INTO verifier_inventory_parts(worker_id,batch_id,part,total,backend,trusted,inventory,expires_at)
        SELECT 'w-pg-1','abandoned',n,256,'lean',1,'{}',CASE WHEN n=257 THEN $1::double precision+10 ELSE $1 END
        FROM generate_series(0,257) n")
        .bind(now).execute(pool.pool()).await.unwrap();
    let mut upload = pool.begin_read_write().await.unwrap();
    sqlx::query("SELECT 1 FROM verifier_worker_owners WHERE worker_id='w-pg-1' FOR UPDATE")
        .execute(&mut *upload)
        .await
        .unwrap();
    let remaining = || {
        sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM verifier_inventory_parts WHERE worker_id='w-pg-1'",
        )
        .fetch_one(pool.pool())
    };
    assert!(repo.reclaim_if_leader(now).await.unwrap().acquired_lock);
    assert_eq!(remaining().await.unwrap(), 258);
    upload.commit().await.unwrap();
    assert!(repo.reclaim_if_leader(now).await.unwrap().acquired_lock);
    assert_eq!(remaining().await.unwrap(), 2);
    assert!(repo.reclaim_if_leader(now).await.unwrap().acquired_lock);
    assert_eq!(remaining().await.unwrap(), 1);
    let surviving: i32 =
        sqlx::query_scalar("SELECT part FROM verifier_inventory_parts WHERE worker_id='w-pg-1'")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(surviving, 257);

    // The service sanitizer rejects a NUL in a whitelisted text field before
    // constructing the repository request, so JSONB never receives it.
    let bad_hardware_payload = json!({
        "collected_at": now + 1.0,
        "cpu": {"model": "bad\0cpu", "arch": "x86_64", "logical_cores": 2},
        "memory": {"total_bytes": 1024},
        "disk": {"total_bytes": 1024, "free_bytes": 1024},
        "system": {"kernel": "6.8", "os": "Linux"}
    });
    assert!(sanitize_hardware(&bad_hardware_payload, now + 1.0).is_none());
    let bad_hardware = repo
        .upsert_worker_heartbeat(&UpsertWorkerHeartbeat {
            worker_id: "w-pg-1".into(),
            member_id: Some("alice".into()),
            trusted: true,
            backend: "lean".into(),
            worker_version: "2.14.0".into(),
            max_concurrency: 4,
            active_jobs: 1,
            memory_tier: "16g".into(),
            available_memory_bytes: Some(15_000_000_000),
            capabilities_json: r#"{"protocol_version":2}"#.into(),
            hardware: None,
            hardware_at: None,
            now: now + 1.0,
        })
        .await
        .expect("invalid hardware must not fail heartbeat");
    assert_eq!(bad_hardware.last_heartbeat_at, now + 1.0);
    assert_eq!(
        bad_hardware.hardware.as_ref().unwrap()["cpu"]["model"],
        "EPYC"
    );
    assert_eq!(bad_hardware.hardware_at, Some(now));

    let hijack = repo
        .upsert_worker_heartbeat(&UpsertWorkerHeartbeat {
            worker_id: "w-pg-1".into(),
            member_id: Some("bob".into()),
            trusted: true,
            backend: "lean".into(),
            worker_version: "2.14.0".into(),
            max_concurrency: 4,
            active_jobs: 0,
            memory_tier: "16g".into(),
            available_memory_bytes: None,
            capabilities_json: "{}".into(),
            hardware: None,
            hardware_at: None,
            now: now + 1.0,
        })
        .await;
    assert!(
        matches!(hijack, Err(DataError::Conflict(_))),
        "expected ownership conflict, got {hijack:?}"
    );

    // 2. Active vs expired admission grants.
    sqlx::query(
        "INSERT INTO verifier_admissions(token_hash, member_id, worker_id, tier, baseline_id, expires_at)
         VALUES ('hash_live', 'alice', 'w-pg-1', 'heavy', 'base-1', $1),
                ('hash_old', 'alice', 'w-pg-1', 'heavy', 'base-1', $2)",
    )
    .bind(now + 600.0)
    .bind(now - 10.0)
    .execute(pool.pool())
    .await
    .expect("seed admissions");

    let live_grant = repo
        .get_active_admission("hash_live", now)
        .await
        .expect("query live admission")
        .expect("live grant present");
    assert_eq!(live_grant.tier, "heavy");
    assert!(repo
        .get_active_admission("hash_old", now)
        .await
        .expect("query expired admission")
        .is_none());

    // 3. Outcome counters + auto-cooldown + active cooldown preservation vs expired reset.
    let after_env = repo
        .record_worker_outcome(&RecordWorkerOutcome {
            worker_id: "w-pg-1".into(),
            now: now + 5.0,
            ok: false,
            execution_class: Some(ExecutionClass::EnvFault),
            duration_ms: 250,
            auto_cooldown_until: Some(now + 65.0),
            auto_cooldown_reason: Some("ENV_FAULT_STREAK".into()),
            auto_cooldown_level: Some(1),
            health_event: Some(NewHealthEvent {
                worker_id: "w-pg-1".into(),
                at: now + 5.0,
                event: "WORKER_AUTO_COOLDOWN".into(),
                payload_json: r#"{"event":"WORKER_AUTO_COOLDOWN"}"#.into(),
            }),
        })
        .await
        .expect("record env fault + auto cooldown");
    assert_eq!(after_env.jobs_failed_env, 1);
    assert_eq!(after_env.cooldown_until, Some(now + 65.0));
    assert_eq!(after_env.cooldown_level, 1);

    // Healthy completion BEFORE cooldown expires must NOT clear cooldown_until.
    let still_cooled = repo
        .record_worker_outcome(&RecordWorkerOutcome {
            worker_id: "w-pg-1".into(),
            now: now + 20.0,
            ok: true,
            execution_class: None,
            duration_ms: 500,
            ..Default::default()
        })
        .await
        .expect("record ok during active cooldown");
    assert_eq!(still_cooled.jobs_completed, 1);
    assert_eq!(still_cooled.cooldown_until, Some(now + 65.0));

    // Healthy completion AFTER cooldown expires clears cooldown_until and resets level.
    let recovered = repo
        .record_worker_outcome(&RecordWorkerOutcome {
            worker_id: "w-pg-1".into(),
            now: now + 80.0,
            ok: true,
            execution_class: None,
            duration_ms: 400,
            ..Default::default()
        })
        .await
        .expect("record ok after cooldown expiry");
    assert_eq!(recovered.jobs_completed, 2);
    assert_eq!(recovered.cooldown_until, None);
    assert_eq!(recovered.cooldown_level, 0);

    // 4. Member-scoped manual cooldown + health events pagination.
    let cd_event = repo
        .apply_cooldown(&ApplyCooldownCommand {
            worker_id: "w-pg-1".into(),
            member_id: Some("alice".into()),
            scope: CooldownScope::Member,
            until: Some(now + 500.0),
            reason: "pg member cooldown".into(),
            now: now + 90.0,
            event: NewHealthEvent {
                worker_id: "w-pg-1".into(),
                at: now + 90.0,
                event: "MANUAL_COOLDOWN".into(),
                payload_json: r#"{"event":"MANUAL_COOLDOWN"}"#.into(),
            },
        })
        .await
        .expect("apply member cooldown");
    assert_eq!(cd_event.event, "MANUAL_COOLDOWN");

    let fetched = repo
        .get_worker("w-pg-1", now + 95.0)
        .await
        .expect("fetch worker")
        .expect("worker exists");
    assert_eq!(fetched.member_cooldown_until, Some(now + 500.0));
    assert_eq!(fetched.hardware.as_ref().unwrap()["cpu"]["model"], "EPYC");
    assert_eq!(fetched.hardware_at, Some(now));

    let all_events = repo
        .list_health_events(None, 20)
        .await
        .expect("list latest events");
    assert_eq!(all_events.len(), 2);
    assert!(all_events[0].id > all_events[1].id);
    let after = repo
        .list_health_events(Some(all_events[1].id), 20)
        .await
        .expect("list events after cursor");
    assert_eq!(after.len(), 1);
    assert_eq!(after[0].id, cd_event.id);

    // 5. Verification job attempts budget query.
    sqlx::query(
        "INSERT INTO verification_jobs(job_id, kind, backend, status, source, created_at, attempts, max_attempts)
         VALUES ('vj_budget', 'L1', 'lean', 'CLAIMED', 'trivial', $1, 2, 3)",
    )
    .bind(now)
    .execute(pool.pool())
    .await
    .expect("seed verification job");
    assert_eq!(
        repo.get_verification_job_attempts("vj_budget")
            .await
            .expect("query job attempts"),
        Some((2, 3))
    );

    let job = repo
        .get_verification_job_context("vj_budget")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(job.kind, "L1");
    assert_eq!(job.backend, "lean");
    assert_eq!(job.memory_tier, "8g");
    assert_eq!(job.replica_count, 0);

    // 6. Read-only Prometheus metrics snapshot query against real PG 16 schema.
    sqlx::query(
        "INSERT INTO proofmesh_metrics(name, labels, value)
         VALUES ('proofmesh_verification_cache_total', '{\"outcome\":\"hit\"}', 4.0),
                ('proofmesh_shared_sampling_total', '{}', 2.0)",
    )
    .execute(pool.pool())
    .await
    .expect("seed metrics");
    let snap = repo.metrics_snapshot().await.expect("metrics snapshot");
    assert_eq!(snap.shared_sampling_total, 2.0);
    assert!(snap
        .verification_jobs
        .iter()
        .any(|b| b.status == "CLAIMED" && b.memory_tier == "8g" && b.count == 1));
    assert!(snap.counters.iter().any(|c| {
        c.name == "proofmesh_verification_cache_total"
            && c.labels.get("outcome").map(String::as_str) == Some("hit")
            && (c.value - 4.0).abs() < f64::EPSILON
    }));

    inventory_final_page_is_retryable_after_rollback(&repo, now).await;

    // Clean teardown of disposable test schema.
    pool.close().await;
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
        .await
        .expect("connect admin pool for cleanup");
    sqlx::query(&format!("DROP SCHEMA IF EXISTS \"{schema}\" CASCADE"))
        .execute(admin.pool())
        .await
        .expect("drop test schema");
    admin.close().await;
}

async fn inventory_final_page_is_retryable_after_rollback(repo: &PgRepositories, now: f64) {
    let batch = "ab".repeat(16);
    let page = |index, module: &str| UpsertWorkerHeartbeat {
        worker_id: "inventory-retry".into(),
        member_id: Some("alice".into()),
        trusted: true,
        backend: "lean".into(),
        worker_version: "3.0.0".into(),
        max_concurrency: 1,
        active_jobs: 0,
        memory_tier: "8g".into(),
        available_memory_bytes: None,
        capabilities_json:
            json!({"modules":[module], "inventory_batch": {"id":batch,"index":index,"total":2}})
                .to_string(),
        hardware: None,
        hardware_at: None,
        now,
    };
    let accepted = |_| Ok(pm_data::HeartbeatTransition::default());
    let first = page(0, "A");
    let last = page(1, "B");
    let (pending, ack) = repo
        .transition_worker_heartbeat(&first, Some("one"), &accepted)
        .await
        .unwrap();
    assert_eq!(ack["inventory_batch"], batch);
    assert_eq!(pending.last_heartbeat_at, 0.0);
    assert!(matches!(
        repo.transition_worker_heartbeat(&last, Some("two"), &accepted)
            .await,
        Err(DataError::Conflict(_))
    ));
    let fail = |_| Err(DataError::Unavailable("synthetic callback failure".into()));
    assert!(matches!(
        repo.transition_worker_heartbeat(&last, Some("one"), &fail)
            .await,
        Err(DataError::Unavailable(_))
    ));
    let (published, _) = repo
        .transition_worker_heartbeat(&last, Some("one"), &accepted)
        .await
        .unwrap();
    let caps: serde_json::Value = serde_json::from_str(&published.capabilities_json).unwrap();
    assert_eq!(caps["modules"], json!(["A", "B"]));
    assert!(matches!(
        repo.transition_worker_heartbeat(&last, Some("one"), &accepted)
            .await,
        Err(DataError::Conflict(_))
    ));
}
