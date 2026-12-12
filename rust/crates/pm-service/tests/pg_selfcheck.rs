//! Regression for the shipped Worker heartbeat contract against canonical PG schema.

use pm_data::{PgPoolConfig, PgPoolHandle, PgRepositories, VerifierWorkerRepository};
use pm_domain::{
    ClaimJobInput, DomainError, HealthPolicyConfig, WorkerCaller, WorkerHeartbeatInput,
};
use pm_service::VerifierService;
use serde_json::{json, Value};
struct Cleanup {
    admin: PgPoolHandle,
    schema: String,
}
impl Cleanup {
    async fn finish(self) {
        sqlx::query(&format!("DROP SCHEMA {} CASCADE", self.schema))
            .execute(self.admin.pool())
            .await
            .unwrap();
        self.admin.close().await;
    }
}

async fn fixture(name: &str, seed: &str) -> Option<(PgRepositories, Cleanup)> {
    let Ok(dsn) = std::env::var("PROOFMESH_DATABASE_URL") else {
        assert_ne!(
            std::env::var("PROOFMESH_REQUIRE_PG_TEST").as_deref(),
            Ok("1"),
            "PROOFMESH_REQUIRE_PG_TEST=1 requires PROOFMESH_DATABASE_URL"
        );
        return None;
    };
    let mut nonce = [0u8; 8];
    getrandom::getrandom(&mut nonce).unwrap();
    let schema = format!("pm_selfcheck_{name}_{}", hex::encode(nonce));
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
        .await
        .unwrap();
    sqlx::query(&format!("CREATE SCHEMA {schema}"))
        .execute(admin.pool())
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
    sqlx::query(seed).execute(pool.pool()).await.unwrap();
    Some((PgRepositories::new(pool), Cleanup { admin, schema }))
}

