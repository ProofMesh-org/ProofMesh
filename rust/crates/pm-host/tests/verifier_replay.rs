//! Lost verifier replies across standalone Hosts and disposable PG16 schema.
//! The synthetic draft and its report exercise the queue only. No Lean process runs.

use pm_data::{PgPoolConfig, PgPoolHandle};
use pm_service::planner::generate_entity_id;
use reqwest::Client;
use serde_json::{json, Value};
use sqlx::PgPool;
use std::{
    env,
    net::TcpListener,
    process::{Child, Command},
    time::Duration,
};
use tokio::time::{sleep, timeout};

struct Host {
    child: Child,
    client: Client,
    base: String,
    token: String,
}

impl Drop for Host {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Host {
    async fn start(dsn: &str, schema: &str) -> Self {
        let mut command = Command::new(env!("CARGO_BIN_EXE_pm-host"));
        command
            .env_clear()
            .env("PROOFMESH_DATABASE_URL", dsn)
            .env("PROOFMESH_RUST_PG_SCHEMA", schema);
        assert!(command.arg("--migrate").status().unwrap().success());

        let token = generate_entity_id("fixture").unwrap();
        let addr = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let child = Command::new(env!("CARGO_BIN_EXE_pm-host"))
            .env_clear()
            .env("PROOFMESH_DATABASE_URL", dsn)
            .env("PROOFMESH_RUST_PG_SCHEMA", schema)
            .env("PROOFMESH_RUST_BIND", addr.to_string())
            .env("PROOFMESH_RUST_ROUTES", "health,runtime,verifiers")
            .env(
                "PROOFMESH_RUST_MEMBER_TOKENS",
                format!("Fixture:{token}:trusted_verifier;Other:other-{token}:trusted_verifier"),
            )
            .env("PROOFMESH_RUST_BACKGROUND_TASKS", "0")
            .env("PROOFMESH_RUST_BACKEND", "mock")
            .env("RUST_LOG", "warn")
            .spawn()
            .expect("start pm-host");
        let mut host = Host {
            child,
            client: Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(5))
                .build()
                .unwrap(),
            base: format!("http://{addr}/api/verifiers"),
            token,
        };
        timeout(Duration::from_secs(15), async {
            loop {
                assert_eq!(
                    host.child.try_wait().unwrap(),
                    None,
                    "Host exited during startup"
                );
                if tokio::net::TcpStream::connect(addr).await.is_ok() {
                    break;
                }
                sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("Host did not bind");
        host
    }

    async fn post(&self, path: &str, body: &Value, status: u16) -> Value {
        self.post_as(&self.token, path, body, status).await
    }

    async fn post_as(&self, token: &str, path: &str, body: &Value, status: u16) -> Value {
        let response = self
            .client
            .post(format!("{}{path}", self.base))
            .bearer_auth(token)
            .header("Content-Type", "application/json")
            .body(body.to_string())
            .send()
            .await
            .unwrap();
        let actual = response.status();
        let text = response.text().await.unwrap();
        assert_eq!(actual.as_u16(), status, "{path}: {text}");
        serde_json::from_str(&text).unwrap()
    }
}

// Include every attempt for this worker in the count, even if a duplicate
// request picked up a different draft while another slot was still free.
async fn snapshot(db: &PgPool, job: &str) -> Value {
    sqlx::query_scalar(
        "SELECT jsonb_build_object(
            'job', to_jsonb(j), 'attempt', to_jsonb(a),
            'has_claim_key', r.claim_key IS NOT NULL,
            'has_report', r.report_hash IS NOT NULL,
            'attempt_count', (SELECT count(*) FROM verification_attempts WHERE worker_id=w.worker_id),
            'active_jobs', w.active_jobs, 'jobs_completed', w.jobs_completed,
            'jobs_failed', w.jobs_failed, 'total_compile_ms', w.total_compile_ms)
         FROM verification_jobs j
         JOIN verification_attempts a ON a.job_id=j.job_id AND a.epoch=j.lease_epoch
         JOIN verifier_workers w ON w.worker_id=a.worker_id
         LEFT JOIN verification_attempt_receipts r ON r.job_id=a.job_id AND r.epoch=a.epoch
         WHERE j.job_id=$1",
    )
    .bind(job)
    .fetch_one(db)
    .await
    .unwrap()
}

fn same_lease(first: &Value, retry: &Value) {
    // lease_ttl is the remaining time at each response, not part of the lease identity.
    for field in [
        "job_id",
        "worker_id",
        "lease_epoch",
        "lease_expires_at",
        "attempts",
        "source",
    ] {
        assert_eq!(first["job"][field], retry["job"][field], "{field}: {retry}");
    }
}

async fn heartbeat(host: &Host, worker: &str, slots: i32, reported: i32) {
    let heartbeat = json!({
        "worker_id": worker, "backend": "lean", "worker_version": "0.1.0",
        "capabilities": {"protocol_version": 1, "worker_build_version": "0.1.0"},
        "max_concurrency": slots, "active_jobs": reported
    });
    let ack = host.post("/heartbeat", &heartbeat, 200).await;
    assert_eq!(ack["ok"], true);
    assert_eq!(ack["verification_replay"], true);
}

async fn check_replays(host: &Host, peer: &Host, db: &PgPool, slots: i32) {
    let worker = format!("lab-{slots}");
    heartbeat(host, &worker, slots, 1).await;
    // Imported counters from pre-replay Hosts may already be out of sync.
    sqlx::query("UPDATE verifier_workers SET active_jobs=max_concurrency WHERE worker_id=$1")
        .bind(&worker)
        .execute(db)
        .await
        .unwrap();
    heartbeat(peer, &worker, slots, 0).await;
    sqlx::query(
        "INSERT INTO verification_jobs(job_id,kind,backend,source,created_at,trust_tier,preferred_member_id)
         SELECT $1::text || '-' || n::text, 'L1', 'lean', 'synthetic draft',
                extract(epoch FROM clock_timestamp()), 'DRAFT', 'Fixture'
         FROM generate_series(1, $2::integer) AS n",
    )
    .bind(&worker)
    .bind(slots)
    .execute(db)
    .await
    .unwrap();

    let claim = json!({
        "worker_id": worker, "backend": "lean", "kinds": ["L1"],
        "claim_id": generate_entity_id("claim").unwrap(), "wait_seconds": 0
    });
    let mut blank = claim.clone();
    blank["claim_id"] = json!("  ");
    peer.post("/jobs/claim", &blank, 400).await;
    let first = if slots > 1 {
        let (one, two) = tokio::join!(
            host.post("/jobs/claim", &claim, 200),
            peer.post("/jobs/claim", &claim, 200)
        );
        same_lease(&one, &two);
        one
    } else {
        host.post("/jobs/claim", &claim, 200).await
    };
    let job = first["job"]["job_id"].as_str().expect("expected a draft");
    assert_eq!(first["job"]["worker_id"], worker);
    assert_eq!(first["job"]["trust_tier"], "DRAFT");
    assert_eq!(first["job"]["lease_epoch"], 1);
    assert_eq!(first["job"]["attempts"], 1);
    let claimed = snapshot(db, job).await;
    assert_eq!(claimed["job"]["status"], "CLAIMED");
    assert_eq!(claimed["job"]["claim_id"], claim["claim_id"]);
    assert_eq!(claimed["job"]["lease_epoch"], first["job"]["lease_epoch"]);
    assert_eq!(claimed["job"]["attempts"], 1);
    assert_eq!(claimed["attempt_count"], 1);
    assert_eq!(claimed["active_jobs"], 1);

    // Lose the reply and send the original request, even when the only slot is full.
    assert_eq!(claimed["has_claim_key"], true);
    assert_eq!(claimed["has_report"], false);
    let other = format!("other-{}", peer.token);
    peer.post_as(&other, "/jobs/claim", &claim, 403).await;
    let mut different = claim.clone();
    different["only_own"] = json!(true);
    peer.post("/jobs/claim", &different, 409).await;
    // This heartbeat was taken before the Worker received the lease.
    heartbeat(peer, &worker, slots, 0).await;
    assert_eq!(snapshot(db, job).await["active_jobs"], 1);
    let retry = peer.post("/jobs/claim", &claim, 200).await;
    same_lease(&first, &retry);
    assert_eq!(snapshot(db, job).await, claimed);

    let path = format!("/jobs/{job}/complete");
    let mut report = json!({
        "worker_id": worker, "lease_epoch": first["job"]["lease_epoch"],
        "result": {"ok": true, "guard_ok": true, "backend": "lean",
                   "compiler_checked": true, "duration_ms": 42}
    });
    if slots == 1 {
        // Fail the final worker counter update after the earlier writes and
        // the slot trigger ran. A new Host must see none of those writes.
        sqlx::query(
            "ALTER TABLE verifier_workers ADD CONSTRAINT reject_outcome CHECK (jobs_completed=0)",
        )
        .execute(db)
        .await
        .unwrap();
        peer.post(&path, &report, 500).await;
        assert_eq!(snapshot(db, job).await, claimed);
        sqlx::query("ALTER TABLE verifier_workers DROP CONSTRAINT reject_outcome")
            .execute(db)
            .await
            .unwrap();
    } else {
        report["result"]["completion_digest"] = json!("c".repeat(64));
    }
    let receipt = if slots > 1 {
        let (one, two) = tokio::join!(
            host.post(&path, &report, 200),
            peer.post(&path, &report, 200)
        );
        assert_eq!(one, two);
        one
    } else {
        host.post(&path, &report, 200).await
    };
    assert_eq!(receipt["ok"], true);
    let done = snapshot(db, job).await;
    let digest = &done["job"]["completion_digest"];
    assert_eq!(done["job"]["status"], "DONE");
    assert!(digest.as_str().is_some_and(|s| !s.is_empty()));
    assert_eq!(done["attempt"]["completion_digest"], *digest);
    assert!(done["job"]["completed_at"].is_number());
    assert_eq!(done["attempt"]["finished_at"], done["job"]["completed_at"]);
    assert_eq!(done["attempt_count"], 1);
    assert_eq!(done["active_jobs"], 0);
    assert_eq!(done["jobs_completed"], 1);
    assert_eq!(done["jobs_failed"], 0);
    assert_eq!(done["total_compile_ms"], 42);
    assert_eq!(done["has_report"], true);
    if slots > 1 {
        assert_eq!(*digest, report["result"]["completion_digest"]);
    }
    // A delayed heartbeat from before completion must not recreate the slot.
    heartbeat(peer, &worker, slots, 1).await;
    assert_eq!(snapshot(db, job).await["active_jobs"], 0);
    assert_eq!(peer.post(&path, &report, 200).await, receipt);
    peer.post("/jobs/claim", &claim, 409).await;
    assert_eq!(snapshot(db, job).await, done);

    peer.post_as(&other, &path, &report, 403).await;
    let mut wrong_epoch = report.clone();
    wrong_epoch["lease_epoch"] = json!(2);
    host.post(&path, &wrong_epoch, 409).await;
    let mut changed = report.clone();
    changed["artifact_sha256"] = json!("d".repeat(64));
    peer.post(&path, &changed, 409).await;
    let mut changed = report.clone();
    changed["result"]["compile_cgroup_oom_kill"] = json!(true);
    peer.post(&path, &changed, 409).await;
    let mut changed = report;
    changed["result"]["duration_ms"] = json!(43);
    host.post(&path, &changed, 409).await;
    // Reusing the accepted digest must not make a different report a replay.
    changed["result"]["completion_digest"] = digest.clone();
    host.post(&path, &changed, 409).await;
    assert_eq!(snapshot(db, job).await, done);
}

// A non-terminal outcome may clear the job's worker and the claim ID.
// The receipt belongs to the finished attempt, including a partial quorum.
async fn check_requeue(host: &Host, peer: &Host, db: &PgPool, quorum: bool) {
    let worker = if quorum { "partial-vote" } else { "env-fault" };
    heartbeat(host, worker, 1, 0).await;
    let job = format!("draft-{worker}");
    sqlx::query(
        "INSERT INTO verification_jobs(job_id,kind,backend,source,created_at,trust_tier,
             preferred_member_id,priority,required_replicas)
         VALUES ($1,'L1','lean','synthetic draft',extract(epoch FROM clock_timestamp()),
                 'DRAFT','Fixture',999,$2)",
    )
    .bind(&job)
    .bind(if quorum { 2 } else { 1 })
    .execute(db)
    .await
    .unwrap();
    let mut claim = json!({
        "worker_id": worker, "backend": "lean", "kinds": ["L1"],
        "claim_id": generate_entity_id("claim").unwrap(), "wait_seconds": 0
    });
    let first = host.post("/jobs/claim", &claim, 200).await;
    assert_eq!(first["job"]["job_id"], job);
    let path = format!("/jobs/{job}/complete");
    let mut report = json!({
        "worker_id": worker, "lease_epoch": first["job"]["lease_epoch"],
        "result": {"ok": quorum, "guard_ok": true, "backend": "lean",
                   "compiler_checked": quorum, "duration_ms": 33}
    });
    if !quorum {
        report["result"]["execution_class"] = json!("ENV_FAULT");
        report["result"]["diagnostic"] = json!("fixture offline");
    }
    let receipt = host.post(&path, &report, 200).await;
    assert_eq!(receipt["ok"], true);
    let done = snapshot(db, &job).await;
    assert_eq!(done["job"]["status"], "QUEUED", "{done}");
    assert_eq!(done["has_report"], true);
    assert_eq!(done["active_jobs"], 0);
    assert_eq!(done["total_compile_ms"], 33);
    assert_eq!(done["attempt_count"], 1);
    let voters: Vec<String> =
        serde_json::from_str(done["job"]["replica_members"].as_str().unwrap()).unwrap();
    assert_eq!(voters.len(), usize::from(quorum));
    peer.post("/jobs/claim", &claim, 409).await;
    assert_eq!(peer.post(&path, &report, 200).await, receipt);
    assert_eq!(snapshot(db, &job).await, done);
    if !quorum {
        heartbeat(peer, "next-worker", 1, 0).await;
        claim["worker_id"] = json!("next-worker");
        claim["claim_id"] = json!(generate_entity_id("claim").unwrap());
        let new_lease = peer.post("/jobs/claim", &claim, 200).await;
        assert_eq!(new_lease["job"]["job_id"], job);
        assert_eq!(new_lease["job"]["lease_epoch"], 2);
        let fresh = snapshot(db, &job).await;
        host.post(&path, &report, 409).await;
        assert_eq!(snapshot(db, &job).await, fresh);
    }
}

async fn check_old_and_expired_leases(host: &Host, peer: &Host, db: &PgPool) {
    let worker = "migration";
    heartbeat(host, worker, 2, 0).await;
    sqlx::query(
        "INSERT INTO verification_jobs(job_id,kind,backend,source,created_at,trust_tier,priority)
         SELECT 'rolling-' || n,'L1','lean','synthetic draft',extract(epoch FROM clock_timestamp()),
                'DRAFT',1500 FROM generate_series(1,2) n",
    )
    .execute(db)
    .await
    .unwrap();
    for old_host in [true, false] {
        let claim = json!({"worker_id": worker, "backend": "lean", "kinds": ["L1"],
            "claim_id": generate_entity_id("claim").unwrap(), "wait_seconds": 0});
        let lease = host.post("/jobs/claim", &claim, 200).await;
        let job = lease["job"]["job_id"].as_str().unwrap();
        assert!(job.starts_with("rolling-"));
        let report = json!({"worker_id": worker, "lease_epoch": 1,
            "result": {"ok": true, "guard_ok": true, "backend": "lean", "compiler_checked": true}});
        let path = format!("/jobs/{job}/complete");
        if old_host {
            // Model a lease issued by an older Host during a rolling upgrade.
            sqlx::query("DELETE FROM verification_attempt_receipts WHERE job_id=$1")
                .bind(job)
                .execute(db)
                .await
                .unwrap();
            peer.post("/jobs/claim", &claim, 409).await;
            host.post(&path, &report, 200).await;
            let finished = snapshot(db, job).await;
            assert_eq!(finished["has_claim_key"], false);
            assert_eq!(finished["has_report"], true);
            peer.post(&path, &report, 200).await;
            assert_eq!(snapshot(db, job).await, finished);
        } else {
            sqlx::query("UPDATE verification_jobs SET lease_expires_at=0 WHERE job_id=$1")
                .bind(job)
                .execute(db)
                .await
                .unwrap();
            let expired = snapshot(db, job).await;
            peer.post("/jobs/claim", &claim, 409).await;
            peer.post(&path, &report, 409).await;
            assert_eq!(snapshot(db, job).await, expired);
        }
    }
}

// Two Hosts have already checked the same worker when they wait for the
// two distinct jobs. The threshold may be reached by either commit.
async fn concurrent_faults(host: &Host, peer: &Host, db: &PgPool, remaining: i32) {
    let worker = if remaining == 2 {
        "fault-pair"
    } else {
        "fault-split"
    };
    heartbeat(host, worker, 2, 0).await;
    sqlx::query(
        "INSERT INTO verification_jobs(job_id,kind,backend,source,created_at,trust_tier,preferred_member_id,priority)
         SELECT $1::text || '-' || n::text, 'L1','lean','synthetic draft',
                extract(epoch FROM clock_timestamp()),'DRAFT','Fixture',10000 - $2::int
         FROM generate_series(1,2) AS n",
    )
    .bind(worker)
    .bind(remaining)
    .execute(db)
    .await
    .unwrap();
    for _ in 0..2 {
        let claim = json!({"worker_id":worker, "backend":"lean", "kinds":["L1"],
            "claim_id":generate_entity_id("claim").unwrap(), "wait_seconds":0});
        let reply = host.post("/jobs/claim", &claim, 200).await;
        assert!(reply["job"]["job_id"].as_str().unwrap().starts_with(worker));
        assert_eq!(reply["job"]["lease_epoch"], 1);
    }
    let threshold = pm_domain::HealthPolicyConfig::default().env_streak;
    sqlx::query("UPDATE verifier_workers SET env_streak=$1 WHERE worker_id=$2")
        .bind(threshold - remaining)
        .bind(worker)
        .execute(db)
        .await
        .unwrap();
    let report = json!({"worker_id":worker,"lease_epoch":1,
        "result":{"ok":false,"guard_ok":true,"backend":"lean","compiler_checked":false,
                  "execution_class":"ENV_FAULT","diagnostic":"fixture offline","duration_ms":33}});
    let a = &format!("/jobs/{worker}-1/complete");
    let b = &format!("/jobs/{worker}-2/complete");
    let check = || async {
        sqlx::query_scalar::<_, Value>(
            "SELECT jsonb_build_object(
                'failures',jobs_failed_env,'active',active_jobs,'streak',env_streak,
                'level',cooldown_level,'until',cooldown_until,'reason',cooldown_reason,
                'events',(SELECT jsonb_agg(payload::jsonb ORDER BY id) FROM verifier_health_events
                          WHERE worker_id=w.worker_id AND event='WORKER_AUTO_COOLDOWN'))
             FROM verifier_workers w WHERE worker_id=$1",
        )
        .bind(worker)
        .fetch_one(db)
        .await
        .unwrap()
    };
    if remaining == 1 {
        // A failed event write must roll back the receipt, counters, slot
        // release and streak so the original report can still be accepted.
        let job = format!("{worker}-1");
        let before = snapshot(db, &job).await;
        let worker_before = check().await;
        sqlx::query("ALTER TABLE verifier_health_events ADD CONSTRAINT reject_health_event CHECK (event <> 'WORKER_AUTO_COOLDOWN') NOT VALID")
            .execute(db).await.unwrap();
        peer.post(a, &report, 500).await;
        sqlx::query("ALTER TABLE verifier_health_events DROP CONSTRAINT reject_health_event")
            .execute(db)
            .await
            .unwrap();
        assert_eq!(snapshot(db, &job).await, before);
        assert_eq!(check().await, worker_before);
    }
    let mut barrier = db.begin().await.unwrap();
    let locked = sqlx::query_scalar::<_, String>(
        "SELECT job_id FROM verification_jobs WHERE worker_id=$1 AND status='CLAIMED' FOR UPDATE",
    )
    .bind(worker)
    .fetch_all(&mut *barrier)
    .await
    .unwrap();
    assert_eq!(locked.len(), 2);
    let unblock = async move {
        timeout(Duration::from_secs(3), async {
            loop {
                let waiting: i64 = sqlx::query_scalar(
                    "SELECT count(DISTINCT pid) FROM pg_locks
                     WHERE NOT granted AND pg_backend_pid() = ANY(pg_blocking_pids(pid))",
                )
                .fetch_one(&mut *barrier)
                .await
                .unwrap();
                if waiting == 2 {
                    break;
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("both completions should reach their own job locks");
        barrier.commit().await.unwrap();
    };
    let (first, second, ()) = tokio::join!(
        host.post(a, &report, 200),
        peer.post(b, &report, 200),
        unblock
    );
    let saved = check().await;
    assert_eq!(saved["failures"], 2);
    assert_eq!(saved["active"], 0);
    assert_eq!(saved["streak"], 2 - remaining, "{saved}");
    assert_eq!(saved["level"], 1);
    assert_eq!(saved["reason"], "ENV_FAULT_STREAK");
    let events = saved["events"].as_array().unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["env_streak"], threshold);
    assert_eq!(events[0]["cooldown_until"], saved["until"]);
    assert_eq!(first, peer.post(a, &report, 200).await);
    assert_eq!(second, host.post(b, &report, 200).await);
    assert_eq!(check().await, saved);
}

async fn exercise(dsn: String, schema: String) {
    let host = Host::start(&dsn, &schema).await;
    let peer = Host::start(&dsn, &schema).await;
    let db = PgPoolHandle::connect_isolated(&PgPoolConfig::new(dsn).with_schema(schema))
        .await
        .unwrap();
    for slots in [1, 2] {
        check_replays(&host, &peer, db.pool(), slots).await;
    }
    for quorum in [false, true] {
        check_requeue(&host, &peer, db.pool(), quorum).await;
    }
    check_old_and_expired_leases(&host, &peer, db.pool()).await;
    for remaining in [2, 1] {
        concurrent_faults(&host, &peer, db.pool(), remaining).await;
    }
    db.close().await;
}

#[tokio::test]
async fn verifier_claim_and_completion_replay_over_http() {
    let Ok(dsn) = env::var("PROOFMESH_DATABASE_URL") else {
        assert_ne!(
            env::var("PROOFMESH_REQUIRE_PG_TEST").as_deref(),
            Ok("1"),
            "PROOFMESH_DATABASE_URL is required for verifier replay"
        );
        return;
    };
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
        .await
        .unwrap();
    let version: String = sqlx::query_scalar("SHOW server_version_num")
        .fetch_one(admin.pool())
        .await
        .unwrap();
    assert_eq!(version.parse::<u32>().unwrap() / 10000, 16);
    let schema = generate_entity_id("pm_replay").unwrap();
    sqlx::query(&format!("CREATE SCHEMA {schema}"))
        .execute(admin.pool())
        .await
        .unwrap();
    let outcome = tokio::spawn(exercise(dsn, schema.clone())).await;
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
    admin.close().await;
    outcome.unwrap();
}
