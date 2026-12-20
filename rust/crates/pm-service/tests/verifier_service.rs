//! Phase 2 Verifier control-plane service tests (`pm-service::verifier`) against
//! real PostgreSQL 16 (`PgRepositories`).

use pm_data::{
    queue_channel_for_schema, PgPoolConfig, PgPoolHandle, PgRepositories, VerifierWorkerRepository,
};
use pm_domain::*;
use pm_service::{verifier::validation::MAX_CAPABILITIES_BYTES, VerifierService};

struct PgFixture {
    dsn: String,
    pool: PgPoolHandle,
    repo: PgRepositories,
    schema: String,
}

impl PgFixture {
    async fn new() -> Option<Self> {
        let required = std::env::var("PROOFMESH_REQUIRE_PG_TEST").ok().as_deref() == Some("1");
        let dsn = match std::env::var("PROOFMESH_DATABASE_URL") {
            Ok(dsn) if !dsn.trim().is_empty() => dsn,
            _ if required => {
                panic!("PROOFMESH_REQUIRE_PG_TEST=1 requires PROOFMESH_DATABASE_URL to be set")
            }
            _ => return None,
        };
        let admin = PgPoolHandle::connect(&PgPoolConfig {
            max_connections: 1,
            ..PgPoolConfig::new(&dsn)
        })
        .await
        .unwrap();
        let suffix: String = sqlx::query_scalar("SELECT replace(gen_random_uuid()::text, '-', '')")
            .fetch_one(admin.pool())
            .await
            .unwrap();
        let schema = format!("pm_vsvc_{suffix}");
        sqlx::query(&format!("CREATE SCHEMA {schema}"))
            .execute(admin.pool())
            .await
            .unwrap();
        admin.close().await;

        let pool = PgPoolHandle::connect(&PgPoolConfig {
            max_connections: 2,
            ..PgPoolConfig::new(&dsn).with_schema(&schema)
        })
        .await
        .unwrap();
        pm_data::apply_schema_migrations(
            &pool,
            &pm_data::load_schema_bundle().unwrap(),
            1_700_000_000.0,
        )
        .await
        .unwrap();
        let repo = PgRepositories::new(pool.clone())
            .with_notify_channel(queue_channel_for_schema(Some(&schema)));
        Some(Self {
            dsn,
            pool,
            repo,
            schema,
        })
    }

    async fn finish(self) {
        self.pool.close().await;
        let admin = PgPoolHandle::connect(&PgPoolConfig {
            max_connections: 1,
            ..PgPoolConfig::new(&self.dsn)
        })
        .await
        .unwrap();
        sqlx::query(&format!("DROP SCHEMA {} CASCADE", self.schema))
            .execute(admin.pool())
            .await
            .unwrap();
        admin.close().await;
    }

    async fn insert_admission(
        &self,
        token_hash: &str,
        member_id: &str,
        worker_id: &str,
        tier: &str,
        baseline_id: &str,
        expires_at: f64,
    ) {
        sqlx::query(
            "INSERT INTO verifier_admissions(
                 token_hash, member_id, worker_id, tier, baseline_id, expires_at
             ) VALUES ($1, $2, $3, $4, $5, $6)",
        )
        .bind(token_hash)
        .bind(member_id)
        .bind(worker_id)
        .bind(tier)
        .bind(baseline_id)
        .bind(expires_at)
        .execute(self.pool.pool())
        .await
        .unwrap();
    }

    async fn insert_certificate_task(
        &self,
        task_id: &str,
        merge_version: i32,
        baseline_id: &str,
        required_imports: &str,
        created_at: f64,
    ) {
        let source = format!("theorem cert_{task_id} : True := trivial");
        sqlx::query(
            "INSERT INTO tasks(
                 task_id, module_name, frozen_statement, imports, backend,
                 merge_version, merged_source
             ) VALUES ($1, $2, 'True', '[]', 'lean', $3, $4)",
        )
        .bind(task_id)
        .bind(format!("Conjectures.Test.{task_id}"))
        .bind(merge_version)
        .bind(&source)
        .execute(self.pool.pool())
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO certificate_jobs(
                 task_id, merge_version, source_sha256, baseline_id, baseline_json,
                 required_imports, status, created_at
             ) VALUES (
                 $1, $2, encode(sha256(convert_to($3, 'UTF8')), 'hex'),
                 $4, '{}', $5, 'QUEUED', $6
             )",
        )
        .bind(task_id)
        .bind(merge_version)
        .bind(&source)
        .bind(baseline_id)
        .bind(required_imports)
        .bind(created_at)
        .execute(self.pool.pool())
        .await
        .unwrap();
    }

    async fn verification_job_status(&self, job_id: &str) -> String {
        sqlx::query_scalar("SELECT status FROM verification_jobs WHERE job_id = $1")
            .bind(job_id)
            .fetch_one(self.pool.pool())
            .await
            .unwrap()
    }
}

fn trusted_caller(member: &str) -> WorkerCaller {
    WorkerCaller {
        member_id: Some(member.into()),
        trusted_verifier: true,
        roles: vec!["trusted_verifier".into()],
    }
}

fn draft_caller(member: Option<&str>) -> WorkerCaller {
    WorkerCaller {
        member_id: member.map(str::to_string),
        trusted_verifier: false,
        roles: vec!["draft_verifier".into()],
    }
}

fn admin_caller() -> WorkerCaller {
    WorkerCaller {
        member_id: Some("ops".into()),
        trusted_verifier: true,
        roles: vec!["admin".into()],
    }
}

fn prover_caller(member: &str) -> WorkerCaller {
    WorkerCaller {
        member_id: Some(member.into()),
        trusted_verifier: false,
        roles: vec!["prover".into()],
    }
}

fn heartbeat_req(worker_id: &str, version: &str, caps: &str) -> WorkerHeartbeatInput {
    WorkerHeartbeatInput {
        worker_id: worker_id.into(),
        backend: "lean".into(),
        worker_version: version.into(),
        max_concurrency: 2,
        active_jobs: 0,
        memory_tier: "16g".into(),
        available_memory_bytes: Some(16 * 1024 * 1024 * 1024),
        capabilities_json: caps.into(),
    }
}