#[tokio::test]
async fn postgres_worker_selfcheck_accepts_only_the_current_probe_and_unlocks_its_path() {
    let Some((repo, cleanup)) = fixture("current", "INSERT INTO verification_jobs(job_id, kind, backend, source, created_at, requires_mathlib, priority)
         VALUES ('l1-mathlib', 'L1', 'lean', '', 1, 1, 20), ('l2', 'L2', 'lean', '', 1, 0, 10), ('l1', 'L1', 'lean', '', 1, 0, 0)").await else {
        return;
    };
    let svc = VerifierService::new(repo.clone(), "lean", HealthPolicyConfig::default());
    let caller = WorkerCaller {
        member_id: Some("alice".into()),
        trusted_verifier: true,
        roles: vec!["trusted_verifier".into()],
    };
    let now = 1_700_000_000.0;
    let instance = "a".repeat(32);
    let replacement = "b".repeat(32);
    let environment = format!("sha256:{}", "c".repeat(64));
    let toolchain = "leanprover/lean4:v4.36.0";
    let request = |id: &str, result: Value, start: bool| {
        let sampled = if id == replacement { now - 60. } else { now };
        WorkerHeartbeatInput {
            worker_id: "selfcheck-worker".into(),
            backend: "lean".into(),
            worker_version: "2.14.0".into(),
            max_concurrency: 2,
            memory_tier: "8g".into(),
            capabilities_json: json!({
                "protocol_version": 2, "kinds": ["L1", "L2"], "selfcheck_instance": id,
                "hardware": {"collected_at": sampled,
                    "cpu":{"model":"fixture","arch":"x86_64","logical_cores":2},"memory":{"total_bytes":1024},
                    "disk":{"total_bytes":1024,"free_bytes":512},"system":{"kernel":"6.8","os":"Linux"}},
                "selfcheck_start": start, "selfcheck": {"interval_seconds": 1800, "result": result},
                "local_environment_id": environment, "toolchain": toolchain,
                "selfcheck_l2_toolchain": toolchain, "mathlib_available": true,
            })
            .to_string(),
            ..Default::default()
        }
    };
    let claim = ClaimJobInput {
        worker_id: "selfcheck-worker".into(),
        backend: "lean".into(),
        instance_id: Some(instance.clone()),
        ..Default::default()
    };
    let first = svc
        .record_heartbeat(&caller, &request(&instance, Value::Null, false), now)
        .await
        .unwrap();
    assert_eq!(first.health_status, "SELFCHECK_PENDING");
    let nonce = &first.selfcheck["selfcheck_challenge"]["id"];
    assert_eq!(first.selfcheck["selfcheck_generation"], 1);
    assert_eq!(
        first.selfcheck["selfcheck_challenge"]["expires_at"],
        now + 180.0
    );
    assert_eq!(
        first.selfcheck["selfcheck_challenge"]["environments"]["L1_MATHLIB"]["imports"],
        json!(["Lean", "Mathlib"])
    );
    assert!(svc
        .claim_verification_job(&caller, &claim, now)
        .await
        .unwrap()
        .is_none());

    let measurement = json!({"ok": true, "execution_class": null, "duration_ms": 1,
        "local_environment_id": environment, "lean_version": "4.36.0", "reported_toolchain": toolchain});
    let failed = json!({"ok": false, "execution_class": "ENV_FAULT", "duration_ms": 1,
        "local_environment_id": environment, "lean_version": null, "reported_toolchain": toolchain});
    let result = |id: &Value, l1: &Value| {
        json!({
            "id": id, "checks": {"L1": l1, "L1_MATHLIB": failed, "L2": failed}
        })
    };
    let invalid = svc
        .record_heartbeat(
            &caller,
            &request(
                &instance,
                json!({"id": nonce, "checks": {"L1": {"ok": true}}}),
                false,
            ),
            now + 1.0,
        )
        .await;
    assert!(matches!(invalid, Err(DomainError::BadRequest(_))));

    let mut wrong_environment = measurement.clone();
    wrong_environment["local_environment_id"] = json!(format!("sha256:{}", "d".repeat(64)));
    let mut wrong_toolchain = measurement.clone();
    wrong_toolchain["lean_version"] = json!("4.35.0");
    for wrong in [&wrong_environment, &wrong_toolchain] {
        let rejected = svc
            .record_heartbeat(
                &caller,
                &request(&instance, result(nonce, wrong), false),
                now + 2.0,
            )
            .await
            .unwrap();
        assert!(rejected.selfcheck.get("selfcheck_accepted").is_none());
        assert_eq!(rejected.health_status, "SELFCHECK_PENDING");
    }

    let expired_at = now + 180.0;
    let renewed = svc
        .record_heartbeat(
            &caller,
            &request(&instance, result(nonce, &measurement), true),
            expired_at,
        )
        .await
        .unwrap();
    let current_nonce = &renewed.selfcheck["selfcheck_challenge"]["id"];
    assert_ne!(current_nonce, nonce);
    assert_eq!(renewed.selfcheck["selfcheck_challenge"]["running"], true);
    assert!(renewed.selfcheck.get("selfcheck_accepted").is_none());

    let mut foreign = caller.clone();
    foreign.member_id = Some("bob".into());
    let answer = request(&instance, result(current_nonce, &measurement), false);
    assert!(matches!(
        svc.record_heartbeat(&foreign, &answer, expired_at + 1.0)
            .await,
        Err(DomainError::Conflict(_))
    ));
    let confirmed_at = expired_at + 2.0;
    let confirmed = svc
        .record_heartbeat(&caller, &answer, confirmed_at)
        .await
        .unwrap();
    assert_eq!(confirmed.selfcheck["selfcheck_accepted"], *current_nonce);
    assert_eq!(confirmed.selfcheck["selfcheck_confirmed"], *current_nonce);
    assert_eq!(confirmed.health_status, "HEALTHY");
    let replayed = svc
        .record_heartbeat(&caller, &answer, confirmed_at + 1.0)
        .await
        .unwrap();
    assert!(replayed.selfcheck.get("selfcheck_accepted").is_none());
    assert_eq!(replayed.selfcheck["selfcheck_confirmed"], *current_nonce);
    let stored = repo
        .get_worker("selfcheck-worker", confirmed_at + 1.0)
        .await
        .unwrap()
        .unwrap();
    let state: Value =
        serde_json::from_str(stored.selfcheck_state_json.as_deref().unwrap()).unwrap();
    assert_eq!(state["L1"]["ok"], true);
    assert_eq!(state["L1"]["due_at"], confirmed_at + 3000.0);

    let unknown_claim = ClaimJobInput {
        instance_id: Some(replacement.clone()),
        ..claim.clone()
    };
    assert!(svc
        .claim_verification_job(&caller, &unknown_claim, confirmed_at + 1.0)
        .await
        .unwrap()
        .is_none());
    let job = svc
        .claim_verification_job(&caller, &claim, confirmed_at + 1.0)
        .await
        .unwrap()
        .expect("healthy L1 worker can claim");
    assert_eq!(job.job_id, "l1");
    assert_eq!(job.attempts, 1);
    assert!(svc
        .claim_verification_job(&caller, &claim, confirmed_at + 1.0)
        .await
        .unwrap()
        .is_none());

    let next_nonce = &confirmed.selfcheck["selfcheck_challenge"]["id"];
    let replaced = svc
        .record_heartbeat(
            &caller,
            &request(&replacement, result(next_nonce, &measurement), false),
            confirmed_at + 2.0,
        )
        .await
        .unwrap();
    assert_eq!(replaced.selfcheck["selfcheck_generation"], 2);
    assert_eq!(replaced.health_status, "SELFCHECK_PENDING");
    assert!(replaced.selfcheck.get("selfcheck_accepted").is_none());
    assert!(matches!(
        svc.claim_verification_job(&caller, &claim, confirmed_at + 2.0)
            .await,
        Err(DomainError::SelfcheckRetired)
    ));
    let retired = svc
        .record_heartbeat(&caller, &answer, confirmed_at + 3.0)
        .await
        .unwrap();
    assert_eq!(retired.selfcheck["selfcheck_retired"], true);
    assert_eq!(retired.selfcheck["selfcheck_generation"], 2);
    let stored = repo
        .get_worker("selfcheck-worker", confirmed_at + 3.)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.hardware_at, Some(now - 60.));
    cleanup.finish().await;
}

