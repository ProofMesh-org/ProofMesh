use pm_data::bench::compute_percentiles;
use pm_data::mock::{
    MockCertificateJob, MockModuleBuildJob, MockNodeLease, MockVerificationJob, MockWorkerSlot,
};
use pm_data::{
    queue_channel_for_schema, validate_bench_schema_name, DataError, DbLoadWorkload,
    LeaseReclaimer, MockQueueRepo, VerifierQueueRepository, QUEUE_NOTIFY_CHANNEL,
};
use pm_domain::*;

#[test]
fn bench_schema_validation_enforces_namespace_and_identifier_rules() {
    for valid in ["pm_bench_1", "pm_bench_ci_run", "pm_bench_A0_z"] {
        assert!(validate_bench_schema_name(valid).is_ok(), "valid: {valid}");
    }
    let too_long = format!("pm_bench_{}", "a".repeat(55));
    for invalid in [
        "",
        "public",
        "proofmesh",
        "mybench_1",
        "pm_bench_",
        "pm_bench_a b",
        "pm_bench_a;DROP",
        "pm_bench_a.b",
        "pm_bench_a\"b",
        &too_long,
    ] {
        assert!(
            validate_bench_schema_name(invalid).is_err(),
            "must reject: {invalid}"
        );
    }
}

#[test]
fn percentiles_and_channel_helpers() {
    assert_eq!(compute_percentiles(&mut []), (0.0, 0.0, 0.0, 0.0));
    let mut samples = vec![50.0, 10.0, 30.0, 20.0, 40.0];
    let (p50, p95, p99, max) = compute_percentiles(&mut samples);
    assert_eq!((p50, p95, p99, max), (30.0, 50.0, 50.0, 50.0));
    assert_eq!(queue_channel_for_schema(None), QUEUE_NOTIFY_CHANNEL);
    assert_eq!(queue_channel_for_schema(Some("pm_test_1")), "pmq_pm_test_1");
    let long = "s".repeat(61);
    assert_eq!(queue_channel_for_schema(Some(&long)), QUEUE_NOTIFY_CHANNEL);
    assert_eq!(
        DbLoadWorkload::parse("cluster").unwrap(),
        DbLoadWorkload::ClusterLive
    );
    assert!(DbLoadWorkload::parse("unknown").is_err());
}