#[tokio::test]
async fn certificate_renewal_and_completion_require_the_members_own_heavy_session() {
    let Some(fx) = PgFixture::new().await else {
        return;
    };
    let svc = VerifierService::new(fx.repo.clone(), "lean", HealthPolicyConfig::default());
    let owner = trusted_caller("alice");
    let now = 1_000.0;
    svc.record_heartbeat(
        &owner,
        &heartbeat_req("w-alice", "2.14.0", r#"{"protocol_version":2}"#),
        now,
    )
    .await
    .unwrap();
    fx.insert_admission(
        "lease-grant",
        "alice",
        "w-alice",
        "heavy",
        "fixture",
        now + 60.0,
    )
    .await;
    fx.insert_certificate_task("fixture", 1, "fixture", "[]", now)
        .await;
    sqlx::query(
        "UPDATE certificate_jobs
         SET status = 'CLAIMED', worker_id = 'w-alice', worker_admission = 'lease-grant',
             lease_epoch = 2, lease_expires_at = $1
         WHERE task_id = 'fixture'",
    )
    .bind(now + 90.0)
    .execute(fx.pool.pool())
    .await
    .unwrap();
    sqlx::query("UPDATE verifier_workers SET active_jobs = 1 WHERE worker_id = 'w-alice'")
        .execute(fx.pool.pool())
        .await
        .unwrap();

    let heartbeat = HeartbeatCertificateInput {
        task_id: "fixture".into(),
        worker_id: "w-alice".into(),
        lease_epoch: 2,
        merge_version: 1,
        admission_token_hash: "lease-grant".into(),
        lease_ttl_seconds: Some(300.0),
    };
    assert!(matches!(
        svc.heartbeat_certificate_job(&admin_caller(), &heartbeat, now)
            .await,
        Err(DomainError::Forbidden(_))
    ));
    assert!(matches!(
        svc.heartbeat_certificate_job(&owner, &heartbeat, now + 61.0)
            .await,
        Err(DomainError::Forbidden(_))
    ));
    let stale = HeartbeatCertificateInput {
        merge_version: 0,
        ..heartbeat.clone()
    };
    assert!(matches!(
        svc.heartbeat_certificate_job(&owner, &stale, now).await,
        Err(DomainError::Conflict(_))
    ));
    assert!(
        svc.heartbeat_certificate_job(&owner, &heartbeat, now)
            .await
            .unwrap()
            >= now + 300.0
    );

    let req = CompleteCertificateJobRequest {
        task_id: "fixture".into(),
        worker_id: "w-alice".into(),
        lease_epoch: 2,
        merge_version: 1,
        admission_token_hash: "lease-grant".into(),
        outcome: CertificateJobOutcome::Failed(Some("example failure".into())),
        now,
    };
    assert!(matches!(
        svc.complete_certificate_job(&admin_caller(), req.clone())
            .await,
        Err(DomainError::Forbidden(_))
    ));
    let expired = CompleteCertificateJobRequest {
        now: now + 61.0,
        ..req.clone()
    };
    assert!(matches!(
        svc.complete_certificate_job(&owner, expired).await,
        Err(DomainError::Forbidden(_))
    ));
    svc.complete_certificate_job(&owner, req).await.unwrap();
    fx.finish().await;
}

#[tokio::test]
async fn heartbeat_pages_acknowledge_then_publish_complete_inventory() {
    use serde_json::{json, Value};
    let Some(fx) = PgFixture::new().await else {
        return;
    };
    let repo = &fx.repo;
    let svc = VerifierService::new(repo.clone(), "lean", HealthPolicyConfig::default());
    let caller = trusted_caller("alice");
    let initial = heartbeat_req("w-pages", "2.14.0", r#"{"modules":["Old"]}"#);
    svc.record_heartbeat(&caller, &initial, 100.0)
        .await
        .unwrap();
    let id = "ab".repeat(16);
    let build = format!("Batteries@{}", "ab".repeat(32));
    let page = |index, modules: Value| {
        heartbeat_req(
            "w-pages",
            "2.14.0",
            &json!({
                "inventory_batch": {"id":id,"index":index,"total":2},
                "modules": modules, "module_builds": [build, build], "certificate_modules": [],
                "local_environment_id": format!("sha256:{}", "ab".repeat(32)),
                "profile_inventory_at": 9999,
                "mathlib_available": true, "selfcheck": {"interval_seconds": 60, "result": null}
            })
            .to_string(),
        )
    };
    let pending = svc
        .record_heartbeat(&caller, &page(0, json!(["Z", "Batteries", "Z"])), 110.0)
        .await
        .unwrap();
    assert_eq!(pending.inventory_batch.as_deref(), Some(id.as_str()));
    assert!(pending.selfcheck.is_empty());
    let previous = repo.get_worker("w-pages", 110.0).await.unwrap().unwrap();
    assert_eq!(previous.last_heartbeat_at, 100.0);
    assert_eq!(
        serde_json::from_str::<Value>(&previous.capabilities_json).unwrap()["modules"],
        json!(["Old"])
    );
    let done = svc
        .record_heartbeat(
            &caller,
            &page(1, json!(["A", "Z", "Mathlib", "Mathlib.Data"])),
            120.0,
        )
        .await
        .unwrap();
    assert!(done.inventory_batch.is_none());
    assert_eq!(
        done.selfcheck["selfcheck_challenge"]["environments"]["L1_MATHLIB"]["imports"],
        json!(["Lean", "Batteries", "Mathlib"])
    );
    let published = repo.get_worker("w-pages", 120.0).await.unwrap().unwrap();
    let caps: Value = serde_json::from_str(&published.capabilities_json).unwrap();
    assert_eq!(published.last_heartbeat_at, 120.0);
    assert_eq!(caps["modules"], json!(["A", "Batteries", "Z"]));
    assert_eq!(caps["module_builds"], json!([build]));
    assert_eq!(caps["profile_inventory_at"], 120.0);
    assert_eq!(caps["certificate_modules"], json!([]));
    assert!(caps.get("inventory_batch").is_none());
    fx.finish().await;
}

#[tokio::test]
async fn worker_can_claim_after_publishing_more_than_one_page_of_modules() {
    use serde_json::json;
    let Some(fx) = PgFixture::new().await else {
        return;
    };
    let repo = &fx.repo;
    let svc = VerifierService::new(repo.clone(), "lean", HealthPolicyConfig::default());
    let caller = trusted_caller("alice");
    let id = "b".repeat(32);
    let modules: Vec<_> = (0..16_384).map(|i| format!("Module{i}")).collect();
    for (index, names) in [modules, vec!["LastModule".into()]].into_iter().enumerate() {
        let caps =
            json!({"inventory_batch": {"id": id, "index": index, "total": 2}, "modules": names});
        svc.record_heartbeat(
            &caller,
            &heartbeat_req("large", "2.14.0", &caps.to_string()),
            100.0,
        )
        .await
        .unwrap();
    }
    let worker = repo.get_worker("large", 101.0).await.unwrap().unwrap();
    let caps: serde_json::Value = serde_json::from_str(&worker.capabilities_json).unwrap();
    assert_eq!(caps["modules"].as_array().unwrap().len(), 16_385);
    sqlx::query(
        "INSERT INTO verification_jobs(job_id, kind, backend, source, created_at)
         VALUES ('job', 'L1', 'lean', '', 100.0)",
    )
    .execute(fx.pool.pool())
    .await
    .unwrap();
    let claim = ClaimJobInput {
        worker_id: "large".into(),
        backend: "lean".into(),
        ..Default::default()
    };
    assert_eq!(
        svc.claim_verification_job(&caller, &claim, 101.0)
            .await
            .unwrap()
            .unwrap()
            .job_id,
        "job"
    );
    fx.finish().await;
}

#[tokio::test]
async fn expired_or_superseded_pages_do_not_replace_published_inventory() {
    use serde_json::json;
    let Some(fx) = PgFixture::new().await else {
        return;
    };
    let repo = &fx.repo;
    let svc = VerifierService::new(repo.clone(), "lean", HealthPolicyConfig::default());
    let owner = trusted_caller("alice");
    let page = |id: &str, index, name| {
        let caps = json!({
            "modules": [name],
            "inventory_batch": {"id": id.repeat(32), "index": index, "total": 2}
        });
        heartbeat_req("worker", "2.14.0", &caps.to_string())
    };
    let single = heartbeat_req("worker", "2.14.0", r#"{"modules":["Old"]}"#);
    svc.record_heartbeat(&owner, &single, 100.0).await.unwrap();
    svc.record_heartbeat(&owner, &page("a", 0, "Abandoned"), 101.0)
        .await
        .unwrap();
    assert!(svc
        .record_heartbeat(&trusted_caller("bob"), &page("a", 1, "Foreign"), 102.0)
        .await
        .is_err());
    svc.record_heartbeat(&owner, &page("b", 0, "Valid"), 103.0)
        .await
        .unwrap();
    assert!(svc
        .record_heartbeat(&owner, &page("a", 1, "Late"), 104.0)
        .await
        .is_err());
    assert!(svc
        .record_heartbeat(&owner, &page("b", 1, "Expired"), 403.0)
        .await
        .is_err());
    svc.record_heartbeat(&owner, &page("c", 0, "Discarded"), 404.0)
        .await
        .unwrap();
    svc.record_heartbeat(&owner, &single, 405.0).await.unwrap();
    assert!(svc
        .record_heartbeat(&owner, &page("c", 1, "Late"), 406.0)
        .await
        .is_err());
    let w = repo.get_worker("worker", 406.0).await.unwrap().unwrap();
    assert_eq!(w.last_heartbeat_at, 405.0);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&w.capabilities_json).unwrap()["modules"],
        json!(["Old"])
    );
    fx.finish().await;
}

#[tokio::test]
async fn a_replacement_instance_cannot_complete_another_instances_batch() {
    use serde_json::json;
    let Some(fx) = PgFixture::new().await else {
        return;
    };
    let svc = VerifierService::new(fx.repo.clone(), "lean", HealthPolicyConfig::default());
    let caller = trusted_caller("alice");
    let page = |index, instance: &str| {
        let caps = json!({
            "modules": [format!("Page{index}")],
            "inventory_batch": {"id": "a".repeat(32), "index": index, "total": 2},
            "selfcheck": {"interval_seconds": 30, "result": null},
            "selfcheck_instance": instance.repeat(32)
        });
        heartbeat_req("worker", "2.14.0", &caps.to_string())
    };
    let ack = svc
        .record_heartbeat(&caller, &page(0, "b"), 100.0)
        .await
        .unwrap();
    assert!(ack.inventory_batch.is_some());
    assert!(svc
        .record_heartbeat(&caller, &page(1, "c"), 101.0)
        .await
        .is_err());
    let final_page = svc
        .record_heartbeat(&caller, &page(1, "b"), 102.0)
        .await
        .unwrap();
    assert!(final_page.inventory_batch.is_none());
    assert_eq!(final_page.selfcheck["selfcheck_generation"], 1);
    let active = svc
        .record_heartbeat(&caller, &page(0, "b"), 103.0)
        .await
        .unwrap();
    assert!(active.inventory_batch.is_some());
    let replacement = svc
        .record_heartbeat(&caller, &page(0, "c"), 104.0)
        .await
        .unwrap();
    assert!(replacement.inventory_batch.is_some());
    let promoted = svc
        .record_heartbeat(&caller, &page(1, "c"), 105.0)
        .await
        .unwrap();
    assert_eq!(promoted.selfcheck["selfcheck_generation"], 2);
    let retired = svc
        .record_heartbeat(&caller, &page(0, "b"), 106.0)
        .await
        .unwrap();
    assert!(retired.inventory_batch.is_none());
    assert_eq!(retired.selfcheck["selfcheck_retired"], true);
    fx.finish().await;
}

#[tokio::test]
async fn invalid_inventory_pages_cannot_publish_a_heartbeat() {
    use serde_json::json;
    let Some(fx) = PgFixture::new().await else {
        return;
    };
    let repo = &fx.repo;
    let svc = VerifierService::new(repo.clone(), "lean", HealthPolicyConfig::default());
    let caller = trusted_caller("alice");
    let id = "b".repeat(32);
    for caps in [
        json!({"inventory_batch": {"id": "wrong", "index": 0, "total": 2}}),
        json!({"inventory_batch": {"id": id, "index": true, "total": 2}}),
        json!({"inventory_batch": {"id": id, "index": 2, "total": 2}}),
        json!({"inventory_batch": {"id": id, "index": 0, "total": 257}}),
        json!({"l2_modules": ["Bad..Name"]}),
        json!({"certificate_modules": "Batteries"}),
        json!({"l2_module_builds": [format!("Valid@{}", "F".repeat(64))]}),
        json!({"certificate_module_builds": [42]}),
        json!({"modules": vec!["A"; 16_385]}),
    ] {
        let req = heartbeat_req("invalid-page", "2.14.0", &caps.to_string());
        assert!(matches!(
            svc.record_heartbeat(&caller, &req, 100.0).await,
            Err(DomainError::BadRequest(_))
        ));
    }
    assert!(repo
        .get_worker("invalid-page", 100.0)
        .await
        .unwrap()
        .is_none());
    fx.finish().await;
}

#[tokio::test]
async fn heartbeat_validates_roles_protocol_version_and_sanitizes_capabilities() {
    let Some(fx) = PgFixture::new().await else {
        return;
    };
    let repo = &fx.repo;
    let svc = VerifierService::new(repo.clone(), "lean", HealthPolicyConfig::default());
    let now = 1_000.0;

    // Anonymous and prover-only callers are rejected.
    let req = heartbeat_req("w-alpha", "2.14.0", r#"{"protocol_version":2}"#);
    assert!(matches!(
        svc.record_heartbeat(&WorkerCaller::default(), &req, now)
            .await,
        Err(DomainError::Unauthorized(_))
    ));
    assert!(matches!(
        svc.record_heartbeat(&prover_caller("ada"), &req, now).await,
        Err(DomainError::Forbidden(_))
    ));
    // Draft verifier without member_id is rejected.
    assert!(matches!(
        svc.record_heartbeat(&draft_caller(None), &req, now).await,
        Err(DomainError::Forbidden(_))
    ));

    // Modern worker declaring protocol_version manages compatibility by protocol (#274)
    // and forged `profile_inventory_at` is stripped before persistence.
    let modern = heartbeat_req(
        "w-modern",
        "2.9.0",
        r#"{"protocol_version":2,"kinds":["L1","L2","AXIOMS"],"profile_inventory_at":999999}"#,
    );
    let resp = svc
        .record_heartbeat(&trusted_caller("alice"), &modern, now)
        .await
        .expect("modern heartbeat");
    assert!(resp.ok);
    assert!(!resp.update_available);
    assert_eq!(resp.protocol_version, Some(2));
    assert_eq!(resp.effective_kinds, vec!["L1", "L2", "AXIOMS"]);
    let stored = repo.get_worker("w-modern", now).await.unwrap().unwrap();
    assert!(!stored.capabilities_json.contains("profile_inventory_at"));

    // Legacy Lean worker < 2.10.0 without protocol_version is restricted to L2 and marked outdated.
    let legacy = heartbeat_req("w-legacy", "2.9.1", r#"{"kinds":["L1","L2","AXIOMS"]}"#);
    let legacy_resp = svc
        .record_heartbeat(&trusted_caller("alice"), &legacy, now)
        .await
        .expect("legacy heartbeat");
    assert!(legacy_resp.update_available);
    assert_eq!(legacy_resp.effective_kinds, vec!["L2"]);

    // Worker ownership conflict when another member tries to hijack the same worker_id.
    assert!(matches!(
        svc.record_heartbeat(&trusted_caller("bob"), &modern, now + 1.0)
            .await,
        Err(DomainError::Conflict(_))
    ));

    // Invalid inputs map to BadRequest.
    let bad_tier = WorkerHeartbeatInput {
        memory_tier: "64g".into(),
        ..modern.clone()
    };
    assert!(matches!(
        svc.record_heartbeat(&trusted_caller("alice"), &bad_tier, now)
            .await,
        Err(DomainError::BadRequest(_))
    ));
    fx.finish().await;
}

#[tokio::test]
async fn heartbeat_drops_unknown_capabilities_and_rejects_oversized_payload() {
    let Some(fx) = PgFixture::new().await else {
        return;
    };
    let repo = &fx.repo;
    let svc = VerifierService::new(repo.clone(), "lean", HealthPolicyConfig::default());
    let now = 1_000.0;
    let caller = trusted_caller("alice");

    let req = heartbeat_req(
        "w-bounded",
        "2.14.0",
        r#"{"protocol_version":2,"kinds":["L1"],"unknown_blob":{"nested":["drop"]}}"#,
    );
    svc.record_heartbeat(&caller, &req, now)
        .await
        .expect("valid heartbeat");
    let stored = repo.get_worker("w-bounded", now).await.unwrap().unwrap();
    let caps: serde_json::Value = serde_json::from_str(&stored.capabilities_json).unwrap();
    assert_eq!(caps["protocol_version"].as_u64(), Some(2));
    assert!(caps.get("unknown_blob").is_none());

    let oversized = format!(
        r#"{{"protocol_version":2,"unknown_blob":"{}"}}"#,
        "x".repeat(MAX_CAPABILITIES_BYTES)
    );
    let req = heartbeat_req("w-oversized", "2.14.0", &oversized);
    assert!(matches!(
        svc.record_heartbeat(&caller, &req, now).await,
        Err(DomainError::BadRequest(message)) if message.contains("exceeds")
    ));
    assert!(repo.get_worker("w-oversized", now).await.unwrap().is_none());
    fx.finish().await;
}

#[tokio::test]
async fn heartbeat_rejects_oversized_known_fields_and_nested_objects() {
    use serde_json::json;
    let Some(fx) = PgFixture::new().await else {
        return;
    };
    let repo = &fx.repo;
    let svc = VerifierService::new(repo.clone(), "lean", HealthPolicyConfig::default());
    let now = 1_000.0;
    let caller = trusted_caller("alice");

    // A draft verifier used to fit a ~6 MiB string in a known field below the
    // heartbeat byte cap; the field itself must now be bounded before storage
    // and before any self-check challenge echoes it back.
    let oversized_toolchain = format!(
        r#"{{"protocol_version":2,"toolchain":"{}"}}"#,
        "a".repeat(6 * 1024 * 1024)
    );
    assert!(matches!(
        svc.record_heartbeat(
            &caller,
            &heartbeat_req("w-big-toolchain", "2.14.0", &oversized_toolchain),
            now,
        )
        .await,
        Err(DomainError::BadRequest(message)) if message.contains("toolchain")
    ));
    assert!(repo
        .get_worker("w-big-toolchain", now)
        .await
        .unwrap()
        .is_none());

    let invalid_caps = [
        json!({"protocol_version": 2, "memory_pressure": {"paused": false, "unknown": "x"}}),
        json!({"protocol_version": 2, "memory_pressure": {"paused": false, "available_bytes": -1}}),
        json!({"protocol_version": 2, "overlay_profiles": {"OTHER": "x"}}),
        json!({
            "protocol_version": 2,
            "cached_overlays": vec![format!("A@{}", "a".repeat(64)); 257]
        }),
        json!({"protocol_version": 2, "mathlib_rev": "a".repeat(257)}),
    ];
    for (index, caps) in invalid_caps.into_iter().enumerate() {
        let worker = format!("w-invalid-caps-{index}");
        assert!(
            matches!(
                svc.record_heartbeat(
                    &caller,
                    &heartbeat_req(&worker, "2.14.0", &caps.to_string()),
                    now,
                )
                .await,
                Err(DomainError::BadRequest(_))
            ),
            "capability fixture {index} must be rejected"
        );
        assert!(repo.get_worker(&worker, now).await.unwrap().is_none());
    }
    fx.finish().await;
}

#[tokio::test]
async fn heartbeat_sanitizes_hardware_and_preserves_last_sample() {
    let Some(fx) = PgFixture::new().await else {
        return;
    };
    let repo = &fx.repo;
    let svc = VerifierService::new(repo.clone(), "lean", HealthPolicyConfig::default());
    let now = 5_000.0;
    let alice = trusted_caller("alice");

    let valid = heartbeat_req(
        "w-hw",
        "2.14.0",
        r#"{"protocol_version":2,"hardware":{"collected_at":4900.0,"cpu":{"model":"EPYC","arch":"x86_64","logical_cores":32,"physical_cores":16,"mhz":2800},"memory":{"total_bytes":64000000000,"available_bytes":32000000000},"container":null,"cpu_throttle":null,"disk":{"total_bytes":1000000000000,"free_bytes":500000000000},"system":{"kernel":"6.8.0","os":"Linux"},"unknown":"drop-me"}}"#,
    );
    svc.record_heartbeat(&alice, &valid, now)
        .await
        .expect("valid hardware heartbeat");
    let stored = repo.get_worker("w-hw", now).await.unwrap().unwrap();
    let hardware = stored.hardware.expect("hardware stored");
    assert_eq!(hardware["cpu"]["model"], "EPYC");
    assert_eq!(hardware["memory"]["total_bytes"], 64_000_000_000u64);
    assert!(hardware.get("unknown").is_none());
    assert_eq!(stored.hardware_at, Some(4_900.0));

    let mut delayed = valid.clone();
    delayed.capabilities_json = valid
        .capabilities_json
        .replace("4900.0", "4800.0")
        .replace("EPYC", "old");
    svc.record_heartbeat(&alice, &delayed, now + 0.5)
        .await
        .unwrap();
    let stored = repo.get_worker("w-hw", now + 0.5).await.unwrap().unwrap();
    assert_eq!(stored.last_heartbeat_at, now + 0.5);
    assert_eq!(stored.hardware_at, Some(4900.0));
    assert_eq!(stored.hardware.unwrap()["cpu"]["model"], "EPYC");

    // A later heartbeat without hardware keeps the last good sample.
    let no_hw = heartbeat_req("w-hw", "2.14.0", r#"{"protocol_version":2}"#);
    svc.record_heartbeat(&alice, &no_hw, now + 1.0)
        .await
        .expect("heartbeat without hardware");
    let stored = repo.get_worker("w-hw", now + 1.0).await.unwrap().unwrap();
    assert_eq!(stored.hardware_at, Some(4_900.0));
    assert_eq!(stored.hardware.unwrap()["cpu"]["logical_cores"], 32);

    // Malformed hardware is ignored, never rejected, and does not erase the sample.
    let malformed = heartbeat_req(
        "w-hw",
        "2.14.0",
        r#"{"protocol_version":2,"hardware":{"collected_at":"not-a-number"}}"#,
    );
    svc.record_heartbeat(&alice, &malformed, now + 2.0)
        .await
        .expect("malformed hardware must not fail heartbeat");
    let stored = repo.get_worker("w-hw", now + 2.0).await.unwrap().unwrap();
    assert_eq!(stored.hardware_at, Some(4_900.0));

    // JSON can represent U+0000 in a string, but PostgreSQL JSONB cannot.
    // Reject the complete sample before persistence while accepting heartbeat.
    let nul = heartbeat_req(
        "w-hw",
        "2.14.0",
        r#"{"protocol_version":2,"hardware":{"collected_at":4999.0,"cpu":{"model":"bad\u0000cpu","arch":"x86_64","logical_cores":2},"memory":{"total_bytes":1024},"disk":{"total_bytes":1024,"free_bytes":1024},"system":{"kernel":"6.8","os":"Linux"}}}"#,
    );
    svc.record_heartbeat(&alice, &nul, now + 3.0)
        .await
        .expect("NUL hardware must not fail heartbeat");
    let stored = repo.get_worker("w-hw", now + 3.0).await.unwrap().unwrap();
    assert_eq!(stored.last_heartbeat_at, now + 3.0);
    assert_eq!(stored.hardware_at, Some(4_900.0));
    assert_eq!(stored.hardware.unwrap()["cpu"]["model"], "EPYC");
    fx.finish().await;
}

#[tokio::test]
async fn lean_verification_claim_requires_active_admission_for_draft_caller() {
    let Some(fx) = PgFixture::new().await else {
        return;
    };
    let svc = VerifierService::new(fx.repo.clone(), "lean", HealthPolicyConfig::default());
    let now = 2_000.0;
    let caller = draft_caller(Some("alice"));
    svc.record_heartbeat(
        &caller,
        &heartbeat_req("w", "2.14.0", r#"{"protocol_version":2}"#),
        now,
    )
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO verification_jobs(job_id, kind, backend, source, trust_tier, created_at)
         VALUES ('draft-job', 'L1', 'lean', '', 'DRAFT', $1)",
    )
    .bind(now)
    .execute(fx.pool.pool())
    .await
    .unwrap();
    fx.insert_admission("grant", "alice", "w", "basic", "baseline", now + 60.0)
        .await;
    let mut claim = ClaimJobInput {
        worker_id: "w".into(),
        backend: "lean".into(),
        ..Default::default()
    };
    for token in [None, Some("unknown".into())] {
        claim.admission_token_hash = token;
        assert!(matches!(
            svc.claim_verification_job(&caller, &claim, now).await,
            Err(DomainError::Forbidden(_))
        ));
    }
    claim.only_own = true;
    claim.admission_token_hash = None;
    assert!(matches!(
        svc.claim_verification_job(&caller, &claim, now).await,
        Err(DomainError::Forbidden(_))
    ));
    claim.only_own = false;
    claim.admission_token_hash = Some("grant".into());
    let job = svc
        .claim_verification_job(&caller, &claim, now)
        .await
        .unwrap()
        .expect("basic admission can claim a draft job");
    assert_eq!(job.job_id, "draft-job");
    assert_eq!(job.lease_epoch, 1);
    fx.finish().await;
}

#[tokio::test]
async fn claim_respects_memory_tier_dispatch_health_and_slot_capacity() {
    let Some(fx) = PgFixture::new().await else {
        return;
    };
    let svc = VerifierService::new(fx.repo.clone(), "lean", HealthPolicyConfig::default());
    let now = 2_000.0;
    let alice = trusted_caller("alice");

    // Register an 8g worker with max_concurrency = 1.
    let mut hb = heartbeat_req("w-8g", "2.14.0", r#"{"protocol_version":2}"#);
    hb.memory_tier = "8g".into();
    hb.max_concurrency = 1;
    svc.record_heartbeat(&alice, &hb, now).await.unwrap();

    // Seed a 16g job and an 8g job.
    sqlx::query(
        "INSERT INTO verification_jobs(
             job_id, kind, backend, memory_tier, source, priority, created_at
         ) VALUES
             ('vj_heavy', 'L1', 'lean', '16g', '', 10, $1),
             ('vj_light', 'L1', 'lean', '8g', '', 1, $2)",
    )
    .bind(now - 5.0)
    .bind(now - 2.0)
    .execute(fx.pool.pool())
    .await
    .unwrap();

    // 8g worker skips 16g job and claims 8g job.
    let claimed = svc
        .claim_verification_job(
            &alice,
            &ClaimJobInput {
                worker_id: "w-8g".into(),
                instance_id: None,
                backend: "lean".into(),
                ..Default::default()
            },
            now,
        )
        .await
        .unwrap()
        .expect("should claim 8g job");
    assert_eq!(claimed.job_id, "vj_light");
    assert_eq!(claimed.lease_epoch, 1);

    // Worker is now at max_concurrency=1, so second claim returns None.
    sqlx::query(
        "INSERT INTO verification_jobs(job_id, kind, backend, memory_tier, source, created_at)
         VALUES ('vj_light_2', 'L1', 'lean', '8g', '', $1)",
    )
    .bind(now)
    .execute(fx.pool.pool())
    .await
    .unwrap();
    assert!(svc
        .claim_verification_job(
            &alice,
            &ClaimJobInput {
                worker_id: "w-8g".into(),
                instance_id: None,
                backend: "lean".into(),
                ..Default::default()
            },
            now + 1.0,
        )
        .await
        .unwrap()
        .is_none());

    // Heartbeat extends the lease; wrong epoch returns Conflict.
    let next_exp = svc
        .heartbeat_verification_job(&alice, "vj_light", "w-8g", 1, Some(120.0), now + 10.0)
        .await
        .expect("heartbeat succeeds");
    assert!((next_exp - (now + 130.0)).abs() < 1e-6);
    assert!(matches!(
        svc.heartbeat_verification_job(&alice, "vj_light", "w-8g", 99, Some(120.0), now + 10.0)
            .await,
        Err(DomainError::Conflict(_))
    ));
    fx.finish().await;
}

#[tokio::test]
async fn env_fault_requeues_triggers_auto_cooldown_and_preserves_active_cooldown() {
    let Some(fx) = PgFixture::new().await else {
        return;
    };
    let policy = HealthPolicyConfig {
        env_streak: 2,
        cooldown_min_seconds: 60,
        cooldown_max_seconds: 1800,
        ..Default::default()
    };
    let repo = &fx.repo;
    let svc = VerifierService::new(repo.clone(), "lean", policy);
    let now = 3_000.0;
    let alice = trusted_caller("alice");

    svc.record_heartbeat(
        &alice,
        &heartbeat_req("w-flaky", "2.14.0", r#"{"protocol_version":2}"#),
        now,
    )
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO verification_jobs(job_id, kind, backend, source, max_attempts, created_at)
         VALUES
             ('vj_retry', 'L1', 'lean', '', 3, $1),
             ('vj_inflight', 'L1', 'lean', '', 3, $2)",
    )
    .bind(now - 1.0)
    .bind(now)
    .execute(fx.pool.pool())
    .await
    .unwrap();

    // Claim both jobs (max_concurrency = 2).
    let job1 = svc
        .claim_verification_job(
            &alice,
            &ClaimJobInput {
                worker_id: "w-flaky".into(),
                instance_id: None,
                backend: "lean".into(),
                ..Default::default()
            },
            now,
        )
        .await
        .unwrap()
        .unwrap();
    let inflight = svc
        .claim_verification_job(
            &alice,
            &ClaimJobInput {
                worker_id: "w-flaky".into(),
                instance_id: None,
                backend: "lean".into(),
                ..Default::default()
            },
            now,
        )
        .await
        .unwrap()
        .unwrap();

    let env_report = VerifyResultReport {
        ok: false,
        guard_ok: true,
        backend: "lean".into(),
        compiler_checked: false,
        duration_ms: 420,
        diagnostic: "cannot connect to the docker daemon".into(),
        ..Default::default()
    };

    // First ENV_FAULT: requeued (attempts 1 < max 3), env_streak becomes 1, no cooldown yet.
    let out1 = svc
        .complete_verification_job(
            &alice,
            &CompleteJobInput {
                job_id: job1.job_id.clone(),
                worker_id: "w-flaky".into(),
                lease_epoch: job1.lease_epoch,
                report: env_report.clone(),
            },
            now + 5.0,
        )
        .await
        .unwrap();
    assert_eq!(out1.execution_class, Some(ExecutionClass::EnvFault));
    assert!(out1.retryable);
    assert!(!out1.counts_toward_job_outcome);
    let w_after_1 = repo
        .get_worker("w-flaky", now + 5.0)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(w_after_1.jobs_failed_env, 1);
    assert_eq!(w_after_1.env_streak, 1);
    assert!(w_after_1.cooldown_until.is_none());

    // Re-claim the requeued job and hit a second ENV_FAULT -> trips WORKER_AUTO_COOLDOWN (60s).
    let job1_retry = svc
        .claim_verification_job(
            &alice,
            &ClaimJobInput {
                worker_id: "w-flaky".into(),
                instance_id: None,
                backend: "lean".into(),
                ..Default::default()
            },
            now + 6.0,
        )
        .await
        .unwrap()
        .expect("requeued job should be claimable again");
    assert_eq!(job1_retry.job_id, job1.job_id);
    assert_eq!(job1_retry.lease_epoch, 2);

    svc.complete_verification_job(
        &alice,
        &CompleteJobInput {
            job_id: job1_retry.job_id,
            worker_id: "w-flaky".into(),
            lease_epoch: job1_retry.lease_epoch,
            report: env_report,
        },
        now + 10.0,
    )
    .await
    .unwrap();

    let w_cooled = repo
        .get_worker("w-flaky", now + 10.0)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(w_cooled.cooldown_until, Some(now + 70.0));
    assert_eq!(w_cooled.cooldown_level, 1);
    assert_eq!(
        w_cooled.cooldown_reason.as_deref(),
        Some("ENV_FAULT_STREAK")
    );

    // While in cooldown, worker cannot claim new jobs.
    assert!(svc
        .claim_verification_job(
            &alice,
            &ClaimJobInput {
                worker_id: "w-flaky".into(),
                instance_id: None,
                backend: "lean".into(),
                ..Default::default()
            },
            now + 20.0,
        )
        .await
        .unwrap()
        .is_none());

    // An earlier in-flight healthy completion CANNOT lift an active cooldown.
    let ok_out = svc
        .complete_verification_job(
            &alice,
            &CompleteJobInput {
                job_id: inflight.job_id,
                worker_id: "w-flaky".into(),
                lease_epoch: inflight.lease_epoch,
                report: VerifyResultReport {
                    ok: true,
                    guard_ok: true,
                    backend: "lean".into(),
                    compiler_checked: true,
                    duration_ms: 800,
                    ..Default::default()
                },
            },
            now + 25.0,
        )
        .await
        .unwrap();
    assert!(ok_out.effective_ok);
    let w_still_cooled = repo
        .get_worker("w-flaky", now + 25.0)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(w_still_cooled.cooldown_until, Some(now + 70.0));
    assert_eq!(w_still_cooled.jobs_completed, 1);

    let events = svc
        .list_health_events(&admin_caller(), None, 10)
        .await
        .unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].event, "WORKER_AUTO_COOLDOWN");
    fx.finish().await;
}

async fn claimed_fixture(
    kind: &str,
    backend: &str,
    tier: &str,
) -> Option<(
    PgFixture,
    VerifierService<PgRepositories>,
    WorkerCaller,
    CompleteJobInput,
)> {
    let fx = PgFixture::new().await?;
    let svc = VerifierService::new(fx.repo.clone(), "mock", HealthPolicyConfig::default());
    let caller = trusted_caller("alice");
    let mut heartbeat = heartbeat_req(
        "w",
        "2.14.0",
        r#"{"protocol_version":2,"kinds":["L1","L2","AXIOMS"]}"#,
    );
    heartbeat.backend = backend.into();
    heartbeat.memory_tier = "32g".into();
    heartbeat.available_memory_bytes = Some(32 * 1024 * 1024 * 1024);
    svc.record_heartbeat(&caller, &heartbeat, 100.0)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO verification_jobs(
             job_id, kind, backend, memory_tier, source, max_attempts, created_at
         ) VALUES ('job', $1, $2, $3, '', 2, 99.0)",
    )
    .bind(kind)
    .bind(backend)
    .bind(tier)
    .execute(fx.pool.pool())
    .await
    .unwrap();
    let job = svc
        .claim_verification_job(
            &caller,
            &ClaimJobInput {
                worker_id: "w".into(),
                backend: backend.into(),
                ..Default::default()
            },
            100.0,
        )
        .await
        .unwrap()
        .expect("claim the synthetic job");
    let input = CompleteJobInput {
        job_id: job.job_id,
        worker_id: job.worker_id,
        lease_epoch: job.lease_epoch,
        report: VerifyResultReport {
            ok: true,
            guard_ok: true,
            backend: backend.into(),
            ..Default::default()
        },
    };
    Some((fx, svc, caller, input))
}

#[tokio::test]
async fn completion_uses_the_claimed_job_even_after_a_backend_change() {
    let Some((fx, svc, caller, mut input)) = claimed_fixture("L1", "lean", "8g").await else {
        return;
    };
    let mut heartbeat = heartbeat_req("w", "2.14.0", r#"{"protocol_version":2}"#);
    heartbeat.backend = "mock".into();
    svc.record_heartbeat(&caller, &heartbeat, 101.0)
        .await
        .unwrap();
    for backend in ["mock", "lean"] {
        input.report.backend = backend.into();
        assert!(matches!(
            svc.complete_verification_job(&caller, &input, 102.0).await,
            Err(DomainError::BadRequest(_))
        ));
    }
    // Both invalid receipts leave the lease intact for a corrected report.
    input.report.compiler_checked = true;
    assert!(
        svc.complete_verification_job(&caller, &input, 103.0)
            .await
            .unwrap()
            .effective_ok
    );
    fx.finish().await;
}

#[tokio::test]
async fn completion_honors_l2_docker_and_mock_receipts() {
    let Some((fx, svc, caller, mut input)) = claimed_fixture("L2", "lean", "16g").await else {
        return;
    };
    input.report.compiler_checked = true;
    assert!(matches!(
        svc.complete_verification_job(&caller, &input, 101.0).await,
        Err(DomainError::BadRequest(_))
    ));
    input.report.backend = "docker".into();
    assert!(
        svc.complete_verification_job(&caller, &input, 102.0)
            .await
            .unwrap()
            .effective_ok
    );
    fx.finish().await;

    let Some((fx, svc, caller, input)) = claimed_fixture("L1", "mock", "8g").await else {
        return;
    };
    assert!(
        svc.complete_verification_job(&caller, &input, 101.0)
            .await
            .unwrap()
            .effective_ok
    );
    fx.finish().await;
}

#[tokio::test]
async fn nested_oom_does_not_retry_below_the_maximum_tier_without_escalation() {
    for (kind, tier, expected) in [
        ("L1", "8g", "FAILED"),
        ("L1", "32g", "QUEUED"),
        ("L2", "16g", "QUEUED"),
    ] {
        let Some((fx, svc, caller, mut input)) = claimed_fixture(kind, "lean", tier).await else {
            return;
        };
        input.report.ok = false;
        if kind == "L2" {
            input.report.backend = "docker".into();
        }
        input.report.resource_limits = Some(serde_json::Map::from_iter([(
            "compile_cgroup_oom_kill".into(),
            serde_json::json!(1),
        )]));
        let outcome = svc
            .complete_verification_job(&caller, &input, 101.0)
            .await
            .unwrap();
        assert_eq!(outcome.execution_class, Some(ExecutionClass::ResourceLimit));
        assert!(outcome.confirmed_oom);
        assert_eq!(fx.verification_job_status("job").await, expected);
        fx.finish().await;
    }

    // One non-voting OOM report cannot decide a quorum job.
    let Some((fx, svc, caller, mut input)) = claimed_fixture("L1", "lean", "8g").await else {
        return;
    };
    sqlx::query("UPDATE verification_jobs SET required_replicas = 2 WHERE job_id = 'job'")
        .execute(fx.pool.pool())
        .await
        .unwrap();
    input.report.ok = false;
    input.report.resource_limits = Some(serde_json::Map::from_iter([(
        "compile_cgroup_oom_kill".into(),
        serde_json::json!(1),
    )]));
    let outcome = svc
        .complete_verification_job(&caller, &input, 101.0)
        .await
        .unwrap();
    assert_eq!(outcome.execution_class, Some(ExecutionClass::ResourceLimit));
    assert!(outcome.confirmed_oom);
    assert_eq!(fx.verification_job_status("job").await, "QUEUED");
    fx.finish().await;
}

#[tokio::test]
async fn non_oom_resource_limit_uses_retry_budget() {
    let Some((fx, svc, caller, mut input)) = claimed_fixture("L1", "lean", "8g").await else {
        return;
    };
    input.report.ok = false;
    input.report.diagnostic = "compiler exited with status 124".into();
    let outcome = svc
        .complete_verification_job(&caller, &input, 101.0)
        .await
        .unwrap();
    assert_eq!(outcome.execution_class, Some(ExecutionClass::ResourceLimit));
    assert!(!outcome.confirmed_oom);
    let retry = svc
        .claim_verification_job(
            &caller,
            &ClaimJobInput {
                worker_id: "w".into(),
                backend: "lean".into(),
                ..Default::default()
            },
            102.0,
        )
        .await
        .unwrap()
        .expect("one attempt remains");
    assert_eq!(retry.job_id, input.job_id);
    assert_eq!(retry.lease_epoch, input.lease_epoch + 1);
    input.lease_epoch = retry.lease_epoch;
    svc.complete_verification_job(&caller, &input, 103.0)
        .await
        .unwrap();
    assert_eq!(fx.verification_job_status("job").await, "FAILED");
    fx.finish().await;
}

#[tokio::test]
async fn thread_exhaustion_does_not_trigger_env_fault_cooldown() {
    let Some((fx, svc, caller, mut input)) = claimed_fixture("L1", "lean", "16g").await else {
        return;
    };
    let repo = &fx.repo;
    let diag = "libc++abi: terminating due to uncaught exception of type lean::exception: \
                failed to create thread: Resource temporarily unavailable\n";
    input.report.ok = false;
    input.report.compiler_checked = false;
    input.report.diagnostic = diag.into();
    input.report.errors = vec![diag.into()];

    for attempt_now in [101.0, 103.0] {
        let outcome = svc
            .complete_verification_job(&caller, &input, attempt_now)
            .await
            .unwrap();
        assert_eq!(outcome.execution_class, Some(ExecutionClass::ResourceLimit));
        assert!(!outcome.confirmed_oom);
        let worker = repo.get_worker("w", attempt_now).await.unwrap().unwrap();
        assert_eq!(worker.cooldown_until, None);
        assert_eq!(worker.cooldown_level, 0);
        assert_eq!(worker.cooldown_reason, None);
        if attempt_now == 101.0 {
            let retry = svc
                .claim_verification_job(
                    &caller,
                    &ClaimJobInput {
                        worker_id: "w".into(),
                        backend: "lean".into(),
                        ..Default::default()
                    },
                    attempt_now + 1.0,
                )
                .await
                .unwrap()
                .expect("retry attempt remains without worker cooldown");
            input.lease_epoch = retry.lease_epoch;
        }
    }
    assert_eq!(fx.verification_job_status("job").await, "FAILED");
    fx.finish().await;
}

#[tokio::test]
async fn replica_votes_do_not_spend_the_resource_retry_budget() {
    let Some((fx, svc, caller, mut input)) = claimed_fixture("L1", "lean", "8g").await else {
        return;
    };
    sqlx::query(
        r#"UPDATE verification_jobs
           SET attempts = max_attempts, required_replicas = 2,
               replica_members = '["another-member"]'
           WHERE job_id = 'job'"#,
    )
    .execute(fx.pool.pool())
    .await
    .unwrap();
    input.report.ok = false;
    input.report.diagnostic = "time limit exceeded".into();
    svc.complete_verification_job(&caller, &input, 101.0)
        .await
        .unwrap();
    assert_eq!(fx.verification_job_status("job").await, "QUEUED");
    fx.finish().await;
}

#[tokio::test]
async fn certificate_admission_and_trusted_build_guards_work() {
    let Some(fx) = PgFixture::new().await else {
        return;
    };
    let svc = VerifierService::new(fx.repo.clone(), "lean", HealthPolicyConfig::default());
    let now = 4_000.0;
    let draft = draft_caller(Some("bob"));
    let trusted = trusted_caller("alice");

    svc.record_heartbeat(
        &draft,
        &heartbeat_req("w-bob", "2.14.0", r#"{"protocol_version":2}"#),
        now,
    )
    .await
    .unwrap();
    svc.record_heartbeat(
        &trusted,
        &heartbeat_req("w-alice", "2.14.0", r#"{"protocol_version":2}"#),
        now,
    )
    .await
    .unwrap();

    fx.insert_certificate_task("task-1", 1, "base-v1", "[]", now - 1.0)
        .await;
    sqlx::query(
        "INSERT INTO module_build_jobs(
             build_key, module, backend, baseline_id, created_at, updated_at
         ) VALUES ('mb-1', 'Goldbach.Aux', 'lean', 'base-v1', $1, $1)",
    )
    .bind(now - 1.0)
    .execute(fx.pool.pool())
    .await
    .unwrap();

    // Roles alone cannot claim a private certificate source.
    for caller in [&trusted, &admin_caller()] {
        assert!(matches!(
            svc.claim_certificate_job(
                caller,
                &ClaimCertificateInput {
                    worker_id: "w-alice".into(),
                    instance_id: None,
                    baseline_id: "base-v1".into(),
                    ..Default::default()
                },
                now,
            )
            .await,
            Err(DomainError::Forbidden(_))
        ));
    }

    // Draft worker without admission cannot claim certificate or module build.
    assert!(matches!(
        svc.claim_certificate_job(
            &draft,
            &ClaimCertificateInput {
                worker_id: "w-bob".into(),
                instance_id: None,
                baseline_id: "base-v1".into(),
                ..Default::default()
            },
            now,
        )
        .await,
        Err(DomainError::Forbidden(_))
    ));
    assert!(matches!(
        svc.claim_module_build_job(
            &draft,
            &ClaimBuildInput {
                worker_id: "w-bob".into(),
                instance_id: None,
                backend: "lean".into(),
                ..Default::default()
            },
            now,
        )
        .await,
        Err(DomainError::Forbidden(_))
    ));

    for (token_hash, tier, member_id, worker_id, expires_at) in [
        ("tok_shared", "basic", "bob", "w-bob", now + 600.0),
        ("tok_adv", "heavy", "bob", "w-bob", now + 600.0),
        ("tok_expired", "heavy", "bob", "w-bob", now),
        ("tok_worker", "heavy", "bob", "w-other", now + 600.0),
        ("tok_member", "heavy", "alice", "w-bob", now + 600.0),
    ] {
        fx.insert_admission(
            token_hash, member_id, worker_id, tier, "base-v1", expires_at,
        )
        .await;
    }
    for (caller, token_hash, baseline_id) in [
        (&draft, "tok_shared", "base-v1"),
        (&draft, "tok_expired", "base-v1"),
        (&draft, "tok_worker", "base-v1"),
        (&draft, "tok_member", "base-v1"),
        (&draft, "tok_adv", "base-other"),
        (&admin_caller(), "tok_adv", "base-v1"),
    ] {
        assert!(matches!(
            svc.claim_certificate_job(
                caller,
                &ClaimCertificateInput {
                    worker_id: "w-bob".into(),
                    instance_id: None,
                    baseline_id: baseline_id.into(),
                    admission_token_hash: Some(token_hash.into()),
                    ..Default::default()
                },
                now,
            )
            .await,
            Err(DomainError::Forbidden(_))
        ));
    }

    let cert = svc
        .claim_certificate_job(
            &draft,
            &ClaimCertificateInput {
                worker_id: "w-bob".into(),
                instance_id: None,
                baseline_id: "base-v1".into(),
                admission_token_hash: Some("tok_adv".into()),
                image: Some("img@sha256:aaa".into()),
                lease_ttl_seconds: Some(300.0),
            },
            now,
        )
        .await
        .unwrap()
        .expect("advanced admission claims certificate");
    assert_eq!(cert.task_id, "task-1");

    // Trusted worker claims and completes module build cleanly.
    let build = svc
        .claim_module_build_job(
            &trusted,
            &ClaimBuildInput {
                worker_id: "w-alice".into(),
                instance_id: None,
                backend: "lean".into(),
                baseline_id: Some("base-v1".into()),
                lease_ttl_seconds: None,
            },
            now,
        )
        .await
        .unwrap()
        .expect("trusted worker claims build");
    assert_eq!(build.build_key, "mb-1");
    svc.complete_module_build_job(
        &trusted,
        &CompleteModuleBuildJobRequest {
            build_key: build.build_key,
            worker_id: "w-alice".into(),
            lease_epoch: build.lease_epoch,
            ok: true,
            diagnostic: String::new(),
            now: now + 20.0,
        },
    )
    .await
    .unwrap();
    fx.finish().await;
}

#[tokio::test]
async fn admin_cooldown_metrics_and_storage_fault_mapping() {
    let Some(fx) = PgFixture::new().await else {
        return;
    };
    let svc = VerifierService::new(fx.repo.clone(), "lean", HealthPolicyConfig::default());
    let now = 5_000.0;
    let alice = trusted_caller("alice");
    let admin = admin_caller();

    svc.record_heartbeat(
        &alice,
        &heartbeat_req("w-ops", "2.14.0", r#"{"protocol_version":2}"#),
        now,
    )
    .await
    .unwrap();

    // Non-admin cannot set cooldown or view health events.
    assert!(matches!(
        svc.set_worker_cooldown(
            &alice,
            &SetWorkerCooldownInput {
                worker_id: "w-ops".into(),
                scope: CooldownScope::Worker,
                duration_seconds: Some(300),
                reason: "maintenance".into(),
            },
            now,
        )
        .await,
        Err(DomainError::Forbidden(_))
    ));

    // Admin sets member cooldown and releases it.
    let ev1 = svc
        .set_worker_cooldown(
            &admin,
            &SetWorkerCooldownInput {
                worker_id: "w-ops".into(),
                scope: CooldownScope::Member,
                duration_seconds: Some(300),
                reason: "member inspection".into(),
            },
            now,
        )
        .await
        .unwrap();
    assert_eq!(ev1.event, "MANUAL_COOLDOWN");

    let metrics = svc.pool_metrics(now + 10.0).await.unwrap();
    assert_eq!(metrics.total_workers, 1);
    assert_eq!(metrics.online_workers, 1);
    assert_eq!(metrics.cooldown_workers, 1);
    assert_eq!(metrics.total_slots, 2);

    let ev2 = svc
        .set_worker_cooldown(
            &admin,
            &SetWorkerCooldownInput {
                worker_id: "w-ops".into(),
                scope: CooldownScope::Member,
                duration_seconds: None,
                reason: "clear cooldown".into(),
            },
            now + 15.0,
        )
        .await
        .unwrap();
    assert_eq!(ev2.event, "MANUAL_RELEASE");

    let after_first = svc
        .list_health_events(&admin, Some(ev1.id), 50)
        .await
        .unwrap();
    assert_eq!(after_first.len(), 1);
    assert_eq!(after_first[0].id, ev2.id);

    assert!(matches!(
        svc.list_health_events(&admin, Some(-1), 10).await,
        Err(DomainError::BadRequest(_))
    ));

    // Closed backing pool maps cleanly to ServiceUnavailable.
    fx.pool.close().await;
    assert!(matches!(
        svc.pool_metrics(now + 20.0).await,
        Err(DomainError::ServiceUnavailable(_))
    ));
    fx.finish().await;
}

#[test]
fn classification_handles_oom_lean_diag_and_transport() {
    use pm_service::verifier::classification::classify_verify_result;

    let oom = classify_verify_result(&VerifyResultReport {
        ok: false,
        guard_ok: true,
        backend: "lean".into(),
        compiler_checked: false,
        compile_cgroup_oom_kill: true,
        diagnostic: "killed".into(),
        ..Default::default()
    });
    assert_eq!(oom.execution_class, Some(ExecutionClass::ResourceLimit));
    assert!(oom.confirmed_oom);
    assert!(oom.retryable);

    let standalone_oom = classify_verify_result(&VerifyResultReport {
        ok: false,
        guard_ok: true,
        backend: "lean".into(),
        compiler_checked: true,
        diagnostic: "compiler terminated: OOM".into(),
        ..Default::default()
    });
    assert_eq!(
        standalone_oom.execution_class,
        Some(ExecutionClass::ResourceLimit)
    );
    assert!(!standalone_oom.confirmed_oom);
    assert!(standalone_oom.retryable);

    for text in ["exit 1370", "room", "some_oom_blowup_suffix"] {
        let report = VerifyResultReport {
            guard_ok: true,
            compiler_checked: true,
            diagnostic: text.into(),
            ..Default::default()
        };
        let outcome = classify_verify_result(&report);
        assert_eq!(
            outcome.execution_class,
            Some(ExecutionClass::LeanDiag),
            "{text}"
        );
        assert!(!outcome.confirmed_oom);
    }

    let diag = classify_verify_result(&VerifyResultReport {
        ok: false,
        guard_ok: true,
        backend: "lean".into(),
        compiler_checked: true,
        diagnostic: "Proof.lean:4:2: error: unsolved goals".into(),
        ..Default::default()
    });
    assert_eq!(diag.execution_class, Some(ExecutionClass::LeanDiag));
    assert!(!diag.retryable);
    assert!(diag.counts_toward_job_outcome);

    let transport = classify_verify_result(&VerifyResultReport {
        ok: false,
        guard_ok: true,
        backend: "lean".into(),
        compiler_checked: false,
        diagnostic: "HTTP Error 499: connection reset by peer".into(),
        ..Default::default()
    });
    assert_eq!(transport.execution_class, Some(ExecutionClass::Transport));
    assert!(transport.retryable);
}

#[tokio::test]
async fn job_heartbeat_enforces_worker_ownership_and_metrics_render_includes_pool() {
    let Some(fx) = PgFixture::new().await else {
        return;
    };
    let svc = VerifierService::new(fx.repo.clone(), "lean", HealthPolicyConfig::default());
    let now = 6_000.0;
    let alice = trusted_caller("alice");
    let bob = draft_caller(Some("bob"));

    svc.record_heartbeat(
        &alice,
        &heartbeat_req("w-own", "2.14.0", r#"{"protocol_version":2}"#),
        now,
    )
    .await
    .unwrap();

    // Another member cannot renew or complete Alice's worker leases.
    assert!(matches!(
        svc.heartbeat_verification_job(&bob, "vj_1", "w-own", 1, None, now + 5.0)
            .await,
        Err(DomainError::Forbidden(_))
    ));
    assert!(matches!(
        svc.heartbeat_module_build_job(&bob, "mb_1", "w-own", 1, None, now + 5.0)
            .await,
        Err(DomainError::Forbidden(_))
    ));

    // Certificate claim infers baseline_id from heavy admission grant when omitted.
    svc.record_heartbeat(
        &bob,
        &heartbeat_req("w-bob-cert", "2.14.0", r#"{"protocol_version":2}"#),
        now,
    )
    .await
    .unwrap();
    fx.insert_admission(
        "tok_heavy_infer",
        "bob",
        "w-bob-cert",
        "heavy",
        "base-infer",
        now + 600.0,
    )
    .await;
    sqlx::query(
        "INSERT INTO verification_jobs(job_id, kind, backend, memory_tier, source, created_at)
         VALUES
             ('vj_m1', 'L1', 'lean', '8g', '', $1),
             ('vj_m2', 'L1', 'lean', '8g', '', $1)",
    )
    .bind(now)
    .execute(fx.pool.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO proofmesh_metrics(name, labels, value)
         VALUES ('proofmesh_shared_sampling_total', '{}', 1.0)",
    )
    .execute(fx.pool.pool())
    .await
    .unwrap();
    fx.insert_certificate_task("task-infer", 1, "base-infer", "[]", now - 1.0)
        .await;

    let claimed = svc
        .claim_certificate_job(
            &bob,
            &ClaimCertificateInput {
                worker_id: "w-bob-cert".into(),
                instance_id: None,
                baseline_id: String::new(),
                admission_token_hash: Some("tok_heavy_infer".into()),
                ..Default::default()
            },
            now,
        )
        .await
        .unwrap()
        .expect("baseline inferred from heavy admission");
    assert_eq!(claimed.task_id, "task-infer");

    let text = svc
        .render_prometheus_metrics(
            Some(&HostRuntimeMetrics {
                db_pool_connections: 4,
                db_pool_idle_connections: 3,
                reclaim_leader_runs_total: 2,
                http_requests_total: 11,
                ..Default::default()
            }),
            now,
        )
        .await
        .unwrap();
    assert!(text.contains("proofmesh_verification_jobs{memory_tier=\"8g\",status=\"QUEUED\"} 2\n"));
    assert!(text.contains("proofmesh_verifier_workers{state=\"online\"} 2\n"));
    assert!(text.contains("proofmesh_rust_db_pool_connections{state=\"active\"} 1\n"));
    assert!(text.contains("proofmesh_rust_http_requests_total 11\n"));
    fx.finish().await;
}

#[tokio::test]
async fn claim_verification_job_matches_worker_required_imports() {
    use serde_json::json;
    let Some(fx) = PgFixture::new().await else {
        return;
    };
    let svc = VerifierService::new(fx.repo.clone(), "lean", HealthPolicyConfig::default());
    let caller = trusted_caller("alice");
    let now = 2_000.0;
    let main_build = format!("Main@{}", "ab".repeat(32));
    let other_build = format!("Main@{}", "cd".repeat(32));

    // Worker with standard Mathlib/Batteries only (missing Main).
    svc.record_heartbeat(
        &caller,
        &heartbeat_req(
            "w-basic-mods",
            "2.14.0",
            &json!({
                "protocol_version": 2,
                "kinds": ["L1", "AXIOMS", "L2"],
                "modules": ["Batteries"],
                "module_builds": [],
                "l2_modules": ["Batteries"],
                "l2_module_builds": []
            })
            .to_string(),
        ),
        now,
    )
    .await
    .unwrap();

    // Older/basic worker that omits `modules` entirely.
    svc.record_heartbeat(
        &caller,
        &heartbeat_req("w-no-mods", "2.14.0", r#"{"protocol_version":2}"#),
        now,
    )
    .await
    .unwrap();

    // Worker with Main in L1 modules & exact module_build, but NOT in L2 modules.
    svc.record_heartbeat(
        &caller,
        &heartbeat_req(
            "w-with-main",
            "2.14.0",
            &json!({
                "protocol_version": 2,
                "kinds": ["L1", "AXIOMS", "L2"],
                "modules": ["Main", "Statements"],
                "module_builds": [main_build],
                "l2_modules": ["Batteries"],
                "l2_module_builds": []
            })
            .to_string(),
        ),
        now,
    )
    .await
    .unwrap();

    // Heavy L2 worker with Main in l2_modules & l2_module_builds.
    svc.record_heartbeat(
        &caller,
        &heartbeat_req(
            "w-with-l2-main",
            "2.14.0",
            &json!({
                "protocol_version": 2,
                "kinds": ["L1", "AXIOMS", "L2"],
                "modules": ["Main"],
                "module_builds": [],
                "l2_modules": ["Main"],
                "l2_module_builds": [main_build]
            })
            .to_string(),
        ),
        now,
    )
    .await
    .unwrap();

    for (job_id, kind, priority, required_imports, created_at) in [
        ("job-main-high", "L1", 100, json!(["Main"]), now - 10.0),
        ("job-pinned-ok", "L1", 90, json!([main_build]), now - 9.0),
        (
            "job-pinned-mismatch",
            "L1",
            85,
            json!([other_build]),
            now - 8.0,
        ),
        (
            "job-l2-main",
            "L2",
            80,
            json!(["Main", main_build]),
            now - 7.0,
        ),
        ("job-plain-1", "L1", 10, json!([]), now - 6.0),
        ("job-plain-2", "L1", 5, json!([]), now - 5.0),
    ] {
        sqlx::query(
            "INSERT INTO verification_jobs(
                 job_id, kind, backend, source, priority, required_imports, created_at
             ) VALUES ($1, $2, 'lean', '', $3, $4, $5)",
        )
        .bind(job_id)
        .bind(kind)
        .bind(priority)
        .bind(required_imports.to_string())
        .bind(created_at)
        .execute(fx.pool.pool())
        .await
        .unwrap();
    }

    let claim = |worker_id: &str, kinds: Vec<&str>| ClaimJobInput {
        worker_id: worker_id.into(),
        backend: "lean".into(),
        kinds: kinds.into_iter().map(str::to_owned).collect(),
        ..Default::default()
    };

    // Worker without Main skips higher-priority Main/pinned jobs and claims plain job.
    let c1 = svc
        .claim_verification_job(&caller, &claim("w-basic-mods", vec!["L1"]), now)
        .await
        .unwrap()
        .expect("worker without Main must still claim required_imports=[]");
    assert_eq!(c1.job_id, "job-plain-1");
    assert!(svc
        .claim_verification_job(&caller, &claim("w-basic-mods", vec!["L1"]), now)
        .await
        .unwrap()
        .is_some_and(|j| j.job_id == "job-plain-2"));

    // Worker missing `modules` entirely cannot claim any remaining non-empty required_imports job.
    assert!(svc
        .claim_verification_job(&caller, &claim("w-no-mods", vec!["L1"]), now)
        .await
        .unwrap()
        .is_none());

    // Worker with Main + matching module_builds claims both L1 jobs, skips mismatched digest & L2.
    let c2 = svc
        .claim_verification_job(&caller, &claim("w-with-main", vec!["L1"]), now)
        .await
        .unwrap()
        .expect("worker with Main must claim required_imports=[Main]");
    assert_eq!(c2.job_id, "job-main-high");
    let c3 = svc
        .claim_verification_job(&caller, &claim("w-with-main", vec!["L1"]), now)
        .await
        .unwrap()
        .expect("worker with matching module_builds must claim pinned @sha256 import");
    assert_eq!(c3.job_id, "job-pinned-ok");
    // Re-seed concurrency slot via L2 claim on a fresh worker lacking l2_modules=[Main].
    svc.record_heartbeat(
        &caller,
        &heartbeat_req(
            "w-l1-only-main",
            "2.14.0",
            &json!({
                "protocol_version": 2,
                "kinds": ["L1", "AXIOMS", "L2"],
                "modules": ["Main"],
                "module_builds": [main_build],
                "l2_modules": ["Batteries"],
                "l2_module_builds": []
            })
            .to_string(),
        ),
        now,
    )
    .await
    .unwrap();
    assert!(svc
        .claim_verification_job(&caller, &claim("w-l1-only-main", vec!["L2"]), now)
        .await
        .unwrap()
        .is_none());
    // Mismatched @sha256 remains unclaimable even for w-l1-only-main.
    assert!(svc
        .claim_verification_job(&caller, &claim("w-l1-only-main", vec!["L1"]), now)
        .await
        .unwrap()
        .is_none());

    // L2 worker with Main in l2_modules & l2_module_builds claims the L2 job.
    let c4 = svc
        .claim_verification_job(&caller, &claim("w-with-l2-main", vec!["L2"]), now)
        .await
        .unwrap()
        .expect("worker with l2_modules + l2_module_builds must claim L2 job");
    assert_eq!(c4.job_id, "job-l2-main");
    fx.finish().await;
}

#[tokio::test]
async fn claim_certificate_job_matches_worker_required_imports() {
    use serde_json::json;
    let Some(fx) = PgFixture::new().await else {
        return;
    };
    let svc = VerifierService::new(fx.repo.clone(), "lean", HealthPolicyConfig::default());
    let caller = trusted_caller("bob");
    let now = 2_100.0;
    let pinned = format!("Aux.Static@{}", "12".repeat(32));

    for (wid, caps) in [
        ("w-cert-empty", json!({"protocol_version": 2})),
        (
            "w-cert-separate-empty",
            json!({
                "protocol_version": 2,
                "modules": ["Aux.Static"],
                "module_builds": [pinned],
                "certificate_modules": [],
                "certificate_module_builds": []
            }),
        ),
        (
            "w-cert-ok",
            json!({
                "protocol_version": 2,
                "certificate_modules": ["Aux.Static"],
                "certificate_module_builds": [pinned]
            }),
        ),
    ] {
        svc.record_heartbeat(
            &caller,
            &heartbeat_req(wid, "2.14.0", &caps.to_string()),
            now,
        )
        .await
        .unwrap();
    }
    for wid in ["w-cert-empty", "w-cert-separate-empty", "w-cert-ok"] {
        fx.insert_admission(
            &format!("tok-{wid}"),
            "bob",
            wid,
            "heavy",
            "base-cert",
            now + 600.0,
        )
        .await;
    }
    fx.insert_certificate_task(
        "task-cert-req",
        1,
        "base-cert",
        &json!(["Aux.Static", pinned]).to_string(),
        now - 1.0,
    )
    .await;

    let claim_for = |wid: &str| ClaimCertificateInput {
        worker_id: wid.into(),
        instance_id: None,
        baseline_id: "base-cert".into(),
        admission_token_hash: Some(format!("tok-{wid}")),
        ..Default::default()
    };

    assert!(svc
        .claim_certificate_job(&caller, &claim_for("w-cert-empty"), now)
        .await
        .unwrap()
        .is_none());
    assert!(svc
        .claim_certificate_job(&caller, &claim_for("w-cert-separate-empty"), now)
        .await
        .unwrap()
        .is_none());
    let claimed = svc
        .claim_certificate_job(&caller, &claim_for("w-cert-ok"), now)
        .await
        .unwrap()
        .expect("worker advertising certificate_modules + builds must claim cert job");
    assert_eq!(claimed.task_id, "task-cert-req");
    fx.finish().await;
}

#[tokio::test]
async fn heartbeat_preserves_server_active_jobs_and_caps_worker_concurrency() {
    let Some(fx) = PgFixture::new().await else {
        return;
    };
    let repo = &fx.repo;
    let svc = VerifierService::new(repo.clone(), "lean", HealthPolicyConfig::default());
    let now = 8_000.0;
    let caller = trusted_caller("alice");

    // An oversized heartbeat is normalized to the cap so legacy workers can
    // reach repository-side reconciliation instead of being rejected forever.
    let mut oversized = heartbeat_req("w-too-wide", "2.14.0", r#"{"protocol_version":2}"#);
    oversized.max_concurrency = 4_096;
    oversized.active_jobs = 4_096;
    svc.record_heartbeat(&caller, &oversized, now)
        .await
        .unwrap();
    let normalized = repo.get_worker("w-too-wide", now).await.unwrap().unwrap();
    assert_eq!(normalized.max_concurrency, 1_024);
    assert_eq!(normalized.active_jobs, 0);

    // A legacy row already stored above the cap is repairable by its next
    // heartbeat even when the worker still reports the old configuration.
    let mut legacy = heartbeat_req("w-legacy-wide", "2.14.0", r#"{"protocol_version":2}"#);
    legacy.max_concurrency = 2;
    svc.record_heartbeat(&caller, &legacy, now).await.unwrap();
    sqlx::query(
        "UPDATE verifier_workers SET max_concurrency = 4096, active_jobs = 4096
         WHERE worker_id = 'w-legacy-wide'",
    )
    .execute(fx.pool.pool())
    .await
    .unwrap();
    let mut legacy_retry = heartbeat_req("w-legacy-wide", "2.14.0", r#"{"protocol_version":2}"#);
    legacy_retry.max_concurrency = 4_096;
    legacy_retry.active_jobs = 4_096;
    svc.record_heartbeat(&caller, &legacy_retry, now + 0.5)
        .await
        .unwrap();
    let repaired = repo
        .get_worker("w-legacy-wide", now + 0.5)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(repaired.max_concurrency, 1_024);
    assert_eq!(repaired.active_jobs, 0);

    let mut invalid = heartbeat_req("w-invalid", "2.14.0", r#"{"protocol_version":2}"#);
    invalid.max_concurrency = 0;
    assert!(matches!(
        svc.record_heartbeat(&caller, &invalid, now).await,
        Err(DomainError::BadRequest(_))
    ));

    let mut inverted = heartbeat_req("w-inverted", "2.14.0", r#"{"protocol_version":2}"#);
    inverted.max_concurrency = 2;
    inverted.active_jobs = 5;
    assert!(matches!(
        svc.record_heartbeat(&caller, &inverted, now).await,
        Err(DomainError::BadRequest(_))
    ));

    let mut over_inv = heartbeat_req("w-over-inv", "2.14.0", r#"{"protocol_version":2}"#);
    over_inv.max_concurrency = 4_096;
    over_inv.active_jobs = 5_000;
    assert!(matches!(
        svc.record_heartbeat(&caller, &over_inv, now).await,
        Err(DomainError::BadRequest(_))
    ));

    let mut max_wide = heartbeat_req("w-max-wide", "2.14.0", r#"{"protocol_version":2}"#);
    max_wide.max_concurrency = 1_024;
    svc.record_heartbeat(&caller, &max_wide, now).await.unwrap();

    let mut slots = heartbeat_req("w-slots", "2.14.0", r#"{"protocol_version":2}"#);
    slots.max_concurrency = 2;
    svc.record_heartbeat(&caller, &slots, now).await.unwrap();
    for index in 0..3 {
        sqlx::query(
            "INSERT INTO verification_jobs(job_id, kind, backend, source, priority, created_at)
             VALUES ($1, 'L1', 'lean', '', $2, $3)",
        )
        .bind(format!("cap-{index}"))
        .bind(10 - index)
        .bind(now)
        .execute(fx.pool.pool())
        .await
        .unwrap();
    }
    let claim = ClaimJobInput {
        worker_id: "w-slots".into(),
        backend: "lean".into(),
        ..Default::default()
    };
    assert!(svc
        .claim_verification_job(&caller, &claim, now)
        .await
        .unwrap()
        .is_some());
    assert!(svc
        .claim_verification_job(&caller, &claim, now)
        .await
        .unwrap()
        .is_some());

    // A delayed heartbeat reporting zero busy slots cannot reset the server's
    // authoritative count or open extra capacity.
    let mut idle = heartbeat_req("w-slots", "2.14.0", r#"{"protocol_version":2}"#);
    idle.max_concurrency = 2;
    idle.active_jobs = 0;
    svc.record_heartbeat(&caller, &idle, now + 1.0)
        .await
        .unwrap();
    let record = repo
        .get_worker("w-slots", now + 1.0)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(record.active_jobs, 2);
    assert!(svc
        .claim_verification_job(&caller, &claim, now + 1.0)
        .await
        .unwrap()
        .is_none());
    fx.finish().await;
}

#[tokio::test]
async fn admission_scope_filters_claims_and_revalidates_leases() {
    let Some(fx) = PgFixture::new().await else {
        return;
    };
    let svc = VerifierService::new(fx.repo.clone(), "lean", HealthPolicyConfig::default());
    let now = 7_000.0;
    let caller = draft_caller(Some("alice"));
    svc.record_heartbeat(
        &caller,
        &heartbeat_req("w-scope", "2.14.0", r#"{"protocol_version":2}"#),
        now,
    )
    .await
    .unwrap();
    for (token, tier, baseline) in [
        ("tok_basic_a", "basic", "base-a"),
        ("tok_basic_b", "basic", "base-b"),
        ("tok_heavy_a", "heavy", "base-a"),
    ] {
        fx.insert_admission(token, "alice", "w-scope", tier, baseline, now + 600.0)
            .await;
    }
    sqlx::query(
        "INSERT INTO verification_jobs(
             job_id, kind, backend, source, trust_tier, baseline_id,
             required_profile, priority, created_at
         ) VALUES
             ('job-other-base', 'L1', 'lean', '', 'DRAFT', 'base-b', 'basic', 30, $1),
             ('job-heavy', 'L1', 'lean', '', 'DRAFT', 'base-a', 'heavy', 25, $2),
             ('job-a', 'L1', 'lean', '', 'DRAFT', 'base-a', 'basic', 10, $3)",
    )
    .bind(now - 10.0)
    .bind(now - 9.0)
    .bind(now - 5.0)
    .execute(fx.pool.pool())
    .await
    .unwrap();
    let claim = |token: &str| ClaimJobInput {
        worker_id: "w-scope".into(),
        backend: "lean".into(),
        admission_token_hash: Some(token.into()),
        ..Default::default()
    };

    // A basic admission only claims jobs on its own baseline and basic tier.
    let basic = svc
        .claim_verification_job(&caller, &claim("tok_basic_a"), now)
        .await
        .unwrap()
        .expect("basic admission claims the matching basic baseline job");
    assert_eq!(basic.job_id, "job-a");
    assert!(svc
        .claim_verification_job(&caller, &claim("tok_basic_a"), now)
        .await
        .unwrap()
        .is_none());

    // A heavy admission may claim the heavy-tier job on the same baseline.
    let heavy = svc
        .claim_verification_job(&caller, &claim("tok_heavy_a"), now)
        .await
        .unwrap()
        .expect("heavy admission claims the matching heavy job");
    assert_eq!(heavy.job_id, "job-heavy");

    let report = VerifyResultReport {
        ok: true,
        guard_ok: true,
        backend: "lean".into(),
        compiler_checked: true,
        ..Default::default()
    };
    let complete = |job_id: &str, lease_epoch: i32| CompleteJobInput {
        job_id: job_id.into(),
        worker_id: "w-scope".into(),
        lease_epoch,
        report: report.clone(),
    };

    assert!(svc
        .heartbeat_verification_job(
            &caller,
            &basic.job_id,
            "w-scope",
            basic.lease_epoch,
            None,
            now + 1.0
        )
        .await
        .is_ok());

    // Expired admission blocks both renewing and completing the lease.
    sqlx::query("UPDATE verifier_admissions SET expires_at = $1 WHERE token_hash = 'tok_basic_a'")
        .bind(now)
        .execute(fx.pool.pool())
        .await
        .unwrap();
    assert!(matches!(
        svc.heartbeat_verification_job(
            &caller,
            &basic.job_id,
            "w-scope",
            basic.lease_epoch,
            None,
            now + 2.0
        )
        .await,
        Err(DomainError::Forbidden(_))
    ));
    assert!(matches!(
        svc.complete_verification_job(
            &caller,
            &complete(&basic.job_id, basic.lease_epoch),
            now + 2.0
        )
        .await,
        Err(DomainError::Forbidden(_))
    ));

    // A changed admission baseline no longer matches the claimed job.
    sqlx::query(
        "UPDATE verifier_admissions SET expires_at = $1, baseline_id = 'base-b'
         WHERE token_hash = 'tok_basic_a'",
    )
    .bind(now + 600.0)
    .execute(fx.pool.pool())
    .await
    .unwrap();
    assert!(matches!(
        svc.heartbeat_verification_job(
            &caller,
            &basic.job_id,
            "w-scope",
            basic.lease_epoch,
            None,
            now + 3.0
        )
        .await,
        Err(DomainError::Forbidden(_))
    ));
    assert!(matches!(
        svc.complete_verification_job(
            &caller,
            &complete(&basic.job_id, basic.lease_epoch),
            now + 3.0
        )
        .await,
        Err(DomainError::Forbidden(_))
    ));
    sqlx::query(
        "UPDATE verifier_admissions SET baseline_id = 'base-a' WHERE token_hash = 'tok_basic_a'",
    )
    .execute(fx.pool.pool())
    .await
    .unwrap();

    // Downgrading a heavy job's admission to basic blocks heartbeat/complete.
    sqlx::query("UPDATE verifier_admissions SET tier = 'basic' WHERE token_hash = 'tok_heavy_a'")
        .execute(fx.pool.pool())
        .await
        .unwrap();
    assert!(matches!(
        svc.heartbeat_verification_job(
            &caller,
            &heavy.job_id,
            "w-scope",
            heavy.lease_epoch,
            None,
            now + 4.0
        )
        .await,
        Err(DomainError::Forbidden(_))
    ));
    assert!(matches!(
        svc.complete_verification_job(
            &caller,
            &complete(&heavy.job_id, heavy.lease_epoch),
            now + 4.0
        )
        .await,
        Err(DomainError::Forbidden(_))
    ));
    sqlx::query("UPDATE verifier_admissions SET tier = 'heavy' WHERE token_hash = 'tok_heavy_a'")
        .execute(fx.pool.pool())
        .await
        .unwrap();

    svc.complete_verification_job(
        &caller,
        &complete(&basic.job_id, basic.lease_epoch),
        now + 5.0,
    )
    .await
    .unwrap();
    fx.finish().await;
}

#[tokio::test]
async fn authoritative_lease_rechecks_worker_and_caller_trust() {
    let Some(fx) = PgFixture::new().await else {
        return;
    };
    let svc = VerifierService::new(fx.repo.clone(), "lean", HealthPolicyConfig::default());
    let now = 7_500.0;
    let alice = trusted_caller("alice");
    svc.record_heartbeat(
        &alice,
        &heartbeat_req("w-auth", "2.14.0", r#"{"protocol_version":2}"#),
        now,
    )
    .await
    .unwrap();
    fx.insert_admission(
        "tok_auth",
        "alice",
        "w-auth",
        "heavy",
        "base-auth",
        now + 600.0,
    )
    .await;
    sqlx::query(
        "INSERT INTO verification_jobs(
             job_id, kind, backend, source, trust_tier, baseline_id, priority, created_at
         ) VALUES ('auth-job', 'L1', 'lean', '', 'AUTHORITATIVE', 'base-auth', 10, $1)",
    )
    .bind(now - 5.0)
    .execute(fx.pool.pool())
    .await
    .unwrap();
    let claimed = svc
        .claim_verification_job(
            &alice,
            &ClaimJobInput {
                worker_id: "w-auth".into(),
                backend: "lean".into(),
                admission_token_hash: Some("tok_auth".into()),
                ..Default::default()
            },
            now,
        )
        .await
        .unwrap()
        .expect("trusted admission claims authoritative job");
    assert_eq!(claimed.job_id, "auth-job");
    assert!(svc
        .heartbeat_verification_job(
            &alice,
            &claimed.job_id,
            "w-auth",
            claimed.lease_epoch,
            None,
            now + 1.0
        )
        .await
        .is_ok());

    let report = VerifyResultReport {
        ok: true,
        guard_ok: true,
        backend: "lean".into(),
        compiler_checked: true,
        ..Default::default()
    };
    let complete = CompleteJobInput {
        job_id: claimed.job_id.clone(),
        worker_id: "w-auth".into(),
        lease_epoch: claimed.lease_epoch,
        report,
    };

    // Demoting the caller's verifier trust rejects in-flight authoritative leases.
    let demoted = draft_caller(Some("alice"));
    assert!(matches!(
        svc.heartbeat_verification_job(
            &demoted,
            &claimed.job_id,
            "w-auth",
            claimed.lease_epoch,
            None,
            now + 2.0
        )
        .await,
        Err(DomainError::Forbidden(_))
    ));
    assert!(matches!(
        svc.complete_verification_job(&demoted, &complete, now + 2.0)
            .await,
        Err(DomainError::Forbidden(_))
    ));

    // Revoking the worker trust column also blocks the still-trusted caller.
    sqlx::query("UPDATE verifier_workers SET trusted = 0 WHERE worker_id = 'w-auth'")
        .execute(fx.pool.pool())
        .await
        .unwrap();
    assert!(matches!(
        svc.heartbeat_verification_job(
            &alice,
            &claimed.job_id,
            "w-auth",
            claimed.lease_epoch,
            None,
            now + 3.0
        )
        .await,
        Err(DomainError::Forbidden(_))
    ));
    assert!(matches!(
        svc.complete_verification_job(&alice, &complete, now + 3.0)
            .await,
        Err(DomainError::Forbidden(_))
    ));
    sqlx::query("UPDATE verifier_workers SET trusted = 1 WHERE worker_id = 'w-auth'")
        .execute(fx.pool.pool())
        .await
        .unwrap();
    svc.complete_verification_job(&alice, &complete, now + 4.0)
        .await
        .unwrap();
    fx.finish().await;
}

#[tokio::test]
async fn claim_replay_revalidates_current_admission_and_trust_scope() {
    let Some(fx) = PgFixture::new().await else {
        return;
    };
    let svc = VerifierService::new(fx.repo.clone(), "lean", HealthPolicyConfig::default());
    let now = 8_500.0;
    let alice = trusted_caller("alice");
    svc.record_heartbeat(
        &alice,
        &heartbeat_req("w-replay-scope", "2.14.0", r#"{"protocol_version":2}"#),
        now,
    )
    .await
    .unwrap();
    for (token, tier, baseline) in [
        ("tok_scope", "heavy", "base-a"),
        ("tok_other", "basic", "base-b"),
    ] {
        fx.insert_admission(
            token,
            "alice",
            "w-replay-scope",
            tier,
            baseline,
            now + 600.0,
        )
        .await;
    }
    sqlx::query(
        "INSERT INTO verification_jobs(
             job_id, kind, backend, source, trust_tier, baseline_id,
             required_profile, priority, created_at
         ) VALUES
             ('job-replay-heavy', 'L1', 'lean', '', 'DRAFT', 'base-a', 'heavy', 20, $1),
             ('job-replay-auth', 'L1', 'lean', '', 'AUTHORITATIVE', 'base-a', 'basic', 10, $2)",
    )
    .bind(now - 10.0)
    .bind(now - 9.0)
    .execute(fx.pool.pool())
    .await
    .unwrap();
    let claim = |claim_id: &str, token: &str| ClaimJobInput {
        worker_id: "w-replay-scope".into(),
        backend: "lean".into(),
        admission_token_hash: Some(token.into()),
        claim_id: Some(claim_id.into()),
        ..Default::default()
    };
    let first = svc
        .claim_verification_job(&alice, &claim("claim-scope", "tok_scope"), now)
        .await
        .unwrap()
        .expect("heavy admission claims the heavy lease");
    assert_eq!(first.job_id, "job-replay-heavy");

    // On real PostgreSQL, transactional claim replay enforces scope via Conflict.
    // The same token downgraded to basic/base-b must not replay the old heavy/base-a lease.
    sqlx::query(
        "UPDATE verifier_admissions SET tier = 'basic', baseline_id = 'base-b'
         WHERE token_hash = 'tok_scope'",
    )
    .execute(fx.pool.pool())
    .await
    .unwrap();
    assert!(matches!(
        svc.claim_verification_job(&alice, &claim("claim-scope", "tok_scope"), now + 1.0)
            .await,
        Err(DomainError::Conflict(_))
    ));
    sqlx::query(
        "UPDATE verifier_admissions SET tier = 'heavy', baseline_id = 'base-a'
         WHERE token_hash = 'tok_scope'",
    )
    .execute(fx.pool.pool())
    .await
    .unwrap();
    let replayed = svc
        .claim_verification_job(&alice, &claim("claim-scope", "tok_scope"), now + 2.0)
        .await
        .unwrap()
        .expect("restored grant replays the original lease");
    assert_eq!(replayed.job_id, first.job_id);

    // A different admission token cannot replay an old lease recorded under
    // another grant.
    assert!(matches!(
        svc.claim_verification_job(&alice, &claim("claim-scope", "tok_other"), now + 3.0)
            .await,
        Err(DomainError::Conflict(_))
    ));

    let auth = svc
        .claim_verification_job(&alice, &claim("claim-auth", "tok_scope"), now + 4.0)
        .await
        .unwrap()
        .expect("trusted heavy admission claims the authoritative lease");
    assert_eq!(auth.job_id, "job-replay-auth");
    sqlx::query("UPDATE verifier_workers SET trusted = 0 WHERE worker_id = 'w-replay-scope'")
        .execute(fx.pool.pool())
        .await
        .unwrap();
    assert!(matches!(
        svc.claim_verification_job(&alice, &claim("claim-auth", "tok_scope"), now + 5.0)
            .await,
        Err(DomainError::Conflict(_))
    ));
    fx.finish().await;
}