#[tokio::test]
async fn postgres_legacy_worker_dispatches_until_replacement_passes_required_probes() {
    let Some((repo, cleanup)) = fixture(
        "handoff",
        "INSERT INTO verification_jobs(job_id, kind, backend, source, created_at)
         VALUES ('old-claim', 'L1', 'lean', '', 1), ('new-claim', 'L1', 'lean', '', 2)",
    )
    .await
    else {
        return;
    };
    let svc = VerifierService::new(repo.clone(), "lean", HealthPolicyConfig::default());
    let caller = WorkerCaller {
        member_id: Some("alice".into()),
        trusted_verifier: true,
        roles: vec!["trusted_verifier".into()],
    };
    let now = 1_700_000_000.0;
    let worker_id = "upgrade-worker";
    let toolchain = "leanprover/lean4:v4.36.0";
    let incumbent = WorkerHeartbeatInput {
        worker_id: worker_id.into(),
        backend: "lean".into(),
        worker_version: "2.13.0".into(),
        max_concurrency: 2,
        memory_tier: "8g".into(),
        capabilities_json:
            json!({"protocol_version": 2, "kinds": ["L1"], "mathlib_available": true}).to_string(),
        ..Default::default()
    };
    svc.record_heartbeat(&caller, &incumbent, now)
        .await
        .unwrap();

    let instance = "b".repeat(32);
    let replacement = |result: Value| {
        WorkerHeartbeatInput {
        worker_version: "2.14.0".into(),
        capabilities_json: json!({
            "protocol_version": 2, "kinds": ["L1", "L2"], "mathlib_available": true,
            "toolchain": toolchain, "selfcheck_l2_toolchain": toolchain,
            "selfcheck_instance": instance, "selfcheck": {"interval_seconds": 1800, "result": result}
        }).to_string(),
        ..incumbent.clone()
    }
    };
    let pending = svc
        .record_heartbeat(&caller, &replacement(Value::Null), now + 1.0)
        .await
        .unwrap();
    assert!(pending.selfcheck.get("selfcheck_generation").is_none());
    assert!(pending.selfcheck["selfcheck_confirmed"].is_null());
    let nonce = &pending.selfcheck["selfcheck_challenge"]["id"];

    let ok = json!({"ok": true, "execution_class": null, "duration_ms": 1,
        "local_environment_id": null, "lean_version": "4.36.0", "reported_toolchain": toolchain});
    let fail = json!({"ok": false, "execution_class": "ENV_FAULT", "duration_ms": 1,
        "local_environment_id": null, "lean_version": null, "reported_toolchain": toolchain});
    let result = |nonce: &Value, mathlib: &Value| {
        json!({
            "id": nonce, "checks": {"L1": ok, "L1_MATHLIB": mathlib, "L2": fail}
        })
    };
    let failed = svc
        .record_heartbeat(&caller, &replacement(result(nonce, &fail)), now + 2.0)
        .await
        .unwrap();
    let next_nonce = &failed.selfcheck["selfcheck_challenge"]["id"];
    assert_ne!(nonce, next_nonce);
    assert!(failed.selfcheck.get("selfcheck_generation").is_none());
    assert!(failed.selfcheck.get("selfcheck_accepted").is_none());
    let stored = repo
        .get_worker(worker_id, now + 2.0)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.last_heartbeat_at, now);
    assert_eq!(stored.worker_version, incumbent.worker_version);
    assert_eq!(stored.selfcheck_interval, None);

    let old_claim = ClaimJobInput {
        worker_id: worker_id.into(),
        backend: "lean".into(),
        ..Default::default()
    };
    let new_claim = ClaimJobInput {
        instance_id: Some(instance.clone()),
        ..old_claim.clone()
    };
    assert!(svc
        .claim_verification_job(&caller, &new_claim, now + 3.0)
        .await
        .unwrap()
        .is_none());
    let job = svc
        .claim_verification_job(&caller, &old_claim, now + 3.0)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(job.job_id, "old-claim");
    let old_heartbeat = svc
        .record_heartbeat(&caller, &incumbent, now + 4.0)
        .await
        .unwrap();
    assert!(old_heartbeat.selfcheck.get("selfcheck_retired").is_none());

    // The saved challenge survives the incumbent's heartbeat and staleness.
    // L2 is a new capability, so its failed probe only gates L2 dispatch.
    let activated = svc
        .record_heartbeat(&caller, &replacement(result(next_nonce, &ok)), now + 100.0)
        .await
        .unwrap();
    assert_eq!(activated.selfcheck["selfcheck_generation"], 1);
    assert_eq!(activated.selfcheck["selfcheck_accepted"], *next_nonce);
    assert_eq!(activated.selfcheck["selfcheck_confirmed"], *next_nonce);
    assert!(matches!(
        svc.claim_verification_job(&caller, &old_claim, now + 101.0)
            .await,
        Err(DomainError::SelfcheckRetired)
    ));
    let job = svc
        .claim_verification_job(&caller, &new_claim, now + 101.0)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(job.job_id, "new-claim");
    cleanup.finish().await;
}

