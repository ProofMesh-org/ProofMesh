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

#[tokio::test]
async fn mock_quorum_waits_for_distinct_replica_votes() {
    let repo = MockQueueRepo::new();
    repo.seed(|s| {
        for worker in ["q-worker-1", "q-worker-2"] {
            s.workers.insert(
                worker.into(),
                MockWorkerSlot {
                    max_concurrency: 1,
                    active_jobs: 0,
                    last_heartbeat_at: 100.0,
                },
            );
        }
        s.verification_jobs.push(MockVerificationJob {
            job_id: "quorum-job".into(),
            source: "theorem quorum : True := by trivial".into(),
            required_replicas: 2,
            max_attempts: 2,
            ..Default::default()
        });
    });

    let first = repo
        .claim_verification_job(&ClaimVerificationJobRequest {
            worker_id: "q-worker-1".into(),
            worker_member_id: Some("member-1".into()),
            backend: "lean".into(),
            lease_ttl_seconds: 60.0,
            now: 101.0,
            ..Default::default()
        })
        .await
        .unwrap()
        .unwrap();
    repo.complete_verification_job(&CompleteVerificationJobRequest {
        job_id: first.job_id.clone(),
        worker_id: first.worker_id.clone(),
        lease_epoch: first.lease_epoch,
        terminal_status: VerificationTerminalStatus::Done,
        result_json: Some(r#"{"ok":true}"#.into()),
        completion_digest: Some("matching-result".into()),
        execution_class: Some("LEAN_DIAG".into()),
        retryable: Some(false),
        counts_toward_job_outcome: Some(true),
        now: 102.0,
    })
    .await
    .unwrap();

    let mut first_vote_status = String::new();
    let mut first_vote_count = 0;
    repo.seed(|s| {
        let job = s
            .verification_jobs
            .iter()
            .find(|job| job.job_id == "quorum-job")
            .unwrap();
        first_vote_status = job.status.clone();
        first_vote_count = job.replica_members.len();
        assert_eq!(job.source, "theorem quorum : True := by trivial");
    });
    assert_eq!(first_vote_status, "QUEUED");
    assert_eq!(first_vote_count, 1);
    assert_eq!(repo.active_jobs("q-worker-1"), Some(0));

    // A replica that already voted cannot claim the job again.
    assert!(repo
        .claim_verification_job(&ClaimVerificationJobRequest {
            worker_id: "q-worker-1".into(),
            worker_member_id: Some("member-1".into()),
            backend: "lean".into(),
            lease_ttl_seconds: 60.0,
            now: 103.0,
            ..Default::default()
        })
        .await
        .unwrap()
        .is_none());

    let second = repo
        .claim_verification_job(&ClaimVerificationJobRequest {
            worker_id: "q-worker-2".into(),
            worker_member_id: Some("member-2".into()),
            backend: "lean".into(),
            lease_ttl_seconds: 60.0,
            now: 104.0,
            ..Default::default()
        })
        .await
        .unwrap()
        .unwrap();

    // A non-voting failure consumes retry budget, but the accepted first vote
    // does not. This worker may retry and supply the second distinct vote.
    repo.complete_verification_job(&CompleteVerificationJobRequest {
        job_id: second.job_id.clone(),
        worker_id: second.worker_id.clone(),
        lease_epoch: second.lease_epoch,
        terminal_status: VerificationTerminalStatus::Failed,
        result_json: Some(r#"{"ok":false}"#.into()),
        completion_digest: None,
        execution_class: Some("TRANSPORT".into()),
        retryable: Some(true),
        counts_toward_job_outcome: Some(false),
        now: 105.0,
    })
    .await
    .unwrap();
    repo.seed(|s| {
        let job = s
            .verification_jobs
            .iter()
            .find(|job| job.job_id == "quorum-job")
            .unwrap();
        assert_eq!(job.status, "QUEUED");
        assert_eq!(job.replica_members, vec!["member-1"]);
    });

    let second_retry = repo
        .claim_verification_job(&ClaimVerificationJobRequest {
            worker_id: "q-worker-2".into(),
            worker_member_id: Some("member-2".into()),
            backend: "lean".into(),
            lease_ttl_seconds: 60.0,
            now: 106.0,
            ..Default::default()
        })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(second_retry.attempts, 3);
    repo.complete_verification_job(&CompleteVerificationJobRequest {
        job_id: second_retry.job_id.clone(),
        worker_id: second_retry.worker_id.clone(),
        lease_epoch: second_retry.lease_epoch,
        terminal_status: VerificationTerminalStatus::Done,
        result_json: Some(r#"{"ok":true,"duration_ms":200}"#.into()),
        completion_digest: Some("different-receipt".into()),
        execution_class: Some("LEAN_DIAG".into()),
        retryable: Some(false),
        counts_toward_job_outcome: Some(true),
        now: 107.0,
    })
    .await
    .unwrap();

    repo.seed(|s| {
        let job = s
            .verification_jobs
            .iter()
            .find(|job| job.job_id == "quorum-job")
            .unwrap();
        assert_eq!(job.status, "DONE");
        assert_eq!(job.replica_members, vec!["member-1", "member-2"]);
        assert_eq!(
            job.replica_digests,
            vec!["matching-result", "different-receipt"]
        );
        assert!(!job.quorum_conflict);
    });
    assert_eq!(repo.active_jobs("q-worker-2"), Some(0));
}

#[tokio::test]
async fn mock_queue_shares_one_worker_slot_across_all_job_kinds() {
    let repo = MockQueueRepo::new();
    repo.seed(|s| {
        s.workers.insert(
            "shared-worker".into(),
            MockWorkerSlot {
                max_concurrency: 1,
                active_jobs: 0,
                last_heartbeat_at: 100.0,
            },
        );
        s.verification_jobs.push(MockVerificationJob {
            job_id: "capacity-verification".into(),
            created_at: 100.0,
            ..Default::default()
        });
        s.certificate_jobs.push(MockCertificateJob {
            task_id: "capacity-certificate".into(),
            baseline_id: "base-cap".into(),
            created_at: 100.0,
            ..Default::default()
        });
        s.module_build_jobs.push(MockModuleBuildJob {
            build_key: "capacity-build".into(),
            module: "Lib.Capacity".into(),
            baseline_id: Some("base-cap".into()),
            created_at: 100.0,
            ..Default::default()
        });
    });

    let verification = repo
        .claim_verification_job(&ClaimVerificationJobRequest {
            worker_id: "shared-worker".into(),
            backend: "lean".into(),
            lease_ttl_seconds: 60.0,
            now: 200.0,
            ..Default::default()
        })
        .await
        .unwrap()
        .expect("empty worker slot should admit a verification job");
    let certificate_request = ClaimCertificateJobRequest {
        worker_id: "shared-worker".into(),
        worker_member_id: "ada".into(),
        worker_admission: "adm".into(),
        baseline_id: "base-cap".into(),
        lease_ttl_seconds: 60.0,
        now: 202.0,
        ..Default::default()
    };
    let build_request = ClaimModuleBuildJobRequest {
        worker_id: "shared-worker".into(),
        backend: "lean".into(),
        baseline_id: Some("base-cap".into()),
        lease_ttl_seconds: 60.0,
        now: 204.0,
        ..Default::default()
    };
    assert!(repo
        .claim_certificate_job(&certificate_request)
        .await
        .unwrap()
        .is_none());
    repo.seed(|q| q.workers.get_mut("shared-worker").unwrap().active_jobs = 0);
    assert!(repo
        .claim_module_build_job(&build_request)
        .await
        .unwrap()
        .is_none());

    repo.complete_verification_job(&CompleteVerificationJobRequest {
        job_id: verification.job_id,
        worker_id: verification.worker_id,
        lease_epoch: verification.lease_epoch,
        terminal_status: VerificationTerminalStatus::Done,
        result_json: Some("{\"ok\":true}".into()),
        completion_digest: None,
        execution_class: None,
        retryable: None,
        counts_toward_job_outcome: None,
        now: 201.0,
    })
    .await
    .unwrap();
    let certificate = repo
        .claim_certificate_job(&certificate_request)
        .await
        .unwrap()
        .expect("released slot should admit the certificate job");
    repo.seed(|q| q.workers.get_mut("shared-worker").unwrap().active_jobs = 0);
    assert!(repo
        .claim_module_build_job(&build_request)
        .await
        .unwrap()
        .is_none());
    repo.complete_certificate_job(&CompleteCertificateJobRequest {
        task_id: certificate.task_id,
        worker_id: certificate.worker_id,
        lease_epoch: certificate.lease_epoch,
        merge_version: certificate.merge_version,
        admission_token_hash: "adm".into(),
        outcome: CertificateJobOutcome::Failed(Some("synthetic".into())),
        now: 203.0,
    })
    .await
    .unwrap();
    assert!(repo
        .claim_module_build_job(&build_request)
        .await
        .unwrap()
        .is_some());
    assert_eq!(repo.active_jobs("shared-worker"), Some(1));
}

#[tokio::test]
async fn mock_mathlib_inventory_does_not_satisfy_build_pins_or_other_modules() {
    let repo = MockQueueRepo::new();
    repo.seed(|s| {
        s.worker_profiles.insert(
            "math".into(),
            pm_data::mock::MockWorkerProfile {
                backend: "lean".into(),
                capabilities_json: r#"{"mathlib_available":true,"modules":[]}"#.into(),
            },
        );
        for (id, needed) in [
            ("pin", format!("Mathlib.X@{}", "aa".repeat(32))),
            ("extension", "MathlibExtra".into()),
            ("standard", "Mathlib.X".into()),
        ] {
            s.verification_jobs.push(MockVerificationJob {
                job_id: id.into(),
                required_imports: vec![needed],
                ..Default::default()
            });
        }
    });
    let request = ClaimVerificationJobRequest {
        worker_id: "math".into(),
        backend: "lean".into(),
        caller_trusted: true,
        lease_ttl_seconds: 60.,
        now: 101.,
        ..Default::default()
    };
    assert_eq!(
        repo.claim_verification_job(&request)
            .await
            .unwrap()
            .unwrap()
            .job_id,
        "standard"
    );
    assert!(repo
        .claim_verification_job(&request)
        .await
        .unwrap()
        .is_none());
}
