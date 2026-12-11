//! Regression for the shipped Worker heartbeat contract against canonical PG schema.

use pm_data::{PgPoolConfig, PgPoolHandle, PgRepositories, VerifierWorkerRepository};
use pm_domain::{
    ClaimJobInput, DomainError, HealthPolicyConfig, WorkerCaller, WorkerHeartbeatInput,
};
use pm_service::VerifierService;
use serde_json::{json, Value};
use std::{path::PathBuf, process::Command};

#[tokio::test]
async fn postgres_worker_selfcheck_accepts_only_the_current_probe_and_unlocks_its_path() {
    let Ok(dsn) = std::env::var("PROOFMESH_DATABASE_URL") else {
        assert_ne!(
            std::env::var("PROOFMESH_REQUIRE_PG_TEST").as_deref(),
            Ok("1")
        );
        return;
    };
    let schema = format!("pm_selfcheck_{}", std::process::id());
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../..");
    let output = Command::new(
        std::env::var_os("PROOFMESH_TEST_PYTHON").unwrap_or_else(|| "python3".into()),
    )
    .current_dir(root)
    .env("PYTHONDONTWRITEBYTECODE", "1")
    .arg("-c")
    .arg(
        "import os, sys
from proofmesh.db import ProofMeshDB
db = ProofMeshDB(dsn=os.environ['PROOFMESH_DATABASE_URL'], schema=sys.argv[1])
with db.transaction() as conn:
    conn.execute(\"INSERT INTO verification_jobs(job_id, kind, backend, source, created_at, requires_mathlib, priority) VALUES ('l1-mathlib', 'L1', 'lean', '', 1, 1, 20), ('l2', 'L2', 'lean', '', 1, 0, 10), ('l1', 'L1', 'lean', '', 1, 0, 0)\")
db.close()",
    )
    .arg(&schema)
    .output()
    .expect("launch Python canonical schema bootstrap");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let pool = PgPoolHandle::connect(&PgPoolConfig::new(&dsn).with_schema(&schema))
        .await
        .unwrap();
    let repo = PgRepositories::new(pool);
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
    let request = |id: &str, result: Value, start: bool| WorkerHeartbeatInput {
        worker_id: "selfcheck-worker".into(),
        backend: "lean".into(),
        worker_version: "2.14.0".into(),
        max_concurrency: 2,
        memory_tier: "8g".into(),
        capabilities_json: json!({
            "protocol_version": 2, "kinds": ["L1", "L2"], "selfcheck_instance": id,
            "selfcheck_start": start, "selfcheck": {"interval_seconds": 1800, "result": result},
            "local_environment_id": environment, "toolchain": toolchain,
            "selfcheck_l2_toolchain": toolchain, "mathlib_available": true,
        })
        .to_string(),
        ..Default::default()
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
}