#[tokio::test]
async fn postgres_personal_claim_selects_only_the_members_draft() {
    let Some((repo, cleanup)) = fixture("personal", "INSERT INTO verification_jobs(job_id, kind, backend, source, created_at, trust_tier, preferred_member_id, priority)
        VALUES ('personal', 'L1', 'lean', '', 1, 'DRAFT', 'alice', 1),
               ('shared', 'L1', 'lean', '', 1, 'DRAFT', 'bob', 2),
               ('official', 'L1', 'lean', '', 1, 'AUTHORITATIVE', 'alice', 3)").await else {
        return;
    };
    let svc = VerifierService::new(repo, "lean", HealthPolicyConfig::default());
    let caller = WorkerCaller {
        member_id: Some("alice".into()),
        roles: vec!["draft_verifier".into()],
        ..Default::default()
    };
    let now = 1_700_000_000.0;
    let instance = "1".repeat(32);
    let environment = format!("sha256:{}", "c".repeat(64));
    let toolchain = "leanprover/lean4:v4.36.0";
    let heartbeat = |result: Value| {
        WorkerHeartbeatInput {
        worker_id: "personal-worker".into(), backend: "lean".into(),
        worker_version: "2.15.0".into(), memory_tier: "8g".into(), max_concurrency: 2,
        capabilities_json: json!({"protocol_version":2, "kinds":["L1"], "only_own":true,
            "selfcheck_instance": instance, "selfcheck": {"interval_seconds": 1800, "result":result},
            "local_environment_id":environment, "toolchain":toolchain, "mathlib_available":true}).to_string(),
        ..Default::default()
    }
    };
    let challenge = svc
        .record_heartbeat(&caller, &heartbeat(Value::Null), now)
        .await
        .unwrap();
    let measurement = json!({"ok":true,"execution_class":null,"duration_ms":1,
        "local_environment_id":environment,"lean_version":"4.36.0","reported_toolchain":toolchain});
    let result = json!({"id":challenge.selfcheck["selfcheck_challenge"]["id"],
                        "checks":{"L1":measurement,"L1_MATHLIB":measurement}});
    let confirmed = svc
        .record_heartbeat(&caller, &heartbeat(result), now + 1.0)
        .await
        .unwrap();
    assert_eq!(confirmed.health_status, "HEALTHY");
    let now = now + 2.0;
    let claim = ClaimJobInput {
        worker_id: "personal-worker".into(),
        backend: "lean".into(),
        only_own: true,
        instance_id: Some(instance),
        ..Default::default()
    };
    let job = svc
        .claim_verification_job(&caller, &claim, now)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(job.job_id, "personal");
    assert!(svc
        .claim_verification_job(&caller, &claim, now)
        .await
        .unwrap()
        .is_none());
    cleanup.finish().await;
}

