//! The standalone participant image reports the artifact version, not a Host semver (#481).
use pm_data::{mock::MockVerificationJob, MockVerifierRepo};
use pm_domain::{
    ClaimJobInput, DomainError, HealthPolicyConfig, WorkerCaller, WorkerHeartbeatInput,
};
use pm_service::VerifierService;
use serde_json::{json, Value};

#[tokio::test]
async fn participant_v1_selfcheck_unlocks_l1_on_protocol_one() {
    let repo = MockVerifierRepo::new();
    repo.seed_queue(|queue| {
        queue.verification_jobs.push(MockVerificationJob {
            job_id: "fixture".into(),
            ..Default::default()
        })
    });
    let svc = VerifierService::new(repo, "lean", HealthPolicyConfig::default());
    let caller = WorkerCaller {
        member_id: Some("alice".into()),
        trusted_verifier: true,
        roles: vec!["trusted_verifier".into()],
    };
    let instance = "a".repeat(32);
    let env = format!("sha256:{}", "b".repeat(64));
    let pin = "leanprover/lean4:v4.36.0";
    let heartbeat = |result: Value| WorkerHeartbeatInput {
        worker_id: "participant".into(),
        worker_version: "0.1.0".into(),
        backend: "lean".into(),
        max_concurrency: 1,
        memory_tier: "16g".into(),
        capabilities_json: json!({
            "protocol_version": 1, "kinds": ["L1"], "selfcheck_instance": instance,
            "local_environment_id": env, "toolchain": pin, "mathlib_available": true,
            "selfcheck": {"interval_seconds": 1800, "result": result}
        })
        .to_string(),
        ..Default::default()
    };
    let claim = ClaimJobInput {
        worker_id: "participant".into(),
        backend: "lean".into(),
        instance_id: Some(instance.clone()),
        kinds: vec!["L1".into()],
        ..Default::default()
    };
    // The artifact version alone must never bypass the legacy L1 floor.
    let mut legacy = heartbeat(Value::Null);
    legacy.worker_id = "no-protocol".into();
    legacy.capabilities_json = json!({"kinds":["L1"]}).to_string();
    let restricted = svc.record_heartbeat(&caller, &legacy, 99.).await.unwrap();
    assert!(restricted.effective_kinds.is_empty());

    let first = svc
        .record_heartbeat(&caller, &heartbeat(Value::Null), 100.)
        .await
        .unwrap();
    assert_eq!(first.effective_kinds, ["L1"]);
    assert!(!first.update_available);
    assert!(svc
        .claim_verification_job(&caller, &claim, 101.)
        .await
        .unwrap()
        .is_none());

    let id = &first.selfcheck["selfcheck_challenge"]["id"];
    let old = json!({"ok":true,"execution_class":null,"duration_ms":1,"image_id":env,"lean_version":"4.36.0"});
    let obsolete = json!({"id":id,"checks":{"L1":old,"L1_MATHLIB":old}});
    assert!(matches!(
        svc.record_heartbeat(&caller, &heartbeat(obsolete), 101.5)
            .await,
        Err(DomainError::BadRequest(_))
    ));

    let measurement = json!({
        "ok": true, "execution_class": null, "duration_ms": 1,
        "local_environment_id": env, "reported_toolchain": pin, "lean_version": "4.36.0"
    });
    let result = json!({"id":id, "checks":{"L1":measurement,"L1_MATHLIB":measurement}});
    let ready = svc
        .record_heartbeat(&caller, &heartbeat(result), 102.)
        .await
        .unwrap();
    assert_eq!(ready.selfcheck["selfcheck_accepted"], *id);
    let job = svc
        .claim_verification_job(&caller, &claim, 103.)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(job.job_id, "fixture");
}