#[tokio::test]
async fn mock_queue_claim_fence_complete_and_reclaim() {
    let repo = MockQueueRepo::new();
    repo.seed(|s| {
        s.workers.insert(
            "w1".into(),
            MockWorkerSlot {
                max_concurrency: 2,
                active_jobs: 0,
                last_heartbeat_at: 90.0,
            },
        );
        s.verification_jobs.push(MockVerificationJob {
            job_id: "j_low".into(),
            priority: 1,
            created_at: 10.0,
            seq: 1,
            ..Default::default()
        });
        s.verification_jobs.push(MockVerificationJob {
            job_id: "j_high".into(),
            priority: 50,
            created_at: 20.0,
            seq: 2,
            ..Default::default()
        });
        s.certificate_jobs.push(MockCertificateJob {
            task_id: "t_cert".into(),
            baseline_id: "base1".into(),
            source_sha256: "abc".into(),
            created_at: 15.0,
            ..Default::default()
        });
        s.module_build_jobs.push(MockModuleBuildJob {
            build_key: "b1".into(),
            module: "Lib.A".into(),
            baseline_id: Some("base1".into()),
            created_at: 12.0,
            seq: 1,
            ..Default::default()
        });
        s.nodes.push(MockNodeLease {
            node_id: "n_exp".into(),
            status: "LEASED".into(),
            lease_expires_at: Some(95.0),
        });
    });

    // Higher-priority job claimed first and active_jobs increments.
    let claimed = repo
        .claim_verification_job(&ClaimVerificationJobRequest {
            instance_id: None,
            worker_id: "w1".into(),
            backend: "lean".into(),
            lease_ttl_seconds: 30.0,
            now: 100.0,
            ..Default::default()
        })
        .await
        .unwrap()
        .expect("claim high priority job");
    assert_eq!(claimed.job_id, "j_high");
    assert_eq!(claimed.lease_epoch, 1);
    assert_eq!(repo.active_jobs("w1"), Some(1));

    // Stale epoch and wrong worker are fenced with DataError::Conflict.
    assert!(matches!(
        repo.heartbeat_verification_job(&HeartbeatJobRequest {
            job_id: "j_high".into(),
            worker_id: "w1".into(),
            lease_epoch: 99,
            lease_ttl_seconds: 30.0,
            now: 105.0,
        })
        .await,
        Err(DataError::Conflict(_))
    ));
    assert!(matches!(
        repo.complete_verification_job(&CompleteVerificationJobRequest {
            job_id: "j_high".into(),
            worker_id: "w2".into(),
            lease_epoch: 1,
            terminal_status: VerificationTerminalStatus::Done,
            result_json: None,
            completion_digest: None,
            execution_class: None,
            retryable: None,
            counts_toward_job_outcome: None,
            now: 105.0,
        })
        .await,
        Err(DataError::Conflict(_))
    ));

    // Valid heartbeat extends expiry, valid completion releases slot to 0.
    let extended = repo
        .heartbeat_verification_job(&HeartbeatJobRequest {
            job_id: "j_high".into(),
            worker_id: "w1".into(),
            lease_epoch: 1,
            lease_ttl_seconds: 40.0,
            now: 110.0,
        })
        .await
        .unwrap();
    assert_eq!(extended, 150.0);

    repo.complete_verification_job(&CompleteVerificationJobRequest {
        job_id: "j_high".into(),
        worker_id: "w1".into(),
        lease_epoch: 1,
        terminal_status: VerificationTerminalStatus::Done,
        result_json: Some("{\"ok\":true}".into()),
        completion_digest: Some("dig".into()),
        execution_class: Some("LEAN_DIAG".into()),
        retryable: Some(false),
        counts_toward_job_outcome: Some(true),
        now: 112.0,
    })
    .await
    .unwrap();
    assert_eq!(repo.active_jobs("w1"), Some(0));

    // Claim cert + build, let them expire, verify single-active leader election and reclaim.
    let cert = repo
        .claim_certificate_job(&ClaimCertificateJobRequest {
            instance_id: None,
            worker_id: "w1".into(),
            worker_member_id: "m1".into(),
            worker_admission: "adm".into(),
            baseline_id: "base1".into(),
            image: None,
            lease_ttl_seconds: 10.0,
            now: 100.0,
        })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(cert.task_id, "t_cert");
    let build = repo
        .claim_module_build_job(&ClaimModuleBuildJobRequest {
            instance_id: None,
            worker_id: "w1".into(),
            backend: "lean".into(),
            baseline_id: Some("base1".into()),
            lease_ttl_seconds: 10.0,
            now: 100.0,
        })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(build.build_key, "b1");
    assert_eq!(repo.active_jobs("w1"), Some(2));

    // Non-leader skips reclaim without touching state.
    repo.seed(|s| s.leader_lock_held_by_other = true);
    let skipped = repo.reclaim_if_leader(200.0).await.unwrap();
    assert!(!skipped.acquired_lock);
    assert_eq!(skipped.total_reclaimed(), 0);
    assert_eq!(repo.active_jobs("w1"), Some(2));

    // Leader reclaims expired node, cert, build and restores active_jobs to 0.
    repo.seed(|s| s.leader_lock_held_by_other = false);
    let reclaimed = repo.reclaim_if_leader(200.0).await.unwrap();
    assert!(reclaimed.acquired_lock);
    assert_eq!(reclaimed.expired_nodes, 1);
    assert_eq!(reclaimed.expired_certificate_jobs, 1);
    assert_eq!(reclaimed.retried_build_jobs, 1);
    assert_eq!(repo.active_jobs("w1"), Some(0));

    // Fault injection consumes once.
    repo.fail_next(DataError::PoolTimeout("busy".into()));
    assert!(matches!(
        repo.touch_worker_heartbeat("w1", 210.0).await,
        Err(DataError::PoolTimeout(_))
    ));
    repo.touch_worker_heartbeat("w1", 210.0).await.unwrap();
}