#[tokio::test]
async fn postgres_claim_uses_current_role_after_trusted_heartbeat() {
    let Some((repo, cleanup)) = fixture("claim_role", "INSERT INTO verification_jobs(job_id, kind, backend, source, created_at, trust_tier, priority)
         VALUES ('auth', 'L1', 'mock', '', 1, 'AUTHORITATIVE', 10), ('draft', 'L1', 'mock', '', 2, 'DRAFT', 1)").await else { return; };
    let svc = VerifierService::new(repo, "mock", HealthPolicyConfig::default());
    let trusted = WorkerCaller {
        member_id: Some("alice".into()),
        roles: vec!["trusted_verifier".into()],
        trusted_verifier: true,
    };
    let ordinary = WorkerCaller {
        roles: vec!["verifier".into()],
        trusted_verifier: false,
        ..trusted.clone()
    };
    let now = 1_700_000_000.0;
    let heartbeat = WorkerHeartbeatInput {
        worker_id: "role-worker".into(),
        backend: "mock".into(),
        worker_version: "2.13.0".into(),
        max_concurrency: 2,
        memory_tier: "8g".into(),
        capabilities_json: json!({"protocol_version": 2, "kinds": ["L1"]}).to_string(),
        ..Default::default()
    };
    svc.record_heartbeat(&trusted, &heartbeat, now)
        .await
        .unwrap();
    let claim = ClaimJobInput {
        worker_id: heartbeat.worker_id,
        backend: heartbeat.backend,
        ..Default::default()
    };
    assert_eq!(
        svc.claim_verification_job(&ordinary, &claim, now)
            .await
            .unwrap()
            .unwrap()
            .job_id,
        "draft"
    );
    assert!(svc
        .claim_verification_job(&ordinary, &claim, now)
        .await
        .unwrap()
        .is_none());
    assert_eq!(
        svc.claim_verification_job(&trusted, &claim, now)
            .await
            .unwrap()
            .unwrap()
            .job_id,
        "auth"
    );
    cleanup.finish().await;
}

#[tokio::test]
async fn postgres_heartbeat_keeps_current_hardware_on_invalid_and_delayed_samples() {
    let Some((repo, cleanup)) = fixture("hardware", "SELECT 1").await else {
        return;
    };
    let svc = VerifierService::new(repo.clone(), "lean", HealthPolicyConfig::default());
    let caller = WorkerCaller {
        member_id: Some("alice".into()),
        trusted_verifier: true,
        roles: vec!["trusted_verifier".into()],
    };
    let now = 5_000.0;
    let heartbeat = |model: &str, collected_at: f64| {
        WorkerHeartbeatInput {
        worker_id: "inventory".into(), backend: "lean".into(), worker_version: "2.14.0".into(), max_concurrency: 1, memory_tier: "8g".into(),
        capabilities_json: json!({"protocol_version":2,"hardware": {"collected_at":collected_at,"cpu":{"model":model,"arch":"x86_64","logical_cores":2},"memory":{"total_bytes":1024},"disk":{"total_bytes":1024,"free_bytes":512},"system":{"kernel":"6.8","os":"Linux"}}}).to_string(), ..Default::default()
    }
    };
    svc.record_heartbeat(&caller, &heartbeat("EPYC", now - 2.0), now)
        .await
        .unwrap();
    svc.record_heartbeat(&caller, &heartbeat("bad\0cpu", now), now + 1.0)
        .await
        .unwrap();
    let stored = repo
        .get_worker("inventory", now + 1.0)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.last_heartbeat_at, now + 1.0);
    assert_eq!(stored.hardware_at, Some(now - 2.0));
    assert_eq!(stored.hardware.unwrap()["cpu"]["model"], "EPYC");
    for (offset, sampled, model, expected) in [
        (2., now - 10., "stale", "EPYC"),
        (3., now - 2., "duplicate", "EPYC"),
        (4., now + 4., "new", "new"),
    ] {
        svc.record_heartbeat(&caller, &heartbeat(model, sampled), now + offset)
            .await
            .unwrap();
        let stored = repo
            .get_worker("inventory", now + offset)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored.last_heartbeat_at, now + offset);
        assert_eq!(stored.hardware_at, Some(sampled.max(now - 2.)));
        assert_eq!(stored.hardware.unwrap()["cpu"]["model"], expected);
    }
    cleanup.finish().await;
}

#[test]
fn rust_worker_pages_negotiate_a_personal_claim_with_postgres() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let Some((repo, cleanup)) = rt.block_on(fixture("rust_registration", "INSERT INTO verification_jobs(job_id,kind,backend,source,created_at,trust_tier,preferred_member_id,priority,job_class)
        VALUES ('mine','L1','lean','',1,'DRAFT','alice',1,'SHORT'),
               ('other','L1','lean','',1,'DRAFT','bob',5,'SHORT')")) else { return; };
    let caller = WorkerCaller {
        member_id: Some("alice".into()),
        roles: vec!["draft_verifier".into()],
        ..Default::default()
    };
    let svc = VerifierService::new(repo, "lean", HealthPolicyConfig::default());
    let mut reg = pm_worker::Registration::new("rust-personal".into()).unwrap();
    let env = format!("sha256:{}", "a".repeat(64));
    let toolchain = "leanprover/lean4:v4.36.0";
    let payload = |result: Value| {
        json!({"backend":"lean","capabilities":{
        "selfcheck":{"interval_seconds":1800,"result":result},"local_environment_id":env,
        "toolchain":toolchain,"mathlib_available":true,
        "modules":(0..16385).map(|i|format!("Test.M{i}")).collect::<Vec<_>>()}})
    };
    let mut count = 0;
    let mut post = |page: &Value| {
        count += 1;
        let input = WorkerHeartbeatInput {
            worker_id: page["worker_id"].as_str().unwrap().into(),
            worker_version: page["worker_version"].as_str().unwrap().into(),
            backend: "lean".into(),
            memory_tier: "8g".into(),
            max_concurrency: 2,
            capabilities_json: page["capabilities"].to_string(),
            ..Default::default()
        };
        let reply = rt
            .block_on(svc.record_heartbeat(&caller, &input, 1700000000.0 + f64::from(count)))
            .unwrap();
        Ok(serde_json::to_value(reply).unwrap())
    };
    let initial = reg.heartbeat(payload(Value::Null), &mut post).unwrap();
    assert!(reg.personal_claim().is_err());
    let check = json!({"ok":true,"execution_class":null,"duration_ms":1,"local_environment_id":env,"lean_version":"4.36.0","reported_toolchain":toolchain});
    let result =
        json!({"id":initial["selfcheck_challenge"]["id"],"checks":{"L1":check,"L1_MATHLIB":check}});
    reg.heartbeat(payload(result), &mut post).unwrap();
    assert_eq!(count, 4);
    let body = reg.personal_claim().unwrap();
    let input = ClaimJobInput {
        worker_id: body["worker_id"].as_str().unwrap().into(),
        backend: body["backend"].as_str().unwrap().into(),
        only_own: body["only_own"].as_bool().unwrap(),
        instance_id: serde_json::from_value(body["instance_id"].clone()).unwrap(),
        claim_id: serde_json::from_value(body["claim_id"].clone()).unwrap(),
        kinds: serde_json::from_value(body["kinds"].clone()).unwrap(),
        job_classes: serde_json::from_value(body["classes"].clone()).unwrap(),
        ..Default::default()
    };
    let job = rt
        .block_on(svc.claim_verification_job(&caller, &input, 1700000005.0))
        .unwrap()
        .unwrap();
    assert_eq!(job.job_id, "mine");
    let now = std::time::Instant::now();
    let mut wire = json!({"job":job});
    wire["job"]["lease_ttl"] = json!(job.lease_expires_at - 1700000005.0);
    let mut lease = reg.accept_claim(&wire, now, now).unwrap().unwrap();
    let renewal = lease.heartbeat(now).unwrap();
    let expiry = rt
        .block_on(svc.heartbeat_verification_job(
            &caller,
            &lease.job().job_id,
            renewal["worker_id"].as_str().unwrap(),
            serde_json::from_value(renewal["lease_epoch"].clone()).unwrap(),
            None,
            1700000006.0,
        ))
        .unwrap();
    lease
        .renewed(200, &json!({"ok":true,"lease_expires_at":expiry}), now, now)
        .unwrap();
    let report = pm_domain::VerifyResultReport {
        backend: "lean".into(),
        guard_ok: true,
        compiler_checked: true,
        ok: false,
        execution_class: Some("LEAN_DIAG".into()),
        ..Default::default()
    };
    let body = lease
        .begin_completion(now, serde_json::to_value(&report).unwrap())
        .unwrap();
    let completion = pm_domain::CompleteJobInput {
        worker_id: body["worker_id"].as_str().unwrap().into(),
        job_id: lease.job().job_id.clone(),
        lease_epoch: serde_json::from_value(body["lease_epoch"].clone()).unwrap(),
        report,
    };
    let classified = rt
        .block_on(svc.complete_verification_job(&caller, &completion, 1700000007.0))
        .unwrap();
    assert!(!classified.effective_ok);
    lease.acknowledge(&json!({"ok":true})).unwrap();
    assert_eq!(lease.state(now), pm_worker::lease::State::Confirmed);
    assert!(lease.heartbeat(now).is_err());
    rt.block_on(cleanup.finish());
}
