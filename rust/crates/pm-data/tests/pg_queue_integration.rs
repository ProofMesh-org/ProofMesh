//! Real PostgreSQL 16 concurrency & chaos tests for Phase 2 (`#346`):
//! - 8x20 `FOR UPDATE SKIP LOCKED` contention (zero duplicate claims, trigger `active_jobs` exact)
//! - Epoch + worker_id writeback fencing on verification, certificate, and module build queues
//! - Cross-connection `LISTEN/NOTIFY` wakeup & fallback timeout via `PgQueueNotifier`
//! - Multi-instance single-active `LeaseReclaimer` (`pg_try_advisory_xact_lock`) & PG triggers
//! - Rust `db-load` namespace protection (existing `pm_bench_*` untouched) + real benchmark run

use pm_data::bench::{compute_percentiles, run_db_load};
#[path = "common/bootstrap.rs"]
mod bootstrap;
use pm_data::{
    queue_channel_for_schema, validate_bench_schema_name, DataError, DbLoadConfig, DbLoadWorkload,
    LeaseReclaimer, PgPoolConfig, PgPoolHandle, PgQueueNotifier, PgRepositories,
    VerifierQueueRepository, QUEUE_NOTIFY_CHANNEL,
};
use pm_domain::*;
use sqlx::Row;
use std::collections::HashSet;
use std::env;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::task::JoinSet;

// Hold the worker's job write open at the lease boundary. The reclaimer sees the
// old committed expiry, while the worker began before the lease expired.
async fn exercise_reclaim_race(pool: &PgPoolHandle, repo: &PgRepositories, complete: bool) {
    let job = if complete { "race_done" } else { "race_renew" };
    sqlx::query(
        "INSERT INTO verification_jobs(job_id,kind,backend,status,source,created_at,
        started_at,worker_id,lease_epoch,lease_expires_at,attempts,max_attempts)
        VALUES ($1,'L1','lean','CLAIMED','src',1,2,'worker',1,10,1,3)",
    )
    .bind(job)
    .execute(pool.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO verification_attempts(job_id,epoch,worker_id,wait_seconds,retry)
        VALUES ($1,1,'worker',0,0)",
    )
    .bind(job)
    .execute(pool.pool())
    .await
    .unwrap();

    let mut worker = pool.begin_read_write().await.unwrap();
    let worker_sql = if complete {
        "UPDATE verification_jobs SET status='DONE', completed_at=9, completion_digest='ok' WHERE job_id=$1"
    } else {
        "UPDATE verification_jobs SET lease_expires_at=30 WHERE job_id=$1"
    };
    sqlx::query(worker_sql)
        .bind(job)
        .execute(&mut *worker)
        .await
        .unwrap();
    let reclaimer = repo.clone();
    let reclaim = tokio::spawn(async move { reclaimer.reclaim_if_leader(10.0).await });
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let blocked: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM pg_locks
                WHERE NOT granted AND pg_backend_pid() = ANY(pg_blocking_pids(pid)))",
            )
            .fetch_one(&mut *worker)
            .await
            .unwrap();
            if blocked {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("reclaimer must wait on worker job lock");
    if complete {
        // A reclaimer waiting on this job must not own the attempt lock.
        let updated = sqlx::query("UPDATE verification_attempts SET finished_at=9,
            completion_digest='ok', duration_seconds=7 WHERE job_id=$1 AND epoch=1 AND finished_at IS NULL")
            .bind(job).execute(&mut *worker).await.unwrap();
        assert_eq!(updated.rows_affected(), 1);
    }
    worker.commit().await.unwrap();
    let report = reclaim.await.unwrap().unwrap();
    assert!(report.acquired_lock);
    assert_eq!(report.total_reclaimed(), 0);
    let row = sqlx::query("SELECT j.status, j.lease_expires_at, a.expired, a.finished_at,
        a.completion_digest, a.duration_seconds FROM verification_jobs j JOIN verification_attempts a
        ON a.job_id=j.job_id AND a.epoch=j.lease_epoch WHERE j.job_id=$1")
        .bind(job).fetch_one(pool.pool()).await.unwrap();
    assert_eq!(row.get::<i32, _>("expired"), 0);
    assert_eq!(
        row.get::<Option<f64>, _>("finished_at"),
        complete.then_some(9.0)
    );
    assert_eq!(
        row.get::<Option<String>, _>("completion_digest").as_deref(),
        complete.then_some("ok")
    );
    assert_eq!(
        row.get::<Option<f64>, _>("duration_seconds"),
        complete.then_some(7.0)
    );
    assert_eq!(
        row.get::<String, _>("status"),
        if complete { "DONE" } else { "CLAIMED" }
    );
    assert_eq!(
        row.get::<f64, _>("lease_expires_at"),
        if complete { 10.0 } else { 30.0 }
    );
    sqlx::query("DELETE FROM verification_jobs WHERE job_id=$1")
        .bind(job)
        .execute(pool.pool())
        .await
        .unwrap();
}

async fn exercise_pg_quorum(pool: &PgPoolHandle, repo: &PgRepositories, agree: bool) {
    let job_id = if agree {
        "quorum_agree"
    } else {
        "quorum_conflict"
    };
    {
        let mut tx = pool.begin_read_write().await.unwrap();
        for (worker, member) in [
            ("quorum-worker-1", "quorum-member-1"),
            ("quorum-worker-2", "quorum-member-2"),
        ] {
            sqlx::query(
                "INSERT INTO verifier_workers(worker_id, trusted, member_id, backend, max_concurrency, last_heartbeat_at)
                 VALUES ($1, 1, $2, 'lean', 1, 100.0) ON CONFLICT(worker_id) DO NOTHING",
            )
            .bind(worker)
            .bind(member)
            .execute(&mut *tx)
            .await
            .unwrap();
        }
        sqlx::query(
            "INSERT INTO verification_jobs(job_id,kind,backend,status,source,created_at,required_replicas,max_attempts)
             VALUES ($1,'AXIOMS','lean','QUEUED','theorem quorum : True := by trivial',100.0,2,$2)",
        )
        .bind(job_id)
        .bind(if agree { 3 } else { 2 })
        .execute(&mut *tx)
        .await
        .unwrap();
        tx.commit().await.unwrap();
    }

    let first = repo
        .claim_verification_job(&ClaimVerificationJobRequest {
            worker_id: "quorum-worker-1".into(),
            caller_trusted: true,
            worker_member_id: Some("quorum-member-1".into()),
            backend: "lean".into(),
            kinds: vec!["AXIOMS".into()],
            lease_ttl_seconds: 60.0,
            now: 101.0,
            ..Default::default()
        })
        .await
        .unwrap()
        .unwrap();
    if agree {
        repo.complete_verification_job(&CompleteVerificationJobRequest {
            job_id: first.job_id.clone(),
            worker_id: first.worker_id.clone(),
            lease_epoch: first.lease_epoch,
            terminal_status: VerificationTerminalStatus::Requeue,
            result_json: Some(r#"{"ok":false}"#.into()),
            completion_digest: Some("prior-transport".into()),
            execution_class: Some("TRANSPORT".into()),
            retryable: Some(true),
            counts_toward_job_outcome: Some(false),
            now: 101.25,
        })
        .await
        .unwrap();
    }
    let first = if agree {
        repo.claim_verification_job(&ClaimVerificationJobRequest {
            worker_id: "quorum-worker-1".into(),
            caller_trusted: true,
            worker_member_id: Some("quorum-member-1".into()),
            backend: "lean".into(),
            kinds: vec!["AXIOMS".into()],
            lease_ttl_seconds: 60.0,
            now: 101.5,
            ..Default::default()
        })
        .await
        .unwrap()
        .unwrap()
    } else {
        first
    };
    repo.complete_verification_job(&CompleteVerificationJobRequest {
        job_id: first.job_id.clone(),
        worker_id: first.worker_id.clone(),
        lease_epoch: first.lease_epoch,
        terminal_status: VerificationTerminalStatus::Done,
        result_json: Some(r#"{"ok":true}"#.into()),
        completion_digest: Some("digest-a".into()),
        execution_class: Some("LEAN_DIAG".into()),
        retryable: Some(false),
        counts_toward_job_outcome: Some(true),
        now: 102.0,
    })
    .await
    .unwrap();

    let first_vote = sqlx::query(
        "SELECT status, source, jsonb_array_length(replicas::jsonb) AS votes,
                jsonb_array_length(replica_members::jsonb) AS members
         FROM verification_jobs WHERE job_id = $1",
    )
    .bind(job_id)
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(first_vote.get::<String, _>("status"), "QUEUED");
    assert_eq!(
        first_vote.get::<String, _>("source"),
        "theorem quorum : True := by trivial"
    );
    assert_eq!(first_vote.get::<i32, _>("votes"), 1);
    assert_eq!(first_vote.get::<i32, _>("members"), 1);
    assert_eq!(
        sqlx::query_scalar::<_, i32>(
            "SELECT active_jobs FROM verifier_workers WHERE worker_id = $1"
        )
        .bind("quorum-worker-1")
        .fetch_one(pool.pool())
        .await
        .unwrap(),
        0
    );

    assert!(repo
        .claim_verification_job(&ClaimVerificationJobRequest {
            worker_id: "quorum-worker-1".into(),
            caller_trusted: true,
            worker_member_id: Some("quorum-member-1".into()),
            backend: "lean".into(),
            kinds: vec!["AXIOMS".into()],
            lease_ttl_seconds: 60.0,
            now: 103.0,
            ..Default::default()
        })
        .await
        .unwrap()
        .is_none());

    let second = repo
        .claim_verification_job(&ClaimVerificationJobRequest {
            worker_id: "quorum-worker-2".into(),
            caller_trusted: true,
            worker_member_id: Some("quorum-member-2".into()),
            backend: "lean".into(),
            kinds: vec!["AXIOMS".into()],
            lease_ttl_seconds: 60.0,
            now: 104.0,
            ..Default::default()
        })
        .await
        .unwrap()
        .unwrap();
    repo.complete_verification_job(&CompleteVerificationJobRequest {
        job_id: second.job_id.clone(),
        worker_id: second.worker_id.clone(),
        lease_epoch: second.lease_epoch,
        terminal_status: VerificationTerminalStatus::Failed,
        result_json: Some(r#"{"ok":false}"#.into()),
        completion_digest: Some("transport-receipt".into()),
        execution_class: Some("TRANSPORT".into()),
        retryable: Some(true),
        counts_toward_job_outcome: Some(false),
        now: 105.0,
    })
    .await
    .unwrap();
    let second = repo
        .claim_verification_job(&ClaimVerificationJobRequest {
            worker_id: "quorum-worker-2".into(),
            caller_trusted: true,
            worker_member_id: Some("quorum-member-2".into()),
            backend: "lean".into(),
            kinds: vec!["AXIOMS".into()],
            lease_ttl_seconds: 60.0,
            now: 106.0,
            ..Default::default()
        })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(second.attempts, if agree { 4 } else { 3 });
    let competing_votes = [
        CompleteVerificationJobRequest {
            job_id: second.job_id.clone(),
            worker_id: second.worker_id.clone(),
            lease_epoch: second.lease_epoch,
            terminal_status: VerificationTerminalStatus::Done,
            result_json: Some(
                if agree {
                    r#"{"ok":true,"duration_ms":42}"#
                } else {
                    r#"{"ok":true,"artifact_sha256":"other"}"#
                }
                .into(),
            ),
            completion_digest: Some("digest-b".into()),
            execution_class: Some("LEAN_DIAG".into()),
            retryable: Some(false),
            counts_toward_job_outcome: Some(true),
            now: 107.0,
        },
        CompleteVerificationJobRequest {
            job_id: second.job_id.clone(),
            worker_id: second.worker_id.clone(),
            lease_epoch: second.lease_epoch,
            terminal_status: if agree {
                VerificationTerminalStatus::Done
            } else {
                VerificationTerminalStatus::Failed
            },
            result_json: Some(
                if agree {
                    r#"{"ok":true,"duration_ms":90}"#
                } else {
                    r#"{"ok":false}"#
                }
                .into(),
            ),
            completion_digest: Some("digest-c".into()),
            execution_class: Some("LEAN_DIAG".into()),
            retryable: Some(false),
            counts_toward_job_outcome: Some(true),
            now: 107.0,
        },
    ];
    let mut completions = JoinSet::new();
    for request in competing_votes {
        let repo = repo.clone();
        completions.spawn(async move { repo.complete_verification_job(&request).await });
    }
    let mut accepted = 0;
    let mut stale = 0;
    while let Some(result) = completions.join_next().await {
        match result.unwrap() {
            Ok(()) => accepted += 1,
            Err(DataError::Conflict(_)) => stale += 1,
            Err(other) => panic!("unexpected quorum completion error: {other}"),
        }
    }
    assert_eq!((accepted, stale), (1, 1));

    let conflict = sqlx::query(
        "SELECT status, quorum_conflict, jsonb_array_length(replicas::jsonb) AS votes,
                jsonb_array_length(replica_members::jsonb) AS members
         FROM verification_jobs WHERE job_id = $1",
    )
    .bind(job_id)
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(
        conflict.get::<String, _>("status"),
        if agree { "DONE" } else { "FAILED" }
    );
    assert_eq!(conflict.get::<i32, _>("quorum_conflict"), i32::from(!agree));
    assert_eq!(conflict.get::<i32, _>("votes"), 2);
    assert_eq!(conflict.get::<i32, _>("members"), 2);
    let conflict_count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM verification_jobs WHERE quorum_conflict = 1")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(conflict_count, 1);
    assert_eq!(
        sqlx::query_scalar::<_, i32>(
            "SELECT active_jobs FROM verifier_workers WHERE worker_id = $1"
        )
        .bind("quorum-worker-2")
        .fetch_one(pool.pool())
        .await
        .unwrap(),
        0
    );
}

async fn certificate_snapshot(
    pool: &PgPoolHandle,
    task_id: &str,
    worker_id: &str,
) -> (String, i32) {
    sqlx::query_as(
        "SELECT to_jsonb(c)::text, w.active_jobs
         FROM certificate_jobs c CROSS JOIN verifier_workers w
         WHERE c.task_id = $1 AND w.worker_id = $2",
    )
    .bind(task_id)
    .bind(worker_id)
    .fetch_one(pool.pool())
    .await
    .unwrap()
}

async fn exercise_pg_phase2(dsn: &str, schema: &str) {
    let pool = PgPoolHandle::connect(&PgPoolConfig {
        max_connections: 16,
        acquire_timeout: Duration::from_secs(10),
        statement_timeout: Some(Duration::from_secs(15)),
        ..PgPoolConfig::new(dsn).with_schema(schema)
    })
    .await
    .unwrap();
    let channel = queue_channel_for_schema(Some(schema));
    let repo = PgRepositories::new(pool.clone()).with_notify_channel(channel.clone());

    exercise_reclaim_race(&pool, &repo, false).await;
    exercise_reclaim_race(&pool, &repo, true).await;

    // Seed base task, node, 8 workers, and 160 queued verification jobs for 8x20 SKIP LOCKED test.
    {
        let mut tx = pool.begin_read_write().await.unwrap();
        sqlx::query(
            "INSERT INTO tasks(task_id, module_name, frozen_statement, imports, backend)
             VALUES ('t1', 'Demo.Queue', 'True', '[]', 'lean')",
        )
        .execute(&mut *tx)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO nodes(task_id, node_id, status, statement, imports)
             VALUES ('t1', 'n1', 'OPEN', 'True', '[]')",
        )
        .execute(&mut *tx)
        .await
        .unwrap();
        for w in 0..8 {
            let wid = format!("worker-{w}");
            sqlx::query(
                "INSERT INTO verifier_workers(worker_id, trusted, member_id, backend, max_concurrency, last_heartbeat_at)
                 VALUES ($1, 1, 'ada', 'lean', 32, 100.0)",
            )
            .bind(&wid)
            .execute(&mut *tx)
            .await
            .unwrap();
        }
        for i in 0..160_i32 {
            let jid = format!("vj_{i:04}");
            sqlx::query(
                "INSERT INTO verification_jobs(job_id, kind, backend, status, source, created_at,
                 priority, task_id, node_id, allowed_imports, audit_target)
                 VALUES ($1, 'L1', 'lean', 'QUEUED', 'theorem x : True := trivial', $2, $3, 't1', 'n1', $4, 'x')",
            )
            .bind(&jid)
            .bind(100.0 + i as f64 * 0.01)
            .bind(i % 5)
            .bind(r#"["Init"]"#)
            .execute(&mut *tx)
            .await
            .unwrap();
        }
        tx.commit().await.unwrap();
    }

    exercise_pg_quorum(&pool, &repo, false).await;
    exercise_pg_quorum(&pool, &repo, true).await;

    // 1. 8x20 concurrent FOR UPDATE SKIP LOCKED contention test.
    let mut set = JoinSet::new();
    for w in 0..8 {
        let repo = repo.clone();
        set.spawn(async move {
            let worker_id = format!("worker-{w}");
            let mut claimed = Vec::with_capacity(20);
            for _ in 0..20 {
                let job = repo
                    .claim_verification_job(&ClaimVerificationJobRequest {
                        caller_trusted: true,
                        instance_id: None,
                        worker_id: worker_id.clone(),
                        worker_member_id: Some("ada".into()),
                        backend: "lean".into(),
                        kinds: vec!["L1".into()],
                        lease_ttl_seconds: 60.0,
                        now: 200.0,
                        ..Default::default()
                    })
                    .await
                    .unwrap()
                    .expect("expected 160 total jobs for 8x20 workers");
                claimed.push((worker_id.clone(), job));
            }
            claimed
        });
    }

    let mut all_claimed = Vec::with_capacity(160);
    while let Some(res) = set.join_next().await {
        all_claimed.extend(res.unwrap());
    }
    assert_eq!(all_claimed.len(), 160);
    let unique_ids: HashSet<&str> = all_claimed.iter().map(|(_, j)| j.job_id.as_str()).collect();
    assert_eq!(unique_ids.len(), 160, "SKIP LOCKED must never double-claim");

    // Queue is now drained.
    assert!(repo
        .claim_verification_job(&ClaimVerificationJobRequest {
            caller_trusted: true,
            instance_id: None,
            worker_id: "worker-0".into(),
            backend: "lean".into(),
            lease_ttl_seconds: 60.0,
            now: 200.0,
            ..Default::default()
        })
        .await
        .unwrap()
        .is_none());

    // Sum of active_jobs across all 8 workers equals 160 before completion.
    let total_active_before: i64 =
        sqlx::query_scalar("SELECT coalesce(sum(active_jobs), 0)::bigint FROM verifier_workers")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(total_active_before, 160);

    // 2. Epoch & worker fence check on one claimed job before completing all 160.
    let (sample_worker, sample_job) = all_claimed[0].clone();
    assert_eq!(sample_job.allowed_imports, vec!["Init"]);
    assert!(sample_job.required_modules.is_empty());
    assert_eq!(sample_job.audit_target.as_deref(), Some("x"));
    assert!(matches!(
        repo.heartbeat_verification_job(&HeartbeatJobRequest {
            job_id: sample_job.job_id.clone(),
            worker_id: sample_worker.clone(),
            lease_epoch: sample_job.lease_epoch + 1,
            lease_ttl_seconds: 30.0,
            now: 205.0,
        })
        .await,
        Err(DataError::Conflict(_))
    ));
    assert!(matches!(
        repo.complete_verification_job(&CompleteVerificationJobRequest {
            job_id: sample_job.job_id.clone(),
            worker_id: "wrong-worker".into(),
            lease_epoch: sample_job.lease_epoch,
            terminal_status: VerificationTerminalStatus::Done,
            result_json: Some("{\"ok\":true}".into()),
            completion_digest: None,
            execution_class: None,
            retryable: None,
            counts_toward_job_outcome: None,
            now: 205.0,
        })
        .await,
        Err(DataError::Conflict(_))
    ));

    // Valid heartbeat succeeds.
    let new_expiry = repo
        .heartbeat_verification_job(&HeartbeatJobRequest {
            job_id: sample_job.job_id.clone(),
            worker_id: sample_worker.clone(),
            lease_epoch: sample_job.lease_epoch,
            lease_ttl_seconds: 90.0,
            now: 210.0,
        })
        .await
        .unwrap();
    assert_eq!(new_expiry, 300.0);

    // Requeue one attempt, then finish the same job on its next lease.
    repo.complete_verification_job(&CompleteVerificationJobRequest {
        job_id: sample_job.job_id.clone(),
        worker_id: sample_worker.clone(),
        lease_epoch: sample_job.lease_epoch,
        terminal_status: VerificationTerminalStatus::Requeue,
        result_json: None,
        completion_digest: None,
        execution_class: Some("ENV_FAULT".into()),
        retryable: Some(true),
        counts_toward_job_outcome: Some(false),
        now: 211.5,
    })
    .await
    .unwrap();
    let requeued: (String, Option<f64>) =
        sqlx::query_as("SELECT status, started_at FROM verification_jobs WHERE job_id = $1")
            .bind(&sample_job.job_id)
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(requeued, ("QUEUED".into(), None));
    let reclaimed = repo
        .claim_verification_job(&ClaimVerificationJobRequest {
            caller_trusted: true,
            worker_id: sample_worker.clone(),
            worker_member_id: Some("ada".into()),
            backend: "lean".into(),
            kinds: vec!["L1".into()],
            lease_ttl_seconds: 60.0,
            now: 212.0,
            ..Default::default()
        })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(reclaimed.job_id, sample_job.job_id);
    assert_eq!(reclaimed.lease_epoch, sample_job.lease_epoch + 1);
    all_claimed[0].1 = reclaimed;

    // 3. Connect PgQueueNotifier BEFORE completing jobs to verify cross-connection LISTEN/NOTIFY.
    let mut notifier = PgQueueNotifier::connect(&pool, channel.clone(), Duration::from_millis(80))
        .await
        .unwrap();
    // Fallback timeout returns Ok(None) when quiet.
    assert!(notifier.wait_for_event().await.unwrap().is_none());

    // Complete all 160 jobs concurrently; PG trigger `release_verifier_slot` must bring active_jobs to 0.
    let mut complete_set = JoinSet::new();
    for (worker_id, job) in all_claimed {
        let repo = repo.clone();
        complete_set.spawn(async move {
            repo.complete_verification_job(&CompleteVerificationJobRequest {
                job_id: job.job_id,
                worker_id,
                lease_epoch: job.lease_epoch,
                terminal_status: VerificationTerminalStatus::Done,
                result_json: Some("{\"ok\":true}".into()),
                completion_digest: Some("sha256_ok".into()),
                execution_class: Some("LEAN_DIAG".into()),
                retryable: Some(false),
                counts_toward_job_outcome: Some(true),
                now: 220.0,
            })
            .await
            .unwrap();
        });
    }
    while let Some(res) = complete_set.join_next().await {
        res.unwrap();
    }

    let attempts: Vec<(i32, Option<f64>, Option<f64>)> = sqlx::query_as(
        "SELECT epoch, finished_at, duration_seconds FROM verification_attempts
         WHERE job_id = $1 ORDER BY epoch",
    )
    .bind(&sample_job.job_id)
    .fetch_all(pool.pool())
    .await
    .unwrap();
    assert_eq!(
        attempts,
        [
            (sample_job.lease_epoch, Some(211.5), Some(11.5)),
            (sample_job.lease_epoch + 1, Some(220.0), Some(8.0)),
        ]
    );

    let event = notifier
        .wait_for_event()
        .await
        .unwrap()
        .expect("expected PG LISTEN/NOTIFY event after job completion");
    assert_eq!(event.channel, channel);
    assert!(event.payload.starts_with("verification_completed:"));

    let total_active_after: i64 =
        sqlx::query_scalar("SELECT coalesce(sum(active_jobs), 0)::bigint FROM verifier_workers")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(
        total_active_after, 0,
        "PG trigger release_verifier_slot must return active_jobs to exact 0"
    );

    // 4. Certificate & module build queues + trigger active_jobs accuracy.
    const CERTIFICATE_SOURCE: &str =
        "import Mathlib\n\n-- fixture \u{6D4B}\ntheorem Conjectures.Demo.Queue : True := by trivial\n";
    const SOURCE_SHA256: &str = "43d0029f00bf0d36819964068a558699caceb04287d1e3ca21823114159c5ff7";
    const OVERLAY_REF: &str =
        "Aux.Shared@aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    {
        let mut tx = pool.begin_read_write().await.unwrap();
        sqlx::query(
            "INSERT INTO verifier_admissions(token_hash, member_id, worker_id, tier, baseline_id, expires_at)
             VALUES ('adm_ok', 'ada', 'worker-0', 'heavy', 'base1', 900.0),
                    ('other-admission', 'ada', 'worker-0', 'heavy', 'base1', 900.0)",
        )
        .execute(&mut *tx)
        .await
        .unwrap();
        sqlx::query(
            "UPDATE tasks SET module_name = 'Conjectures.Demo.Queue', merge_version = 1,
                 merged_source = $1, allowed_imports = '[\"Mathlib\",\"Aux.Shared\"]'
             WHERE task_id = 't1'",
        )
        .bind(CERTIFICATE_SOURCE)
        .execute(&mut *tx)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO tasks(task_id, module_name, frozen_statement, imports, backend, merge_version, merged_source)
             VALUES ('missing-source', 'Conjectures.Demo.Missing', 'True', '[]', 'lean', 1, NULL),
                    ('stale-version', 'Conjectures.Demo.Stale', 'True', '[]', 'lean', 2, $1),
                    ('wrong-digest', 'Conjectures.Demo.Wrong', 'True', '[]', 'lean', 1, $1)",
        )
        .bind(CERTIFICATE_SOURCE)
        .execute(&mut *tx)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO certificate_jobs(task_id, merge_version, source_sha256, baseline_id, baseline_json, created_at)
             VALUES ('missing-source', 1, $1, 'base1', '{}', 90.0),
                    ('stale-version', 1, $1, 'base1', '{}', 91.0),
                    ('wrong-digest', 1, repeat('0', 64), 'base1', '{}', 92.0)",
        )
        .bind(SOURCE_SHA256)
        .execute(&mut *tx)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO certificate_jobs(
                 task_id, merge_version, source_sha256, baseline_id, baseline_json, created_at,
                 overlay_modules, required_imports, overlay_profile, required_profile, required_modules
             ) VALUES ('t1', 1, $1, 'base1', '{}', 100.0, $2, '[\"Aux.Static\"]',
                       '[\"leanprover/lean4:v4.36.0\",null]', 'heavy', '[]')",
        )
        .bind(SOURCE_SHA256)
        .bind(serde_json::json!([OVERLAY_REF]).to_string())
        .execute(&mut *tx)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO module_build_jobs(build_key, module, backend, status, baseline_id, created_at, updated_at)
             VALUES ('bk_1', 'Lib.Core', 'lean', 'QUEUED', 'base1', 100.0, 100.0)",
        )
        .execute(&mut *tx)
        .await
        .unwrap();
        tx.commit().await.unwrap();
    }

    let certificate_claim = ClaimCertificateJobRequest {
        instance_id: Some("b".repeat(32)),
        worker_id: "worker-0".into(),
        worker_member_id: "ada".into(),
        worker_admission: "adm_ok".into(),
        baseline_id: "base1".into(),
        image: Some("img:v1".into()),
        lease_ttl_seconds: 30.0,
        now: 300.0,
    };
    let build_claim = ClaimModuleBuildJobRequest {
        instance_id: certificate_claim.instance_id.clone(),
        worker_id: "worker-0".into(),
        backend: "lean".into(),
        baseline_id: Some("base1".into()),
        lease_ttl_seconds: 30.0,
        now: 300.0,
    };
    let old_instance = Some("a".repeat(32));
    let verification_claim = ClaimVerificationJobRequest {
        caller_trusted: true,
        instance_id: old_instance.clone(),
        worker_id: "worker-0".into(),
        worker_member_id: Some("ada".into()),
        backend: "lean".into(),
        kinds: vec!["L1".into()],
        lease_ttl_seconds: 30.0,
        now: 300.0,
        ..Default::default()
    };
    let old_certificate_claim = ClaimCertificateJobRequest {
        instance_id: old_instance.clone(),
        ..certificate_claim.clone()
    };
    let old_build_claim = ClaimModuleBuildJobRequest {
        instance_id: old_instance,
        ..build_claim.clone()
    };
    sqlx::query(
        r#"UPDATE verifier_workers SET selfcheck_interval = 1800,
             selfcheck_state = '{"L1":{"ok":true,"due_at":900},"CERTIFICATE":{"ok":true,"due_at":900}}'
         WHERE worker_id = 'worker-0'"#,
    )
    .execute(pool.pool())
    .await
    .unwrap();
    sqlx::query("INSERT INTO verifier_worker_instances VALUES ('worker-0', repeat('a', 32), 1)")
        .execute(pool.pool())
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO verification_jobs(job_id, kind, backend, source, created_at)
         VALUES ('generation-race', 'L1', 'lean', '', 300.0)",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    // Simulate a replacement heartbeat that has written its new generation
    // but has not committed. Independent claim connections see the old
    // generation until they acquire the row lock and take a fresh snapshot.
    let mut replacement = pool.begin_read_write().await.unwrap();
    sqlx::query(
        "UPDATE verifier_workers SET last_heartbeat_at = 299.0 WHERE worker_id = 'worker-0'",
    )
    .execute(&mut *replacement)
    .await
    .unwrap();
    sqlx::query("INSERT INTO verifier_worker_instances VALUES ('worker-0', repeat('b', 32), 2)")
        .execute(&mut *replacement)
        .await
        .unwrap();
    let (verification, certificate, build) = {
        let claims = async {
            tokio::join!(
                repo.claim_verification_job(&verification_claim),
                repo.claim_certificate_job(&old_certificate_claim),
                repo.claim_module_build_job(&old_build_claim),
            )
        };
        tokio::pin!(claims);
        assert!(
            tokio::time::timeout(Duration::from_millis(100), &mut claims)
                .await
                .is_err()
        );
        replacement.commit().await.unwrap();
        claims.await
    };
    assert!(matches!(verification, Err(DataError::SelfcheckRetired)));
    assert!(matches!(certificate, Err(DataError::SelfcheckRetired)));
    assert!(matches!(build, Err(DataError::SelfcheckRetired)));

    let verification = repo
        .claim_verification_job(&ClaimVerificationJobRequest {
            instance_id: certificate_claim.instance_id.clone(),
            ..verification_claim
        })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(verification.job_id, "generation-race");
    assert_eq!(verification.lease_epoch, 1);
    repo.complete_verification_job(&CompleteVerificationJobRequest {
        job_id: verification.job_id,
        worker_id: verification.worker_id,
        lease_epoch: verification.lease_epoch,
        terminal_status: VerificationTerminalStatus::Done,
        result_json: Some("{}".into()),
        completion_digest: None,
        execution_class: None,
        retryable: None,
        counts_toward_job_outcome: None,
        now: 301.0,
    })
    .await
    .unwrap();

    // The same instance invalidates CERTIFICATE and expires L1 while both claims wait.
    let update = "UPDATE verifier_workers SET selfcheck_state = $1 WHERE worker_id = 'worker-0'";
    let mut heartbeat = pool.begin_read_write().await.unwrap();
    sqlx::query(update)
        .bind(r#"{"L1":{"ok":true,"due_at":300},"CERTIFICATE":{"ok":false,"due_at":900}}"#)
        .execute(&mut *heartbeat)
        .await
        .unwrap();
    {
        let claims = async {
            tokio::join!(
                repo.claim_certificate_job(&certificate_claim),
                repo.claim_module_build_job(&build_claim),
            )
        };
        tokio::pin!(claims);
        assert!(
            tokio::time::timeout(Duration::from_millis(100), &mut claims)
                .await
                .is_err()
        );
        heartbeat.commit().await.unwrap();
        let (certificate, build) = claims.await;
        assert!(certificate.unwrap().is_none());
        assert!(build.unwrap().is_none());
    }
    sqlx::query(update)
        .bind(r#"{"L1":{"ok":true,"due_at":900},"CERTIFICATE":{"ok":true,"due_at":900}}"#)
        .execute(pool.pool())
        .await
        .unwrap();

    for rejected_claim in [
        ClaimCertificateJobRequest {
            now: 900.0,
            ..certificate_claim.clone()
        },
        ClaimCertificateJobRequest {
            worker_admission: String::new(),
            ..certificate_claim.clone()
        },
        ClaimCertificateJobRequest {
            worker_member_id: "other-member".into(),
            ..certificate_claim.clone()
        },
    ] {
        assert!(repo
            .claim_certificate_job(&rejected_claim)
            .await
            .unwrap()
            .is_none());
    }
    let mut task_update = pool.begin_read_write().await.unwrap();
    sqlx::query("SELECT task_id FROM tasks WHERE task_id = 't1' FOR UPDATE")
        .execute(&mut *task_update)
        .await
        .unwrap();
    assert!(repo
        .claim_certificate_job(&certificate_claim)
        .await
        .unwrap()
        .is_none());
    task_update.rollback().await.unwrap();

    // Worker without Aux.Static (or with empty certificate_modules overriding modules)
    // must not claim the certificate job whose required_imports = ["Aux.Static"].
    assert!(repo
        .claim_certificate_job(&certificate_claim)
        .await
        .unwrap()
        .is_none());
    sqlx::query(
        r#"UPDATE verifier_workers
           SET capabilities = '{"modules":["Aux.Static"],"certificate_modules":[]}'
           WHERE worker_id = 'worker-0'"#,
    )
    .execute(pool.pool())
    .await
    .unwrap();
    assert!(repo
        .claim_certificate_job(&certificate_claim)
        .await
        .unwrap()
        .is_none());
    sqlx::query(
        r#"UPDATE verifier_workers
           SET capabilities = '{"certificate_modules":["Aux.Static"]}'
           WHERE worker_id = 'worker-0'"#,
    )
    .execute(pool.pool())
    .await
    .unwrap();

    let cert = repo
        .claim_certificate_job(&certificate_claim)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(cert.task_id, "t1");
    assert_eq!(cert.merge_version, 1);
    assert_eq!(cert.source, CERTIFICATE_SOURCE);
    assert_eq!(cert.source_sha256, SOURCE_SHA256);
    assert_eq!(cert.module, "Conjectures.Demo.Queue");
    assert_eq!(cert.statement, "True");
    assert_eq!(cert.allowed_imports, ["Mathlib", "Aux.Shared"]);
    assert_eq!(cert.overlay_modules, [OVERLAY_REF]);
    assert_eq!(cert.required_imports, ["Aux.Static"]);
    assert_eq!(
        cert.overlay_profile.as_deref(),
        Some(r#"["leanprover/lean4:v4.36.0",null]"#)
    );
    assert_eq!(cert.required_profile.as_deref(), Some("heavy"));
    assert!(cert.required_modules.is_empty());
    let unclaimed: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM certificate_jobs
         WHERE status = 'QUEUED' AND attempts = 0 AND worker_id IS NULL",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(unclaimed, 3);
    let build = repo
        .claim_module_build_job(&build_claim)
        .await
        .unwrap()
        .unwrap();
    let claimed = certificate_snapshot(&pool, &cert.task_id, &certificate_claim.worker_id).await;
    assert_eq!(claimed.1, 2);

    // Complete the same frozen Unicode source returned by the native claim.
    // The synthetic artifact includes non-UTF-8 bytes to check exact readback.
    let artifact = b"KPRF\x01\x00\xff\x80test";
    let artifact_sha256 = "ce9fcb3142ecb21459686b73065c2e80bd63c0c892bcbf2df2212874ab709ced";
    let dependencies = [CertificateDependency {
        module: "Demo.Dependency".into(),
        sha256: "a".repeat(64),
    }];
    let receipt = CertificateArtifact {
        source_sha256: cert.source_sha256,
        sha256: artifact_sha256.into(),
        bytes: artifact.to_vec(),
        dependencies: dependencies.to_vec(),
    };
    let completion = CompleteCertificateJobRequest {
        task_id: cert.task_id,
        worker_id: certificate_claim.worker_id,
        lease_epoch: cert.lease_epoch,
        merge_version: cert.merge_version,
        admission_token_hash: certificate_claim.worker_admission,
        outcome: CertificateJobOutcome::Ready(receipt.clone()),
        now: 310.0,
    };
    let heartbeat = HeartbeatCertificateJobRequest {
        task_id: completion.task_id.clone(),
        worker_id: completion.worker_id.clone(),
        lease_epoch: completion.lease_epoch,
        merge_version: completion.merge_version,
        admission_token_hash: completion.admission_token_hash.clone(),
        lease_ttl_seconds: 45.0,
        now: completion.now,
    };
    for (reason, invalid) in [
        (
            "stale lease epoch",
            HeartbeatCertificateJobRequest {
                lease_epoch: heartbeat.lease_epoch - 1,
                ..heartbeat.clone()
            },
        ),
        (
            "expired lease",
            HeartbeatCertificateJobRequest {
                now: cert.lease_expires_at,
                ..heartbeat.clone()
            },
        ),
        (
            "wrong merge version",
            HeartbeatCertificateJobRequest {
                merge_version: heartbeat.merge_version + 1,
                ..heartbeat.clone()
            },
        ),
        (
            "missing admission",
            HeartbeatCertificateJobRequest {
                admission_token_hash: String::new(),
                ..heartbeat.clone()
            },
        ),
        (
            "different active admission",
            HeartbeatCertificateJobRequest {
                admission_token_hash: "other-admission".into(),
                ..heartbeat.clone()
            },
        ),
    ] {
        assert!(
            matches!(
                repo.heartbeat_certificate_job(&invalid).await,
                Err(DataError::Conflict(_))
            ),
            "heartbeat accepted {reason}"
        );
        let invalid_completion = CompleteCertificateJobRequest {
            lease_epoch: invalid.lease_epoch,
            merge_version: invalid.merge_version,
            admission_token_hash: invalid.admission_token_hash,
            now: invalid.now,
            ..completion.clone()
        };
        assert!(
            matches!(
                repo.complete_certificate_job(&invalid_completion).await,
                Err(DataError::Conflict(_))
            ),
            "completion accepted {reason}"
        );
        assert_eq!(
            certificate_snapshot(&pool, &completion.task_id, &completion.worker_id).await,
            claimed,
            "{reason} changed the certificate row or worker slots"
        );
    }
    let wrong_source = CompleteCertificateJobRequest {
        outcome: CertificateJobOutcome::Ready(CertificateArtifact {
            source_sha256: "0".repeat(64),
            ..receipt
        }),
        ..completion.clone()
    };
    assert!(matches!(
        repo.complete_certificate_job(&wrong_source).await,
        Err(DataError::Conflict(_))
    ));

    // A lease can expire while renewal or completion waits on a row lock.
    let mut held = pool.begin_read_write().await.unwrap();
    sqlx::query("SELECT task_id FROM certificate_jobs WHERE task_id = $1 FOR UPDATE")
        .bind(&completion.task_id)
        .execute(&mut *held)
        .await
        .unwrap();
    let before_expiry = cert.lease_expires_at - 0.1;
    let late_heartbeat = HeartbeatCertificateJobRequest {
        now: before_expiry,
        ..heartbeat.clone()
    };
    let late_completion = CompleteCertificateJobRequest {
        now: before_expiry,
        ..completion.clone()
    };
    let (late_heartbeat, late_completion, ()) = tokio::join!(biased;
        repo.heartbeat_certificate_job(&late_heartbeat),
        repo.complete_certificate_job(&late_completion),
        async {
            tokio::time::sleep(Duration::from_millis(400)).await;
            held.rollback().await.unwrap();
        },
    );
    assert!(matches!(late_heartbeat, Err(DataError::Conflict(_))));
    assert!(matches!(late_completion, Err(DataError::Conflict(_))));

    for (baseline, expiry, tier) in [
        ("base1", 309.0, "heavy"),
        ("other-baseline", 900.0, "heavy"),
        ("base1", 900.0, "basic"),
    ] {
        sqlx::query(
            "UPDATE verifier_admissions SET baseline_id = $1, expires_at = $2, tier = $3
             WHERE token_hash = 'adm_ok'",
        )
        .bind(baseline)
        .bind(expiry)
        .bind(tier)
        .execute(pool.pool())
        .await
        .unwrap();
        assert!(matches!(
            repo.heartbeat_certificate_job(&heartbeat).await,
            Err(DataError::Conflict(_))
        ));
        assert!(matches!(
            repo.complete_certificate_job(&completion).await,
            Err(DataError::Conflict(_))
        ));
    }
    sqlx::query(
        "UPDATE verifier_admissions SET baseline_id = 'base1', expires_at = 900.0, tier = 'heavy'
         WHERE token_hash = 'adm_ok'",
    )
    .execute(pool.pool())
    .await
    .unwrap();

    // An unchanged epoch and matching request digest are insufficient if the
    // task was replanned or its source differs from the queued source.
    sqlx::query("UPDATE tasks SET merged_source = 'changed' WHERE task_id = $1")
        .bind(&completion.task_id)
        .execute(pool.pool())
        .await
        .unwrap();
    assert!(matches!(
        repo.heartbeat_certificate_job(&heartbeat).await,
        Err(DataError::Conflict(_))
    ));
    assert!(matches!(
        repo.complete_certificate_job(&completion).await,
        Err(DataError::Conflict(_))
    ));
    sqlx::query("UPDATE tasks SET merged_source = $1 WHERE task_id = $2")
        .bind(CERTIFICATE_SOURCE)
        .bind(&completion.task_id)
        .execute(pool.pool())
        .await
        .unwrap();
    let pending: bool = sqlx::query_scalar(
        "SELECT status = 'CLAIMED' AND artifact IS NULL
                AND artifact_sha256 IS NULL AND dependency_json IS NULL
         FROM certificate_jobs WHERE task_id = $1",
    )
    .bind(&completion.task_id)
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert!(pending);
    assert_eq!(
        certificate_snapshot(&pool, &completion.task_id, &completion.worker_id).await,
        claimed,
        "rejected requests changed the certificate row or worker slots"
    );

    let renewed_expiry = repo.heartbeat_certificate_job(&heartbeat).await.unwrap();
    let stored_expiry: f64 =
        sqlx::query_scalar("SELECT lease_expires_at FROM certificate_jobs WHERE task_id = $1")
            .bind(&completion.task_id)
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(stored_expiry, renewed_expiry);
    assert!(renewed_expiry >= heartbeat.now + heartbeat.lease_ttl_seconds);
    assert_eq!(
        certificate_snapshot(&pool, &completion.task_id, &completion.worker_id)
            .await
            .1,
        claimed.1
    );

    let completion = CompleteCertificateJobRequest {
        now: cert.lease_expires_at + 1.0,
        ..completion
    };
    repo.complete_certificate_job(&completion).await.unwrap();
    let persisted: (String, i32, String, Vec<u8>, String, String) = sqlx::query_as(
        "SELECT status, merge_version, source_sha256, artifact, artifact_sha256, dependency_json
         FROM certificate_jobs WHERE task_id = $1",
    )
    .bind(&completion.task_id)
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(persisted.0, "READY");
    assert_eq!(persisted.1, completion.merge_version);
    assert_eq!(persisted.2, SOURCE_SHA256);
    assert_eq!(persisted.3, artifact);
    assert_eq!(persisted.4, artifact_sha256);
    assert_eq!(
        serde_json::from_str::<Vec<CertificateDependency>>(&persisted.5).unwrap(),
        dependencies
    );
    let ready = certificate_snapshot(&pool, &completion.task_id, &completion.worker_id).await;
    assert_eq!(
        ready.1, 1,
        "completion must release exactly one worker slot"
    );
    assert!(matches!(
        repo.complete_certificate_job(&completion).await,
        Err(DataError::Conflict(_))
    ));
    assert_eq!(
        certificate_snapshot(&pool, &completion.task_id, &completion.worker_id).await,
        ready,
        "a repeated receipt changed the ready certificate or worker slots"
    );

    repo.complete_module_build_job(&CompleteModuleBuildJobRequest {
        build_key: build.build_key,
        worker_id: "worker-0".into(),
        lease_epoch: build.lease_epoch,
        ok: true,
        diagnostic: String::new(),
        now: 310.0,
    })
    .await
    .unwrap();

    let w0_active_after: i32 =
        sqlx::query_scalar("SELECT active_jobs FROM verifier_workers WHERE worker_id = 'worker-0'")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(w0_active_after, 0);

    sqlx::query(
        "UPDATE verifier_workers SET selfcheck_interval = NULL WHERE worker_id = 'worker-0'",
    )
    .execute(pool.pool())
    .await
    .unwrap();

    // 5. Single-active LeaseReclaimer leader election + PG triggers (`clear_participant_budget` & slot release).
    {
        let mut tx = pool.begin_read_write().await.unwrap();
        sqlx::query(
            "UPDATE nodes
             SET status = 'LEASED', claimed_by = 'ada:1', lease_epoch = 3,
                 lease_expires_at = 400.0, initial_activity_deadline_at = 400.0,
                 verify_attempts_used = 2
             WHERE node_id = 'n1'",
        )
        .execute(&mut *tx)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO contribution_sessions(task_id, node_id, lease_epoch, agent_id, member_key, started_at, last_activity_at, outcome)
             VALUES ('t1', 'n1', 3, 'ada:1', 'ada', 350.0, 360.0, 'ACTIVE')",
        )
        .execute(&mut *tx)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO verification_jobs(job_id, kind, backend, status, source, created_at, worker_id, lease_epoch, lease_expires_at, attempts, max_attempts)
             VALUES ('vj_exp_retry', 'L1', 'lean', 'CLAIMED', 'src', 300.0, 'worker-1', 1, 400.0, 1, 3),
                    ('vj_exp_done', 'L1', 'lean', 'CLAIMED', 'src', 300.0, 'worker-1', 3, 400.0, 3, 3)",
        )
        .execute(&mut *tx)
        .await
        .unwrap();
        sqlx::query("UPDATE verifier_workers SET active_jobs = 2 WHERE worker_id = 'worker-1'")
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
    }

    // Hold the schema advisory lock on a separate transaction to simulate another active Host leader.
    let mut blocker = pool.begin_read_write().await.unwrap();
    let held: bool =
        sqlx::query_scalar("SELECT pg_try_advisory_xact_lock(hashtext(current_schema()))")
            .fetch_one(&mut *blocker)
            .await
            .unwrap();
    assert!(held);

    let standby = repo.reclaim_if_leader(500.0).await.unwrap();
    assert!(!standby.acquired_lock);
    assert_eq!(standby.total_reclaimed(), 0);
    blocker.rollback().await.unwrap();

    // Now this replica wins the advisory lock and reclaims everything cleanly.
    let leader = repo.reclaim_if_leader(500.0).await.unwrap();
    assert!(leader.acquired_lock);
    assert_eq!(leader.expired_nodes, 1);
    assert_eq!(leader.retried_verification_jobs, 1);
    assert_eq!(leader.expired_verification_jobs, 1);

    // Verify `clear_participant_budget` trigger cleared budget columns and session recorded initial inactivity.
    let node_row = sqlx::query(
        "SELECT status, initial_activity_deadline_at, verify_attempts_used FROM nodes WHERE node_id = 'n1'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(node_row.get::<String, _>("status"), "OPEN");
    assert_eq!(
        node_row.get::<Option<f64>, _>("initial_activity_deadline_at"),
        None
    );
    assert_eq!(node_row.get::<i32, _>("verify_attempts_used"), 0);

    let session_outcome: String = sqlx::query_scalar(
        "SELECT outcome FROM contribution_sessions WHERE node_id = 'n1' AND lease_epoch = 3",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(session_outcome, "EXPIRED_INITIAL_INACTIVITY");

    let w1_active_after: i32 =
        sqlx::query_scalar("SELECT active_jobs FROM verifier_workers WHERE worker_id = 'worker-1'")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(
        w1_active_after, 0,
        "reclaimed CLAIMED jobs must release worker slots via PG trigger"
    );

    pool.close().await;
}

async fn exercise_db_load(dsn: &str) {
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(dsn))
        .await
        .unwrap();
    let sentinel_schema = format!("pm_bench_keep_{}", std::process::id());
    sqlx::query(&format!(
        "DROP SCHEMA IF EXISTS \"{sentinel_schema}\" CASCADE"
    ))
    .execute(admin.pool())
    .await
    .unwrap();
    sqlx::query(&format!("CREATE SCHEMA \"{sentinel_schema}\""))
        .execute(admin.pool())
        .await
        .unwrap();
    sqlx::query(&format!(
        "CREATE TABLE \"{sentinel_schema}\".sentinel(v INT NOT NULL)"
    ))
    .execute(admin.pool())
    .await
    .unwrap();
    sqlx::query(&format!(
        "INSERT INTO \"{sentinel_schema}\".sentinel(v) VALUES (42)"
    ))
    .execute(admin.pool())
    .await
    .unwrap();

    // Existing pm_bench_* schema MUST be rejected without touching its data.
    let mut existing_cfg = DbLoadConfig::new(dsn);
    existing_cfg.schema = Some(sentinel_schema.clone());
    existing_cfg.workers = 2;
    existing_cfg.ops_per_worker = 2;
    assert!(matches!(
        run_db_load(&existing_cfg).await,
        Err(DataError::Conflict(_))
    ));
    let preserved: i32 = sqlx::query_scalar(&format!(
        "SELECT v FROM \"{sentinel_schema}\".sentinel LIMIT 1"
    ))
    .fetch_one(admin.pool())
    .await
    .unwrap();
    assert_eq!(preserved, 42);
    sqlx::query(&format!(
        "DROP SCHEMA IF EXISTS \"{sentinel_schema}\" CASCADE"
    ))
    .execute(admin.pool())
    .await
    .unwrap();

    // Fresh pm_bench_* schema runs all 4 concurrent workloads and cleans up automatically.
    let mut cfg = DbLoadConfig::new(dsn);
    cfg.workers = 4;
    cfg.ops_per_worker = 10;
    cfg.workloads = DbLoadWorkload::all();
    let report = run_db_load(&cfg).await.unwrap();
    assert!(report.schema.starts_with("pm_bench_"));
    assert_eq!(report.workloads.len(), 4);
    for w in &report.workloads {
        assert_eq!(w.ops, 40, "workload {} ops mismatch", w.name);
        assert_eq!(
            w.errors, 0,
            "workload {} errors: {:?}",
            w.name, w.error_breakdown
        );
        assert!(w.qps > 0.0);
        eprintln!(
            "db-load {:12} ops={} qps={:.1} p50={:.2}ms p95={:.2}ms p99={:.2}ms max={:.2}ms",
            w.name, w.ops, w.qps, w.p50_ms, w.p95_ms, w.p99_ms, w.max_ms
        );
    }

    // Confirm disposable benchmark schema was dropped.
    let leftover: Option<i32> =
        sqlx::query_scalar("SELECT 1 FROM information_schema.schemata WHERE schema_name = $1")
            .bind(&report.schema)
            .fetch_optional(admin.pool())
            .await
            .unwrap();
    assert!(leftover.is_none(), "benchmark schema should be cleaned up");
    admin.close().await;
}

#[tokio::test]
async fn postgres_phase2_queue_and_bench_contract() {
    let Ok(dsn) = env::var("PROOFMESH_DATABASE_URL") else {
        if env::var("PROOFMESH_REQUIRE_PG_TEST").as_deref() == Ok("1") {
            panic!("PROOFMESH_REQUIRE_PG_TEST=1 requires PROOFMESH_DATABASE_URL");
        }
        eprintln!("Skipping PostgreSQL Phase 2 contract (PROOFMESH_DATABASE_URL unset)");
        return;
    };

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let schema = format!("pm_q2_{}_{}", std::process::id(), nanos % 1_000_000_000);
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
        .await
        .unwrap();
    sqlx::query(&format!("CREATE SCHEMA \"{schema}\""))
        .execute(admin.pool())
        .await
        .unwrap();

    let dsn_for_task = dsn.clone();
    let schema_for_task = schema.clone();
    let local = tokio::task::LocalSet::new();
    let result = local
        .run_until(local.spawn_local(async move {
            bootstrap::migrate(&PgPoolConfig::new(&dsn_for_task).with_schema(&schema_for_task))
                .await;
            exercise_pg_phase2(&dsn_for_task, &schema_for_task).await;
            exercise_db_load(&dsn_for_task).await;
            eprintln!(
            "Verified PostgreSQL 16 Phase 2 queue, NOTIFY, reclaim, and db-load ({schema_for_task})"
        );
        }))
        .await;

    sqlx::query(&format!("DROP SCHEMA IF EXISTS \"{schema}\" CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
    admin.close().await;
    result.unwrap();
}

#[tokio::test]
async fn postgres_claim_respects_trust_tier() {
    let Ok(dsn) = env::var("PROOFMESH_DATABASE_URL") else {
        if env::var("PROOFMESH_REQUIRE_PG_TEST").as_deref() == Ok("1") {
            panic!("PROOFMESH_REQUIRE_PG_TEST=1 requires PROOFMESH_DATABASE_URL");
        }
        eprintln!("Skipping trust-tier claim contract (PROOFMESH_DATABASE_URL unset)");
        return;
    };

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let schema = format!("pm_tt_{}_{}", std::process::id(), nanos % 1_000_000_000);
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
        .await
        .unwrap();
    sqlx::query(&format!("CREATE SCHEMA \"{schema}\""))
        .execute(admin.pool())
        .await
        .unwrap();

    let dsn_for_task = dsn.clone();
    let schema_for_task = schema.clone();
    let local = tokio::task::LocalSet::new();
    let result = local
        .run_until(local.spawn_local(async move {
            bootstrap::migrate(&PgPoolConfig::new(&dsn_for_task).with_schema(&schema_for_task))
                .await;
            exercise_trust_tier_claim(&dsn_for_task, &schema_for_task).await;
            eprintln!("Verified trust-tier claim gating ({schema_for_task})");
        }))
        .await;

    sqlx::query(&format!("DROP SCHEMA IF EXISTS \"{schema}\" CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
    admin.close().await;
    result.unwrap();
}

#[tokio::test]
async fn postgres_claim_respects_worker_capacity_under_contention() {
    let Ok(dsn) = env::var("PROOFMESH_DATABASE_URL") else {
        if env::var("PROOFMESH_REQUIRE_PG_TEST").as_deref() == Ok("1") {
            panic!("PROOFMESH_REQUIRE_PG_TEST=1 requires PROOFMESH_DATABASE_URL");
        }
        eprintln!("Skipping worker-capacity claim contract (PROOFMESH_DATABASE_URL unset)");
        return;
    };

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let schema = format!("pm_cap_{}_{}", std::process::id(), nanos % 1_000_000_000);
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
        .await
        .unwrap();
    sqlx::query(&format!("CREATE SCHEMA \"{schema}\""))
        .execute(admin.pool())
        .await
        .unwrap();

    let dsn_for_task = dsn.clone();
    let schema_for_task = schema.clone();
    let local = tokio::task::LocalSet::new();
    let result = local.run_until(local.spawn_local(async move {
        bootstrap::migrate(&PgPoolConfig::new(&dsn_for_task).with_schema(&schema_for_task)).await;
        let pool = PgPoolHandle::connect(&PgPoolConfig {
            max_connections: 4,
            acquire_timeout: Duration::from_secs(10),
            statement_timeout: Some(Duration::from_secs(15)),
            ..PgPoolConfig::new(&dsn_for_task).with_schema(&schema_for_task)
        })
        .await
        .unwrap();
        let repo = PgRepositories::new(pool.clone())
            .with_notify_channel(queue_channel_for_schema(Some(&schema_for_task)));

        sqlx::query(
            "INSERT INTO verifier_workers(worker_id, trusted, member_id, backend, max_concurrency, last_heartbeat_at)
             VALUES ('worker-cap', 1, 'ada', 'lean', 1, 100.0)",
        )
        .execute(pool.pool())
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO verification_jobs(job_id, kind, backend, status, source, created_at)
             VALUES ('job-cap-1', 'L1', 'lean', 'QUEUED', 'first', 100.0),
                    ('job-cap-2', 'L1', 'lean', 'QUEUED', 'second', 101.0)",
        )
        .execute(pool.pool())
        .await
        .unwrap();
        let mut req = ClaimVerificationJobRequest {
            caller_trusted: true,
            worker_id: "worker-cap".into(),
            worker_member_id: Some("ada".into()),
            backend: "lean".into(),
            kinds: vec!["L1".into()],
            lease_ttl_seconds: 60.0,
            now: 200.0,
            ..Default::default()
        };
        let (first, second) = tokio::join!(
            repo.claim_verification_job(&req),
            repo.claim_verification_job(&req),
        );
        assert_ne!(first.unwrap().is_some(), second.unwrap().is_some());
        let (active_jobs, claimed_jobs, queued_jobs): (i32, i64, i64) = sqlx::query_as(
            "SELECT w.active_jobs,
                    (SELECT count(*) FROM verification_jobs WHERE status = 'CLAIMED'),
                    (SELECT count(*) FROM verification_jobs WHERE status = 'QUEUED')
             FROM verifier_workers w WHERE w.worker_id = 'worker-cap'",
        )
        .fetch_one(pool.pool())
        .await
        .unwrap();
        assert_eq!((active_jobs, claimed_jobs, queued_jobs), (1, 1, 1));

        // A delayed heartbeat can report zero after a claim committed.
        sqlx::query("UPDATE verifier_workers SET active_jobs = 0 WHERE worker_id = 'worker-cap'")
            .execute(pool.pool())
            .await
            .unwrap();
        req.now = 259.0;
        assert!(repo.claim_verification_job(&req).await.unwrap().is_none());
        req.now = 260.0;
        assert!(repo.claim_verification_job(&req).await.unwrap().is_some());
        pool.close().await;
    })).await;

    sqlx::query(&format!("DROP SCHEMA IF EXISTS \"{schema}\" CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
    admin.close().await;
    result.unwrap();
}

async fn exercise_trust_tier_claim(dsn: &str, schema: &str) {
    let pool = PgPoolHandle::connect(&PgPoolConfig {
        max_connections: 4,
        acquire_timeout: Duration::from_secs(10),
        statement_timeout: Some(Duration::from_secs(15)),
        ..PgPoolConfig::new(dsn).with_schema(schema)
    })
    .await
    .unwrap();
    let channel = queue_channel_for_schema(Some(schema));
    let repo = PgRepositories::new(pool.clone()).with_notify_channel(channel.clone());

    {
        let mut tx = pool.begin_read_write().await.unwrap();
        sqlx::query(
            "INSERT INTO tasks(task_id, module_name, frozen_statement, imports, backend)
             VALUES ('t-tt', 'Demo.TrustTier', 'True', '[]', 'lean')",
        )
        .execute(&mut *tx)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO nodes(task_id, node_id, status, statement, imports)
             VALUES ('t-tt', 'n-tt', 'OPEN', 'True', '[]')",
        )
        .execute(&mut *tx)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO verifier_workers(worker_id, trusted, member_id, backend, max_concurrency, last_heartbeat_at)
             VALUES ('w-trusted', 1, 'ada', 'lean', 8, 100.0),
                    ('w-draft', 0, 'bob', 'lean', 8, 100.0)",
        )
        .execute(&mut *tx)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO verification_jobs(job_id, kind, backend, status, source, created_at,
             priority, task_id, node_id, allowed_imports, audit_target, trust_tier)
             VALUES ('vj-auth', 'L1', 'lean', 'QUEUED', 'theorem x : True := trivial', 100.0,
                     5, 't-tt', 'n-tt', '[\"Init\"]', 'x', 'AUTHORITATIVE'),
                    ('vj-draft', 'L1', 'lean', 'QUEUED', 'theorem y : True := trivial', 99.0,
                     5, 't-tt', 'n-tt', '[\"Init\"]', 'y', 'DRAFT')",
        )
        .execute(&mut *tx)
        .await
        .unwrap();
        tx.commit().await.unwrap();
    }

    let mut participant = ClaimVerificationJobRequest {
        worker_id: "w-draft".into(),
        worker_member_id: Some("bob".into()),
        backend: "lean".into(),
        only_own: true,
        drafts_only: true,
        lease_ttl_seconds: 60.0,
        now: 200.0,
        ..Default::default()
    };
    sqlx::query(
        "UPDATE verification_jobs SET preferred_member_id='ada', submission_member_id='ada',
                 submission_operation='verify_draft' WHERE job_id='vj-draft'",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    assert!(repo
        .claim_verification_job(&participant)
        .await
        .unwrap()
        .is_none());
    participant.only_own = false;
    participant.participant_shared_drafts = true;
    assert!(repo
        .claim_verification_job(&participant)
        .await
        .unwrap()
        .is_none());
    sqlx::query(
        "UPDATE verifier_workers SET selfcheck_interval=60, capabilities=$1, selfcheck_state=$2
                 WHERE worker_id='w-draft'",
    )
    .bind(serde_json::json!({"participant_shared_drafts":true,"only_own":false}).to_string())
    .bind(
        serde_json::json!({"L1":{"ok":true,"due_at":300},"L1_MATHLIB":{"ok":true,"due_at":210}})
            .to_string(),
    )
    .execute(pool.pool())
    .await
    .unwrap();
    participant.now = 211.0;
    assert!(repo
        .claim_verification_job(&participant)
        .await
        .unwrap()
        .is_none());
    participant.now = 200.0;
    sqlx::query("UPDATE tasks SET dispatch_enabled=0 WHERE task_id='t-tt'")
        .execute(pool.pool())
        .await
        .unwrap();
    assert!(repo
        .claim_verification_job(&participant)
        .await
        .unwrap()
        .is_none());
    sqlx::query("UPDATE tasks SET dispatch_enabled=1 WHERE task_id='t-tt'")
        .execute(pool.pool())
        .await
        .unwrap();
    assert_eq!(
        repo.claim_verification_job(&participant)
            .await
            .unwrap()
            .unwrap()
            .job_id,
        "vj-draft"
    );
    assert!(repo
        .claim_verification_job(&participant)
        .await
        .unwrap()
        .is_none());
    sqlx::query(
        "INSERT INTO verification_jobs(job_id,kind,backend,source,created_at,trust_tier)
                 VALUES('vj-own','L1','lean','example : True := trivial',100.0,'DRAFT')",
    )
    .execute(pool.pool())
    .await
    .unwrap();

    // Untrusted worker: only the DRAFT-tier job is claimable.
    let draft = repo
        .claim_verification_job(&ClaimVerificationJobRequest {
            caller_trusted: true,
            worker_id: "w-draft".into(),
            worker_member_id: Some("bob".into()),
            backend: "lean".into(),
            lease_ttl_seconds: 60.0,
            now: 200.0,
            ..Default::default()
        })
        .await
        .unwrap()
        .expect("untrusted worker must still claim DRAFT-tier jobs");
    assert_eq!(draft.job_id, "vj-own");
    assert!(
        repo.claim_verification_job(&ClaimVerificationJobRequest {
            caller_trusted: true,
            worker_id: "w-draft".into(),
            worker_member_id: Some("bob".into()),
            backend: "lean".into(),
            lease_ttl_seconds: 60.0,
            now: 200.0,
            ..Default::default()
        })
        .await
        .unwrap()
        .is_none(),
        "untrusted worker must not claim AUTHORITATIVE-tier jobs"
    );

    // Trusted worker: the AUTHORITATIVE job remains claimable.
    let auth = repo
        .claim_verification_job(&ClaimVerificationJobRequest {
            caller_trusted: true,
            worker_id: "w-trusted".into(),
            worker_member_id: Some("ada".into()),
            backend: "lean".into(),
            lease_ttl_seconds: 60.0,
            now: 200.0,
            ..Default::default()
        })
        .await
        .unwrap()
        .expect("trusted worker must claim AUTHORITATIVE-tier jobs");
    assert_eq!(auth.job_id, "vj-auth");
    pool.close().await;
}

#[tokio::test]
async fn postgres_claim_matches_worker_required_imports() {
    let Ok(dsn) = env::var("PROOFMESH_DATABASE_URL") else {
        if env::var("PROOFMESH_REQUIRE_PG_TEST").as_deref() == Ok("1") {
            panic!("PROOFMESH_REQUIRE_PG_TEST=1 requires PROOFMESH_DATABASE_URL");
        }
        eprintln!("Skipping required_imports claim contract (PROOFMESH_DATABASE_URL unset)");
        return;
    };

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let schema = format!("pm_reqimp_{}_{}", std::process::id(), nanos % 1_000_000_000);
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
        .await
        .unwrap();
    sqlx::query(&format!("CREATE SCHEMA \"{schema}\""))
        .execute(admin.pool())
        .await
        .unwrap();

    let dsn_for_task = dsn.clone();
    let schema_for_task = schema.clone();
    let local = tokio::task::LocalSet::new();
    let result = local
        .run_until(local.spawn_local(async move {
            bootstrap::migrate(&PgPoolConfig::new(&dsn_for_task).with_schema(&schema_for_task))
                .await;
            let pool = PgPoolHandle::connect(&PgPoolConfig {
                max_connections: 4,
                acquire_timeout: Duration::from_secs(10),
                statement_timeout: Some(Duration::from_secs(15)),
                ..PgPoolConfig::new(&dsn_for_task).with_schema(&schema_for_task)
            })
            .await
            .unwrap();
            let repo = PgRepositories::new(pool.clone())
                .with_notify_channel(queue_channel_for_schema(Some(&schema_for_task)));

            let main_build = format!("Main@{}", "ab".repeat(32));
            let wrong_build = format!("Main@{}", "cd".repeat(32));
            for (wid, backend, caps) in [
                ("w-no-mods", "lean", serde_json::json!({})),
                (
                    "w-mathlib-only",
                    "lean",
                    serde_json::json!({
                        "modules": ["Batteries"],
                        "module_builds": [],
                        "l2_modules": ["Batteries"],
                        "l2_module_builds": []
                    }),
                ),
                (
                    "w-l1-main",
                    "lean",
                    serde_json::json!({
                        "modules": ["Main", "Statements"],
                        "module_builds": [main_build],
                        "l2_modules": ["Batteries"],
                        "l2_module_builds": []
                    }),
                ),
                (
                    "w-l2-main",
                    "lean",
                    serde_json::json!({
                        "modules": ["Main"],
                        "module_builds": [],
                        "l2_modules": ["Main"],
                        "l2_module_builds": [main_build]
                    }),
                ),
                (
                    "w-mock-static",
                    "mock",
                    serde_json::json!({"mock_static_imports": true}),
                ),
            ] {
                sqlx::query(
                    "INSERT INTO verifier_workers(worker_id, trusted, member_id, backend, max_concurrency, capabilities, last_heartbeat_at)
                     VALUES ($1, 1, 'ada', $2, 4, $3, 100.0)",
                )
                .bind(wid)
                .bind(backend)
                .bind(caps.to_string())
                .execute(pool.pool())
                .await
                .unwrap();
            }

            for (jid, kind, backend, prio, req_imports) in [
                ("j-main", "L1", "lean", 100, serde_json::json!(["Main"])),
                (
                    "j-pinned-ok",
                    "L1",
                    "lean",
                    90,
                    serde_json::json!([main_build]),
                ),
                (
                    "j-pinned-bad",
                    "L1",
                    "lean",
                    85,
                    serde_json::json!([wrong_build]),
                ),
                (
                    "j-l2-main",
                    "L2",
                    "lean",
                    80,
                    serde_json::json!(["Main", main_build]),
                ),
                ("j-plain", "L1", "lean", 10, serde_json::json!([])),
                (
                    "j-mock-main",
                    "L1",
                    "mock",
                    50,
                    serde_json::json!(["Main"]),
                ),
            ] {
                sqlx::query(
                    "INSERT INTO verification_jobs(job_id, kind, backend, status, source, created_at, priority, required_imports)
                     VALUES ($1, $2, $3, 'QUEUED', 'example : True := trivial', 100.0, $4, $5)",
                )
                .bind(jid)
                .bind(kind)
                .bind(backend)
                .bind(prio)
                .bind(req_imports.to_string())
                .execute(pool.pool())
                .await
                .unwrap();
            }

            let claim = |wid: &str, backend: &str, kind: &str| ClaimVerificationJobRequest {
                caller_trusted: true,
                worker_id: wid.into(),
                worker_member_id: Some("ada".into()),
                backend: backend.into(),
                kinds: vec![kind.into()],
                lease_ttl_seconds: 60.0,
                now: 200.0,
                ..Default::default()
            };

            // Worker lacking Main skips Main/pinned jobs and claims the plain job.
            let c = repo
                .claim_verification_job(&claim("w-mathlib-only", "lean", "L1"))
                .await
                .unwrap()
                .expect("worker lacking Main must still claim required_imports=[]");
            assert_eq!(c.job_id, "j-plain");

            // Worker with no `modules` key cannot claim remaining non-empty required_imports.
            assert!(repo
                .claim_verification_job(&claim("w-no-mods", "lean", "L1"))
                .await
                .unwrap()
                .is_none());

            // Worker with L1 Main + build claims j-main and j-pinned-ok, skips j-pinned-bad & L2.
            assert_eq!(
                repo.claim_verification_job(&claim("w-l1-main", "lean", "L1"))
                    .await
                    .unwrap()
                    .unwrap()
                    .job_id,
                "j-main"
            );
            assert_eq!(
                repo.claim_verification_job(&claim("w-l1-main", "lean", "L1"))
                    .await
                    .unwrap()
                    .unwrap()
                    .job_id,
                "j-pinned-ok"
            );
            assert!(repo
                .claim_verification_job(&claim("w-l1-main", "lean", "L1"))
                .await
                .unwrap()
                .is_none());
            assert!(repo
                .claim_verification_job(&claim("w-l1-main", "lean", "L2"))
                .await
                .unwrap()
                .is_none());

            // L2 worker with l2_modules + l2_module_builds claims j-l2-main.
            assert_eq!(
                repo.claim_verification_job(&claim("w-l2-main", "lean", "L2"))
                    .await
                    .unwrap()
                    .unwrap()
                    .job_id,
                "j-l2-main"
            );

            // Mock worker with mock_static_imports=true claims mock job with required_imports.
            assert_eq!(
                repo.claim_verification_job(&claim("w-mock-static", "mock", "L1"))
                    .await
                    .unwrap()
                    .unwrap()
                    .job_id,
                "j-mock-main"
            );
            pool.close().await;
        }))
        .await;

    sqlx::query(&format!("DROP SCHEMA IF EXISTS \"{schema}\" CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
    admin.close().await;
    result.unwrap();
}

#[tokio::test]
async fn postgres_verification_lease_writeback_revalidates_admission_and_trust() {
    let Ok(dsn) = env::var("PROOFMESH_DATABASE_URL") else {
        if env::var("PROOFMESH_REQUIRE_PG_TEST").as_deref() == Ok("1") {
            panic!("PROOFMESH_REQUIRE_PG_TEST=1 requires PROOFMESH_DATABASE_URL");
        }
        eprintln!("Skipping verification lease fence contract (PROOFMESH_DATABASE_URL unset)");
        return;
    };
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let schema = format!("pm_lease_{}_{}", std::process::id(), nanos % 1_000_000_000);
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
        .await
        .unwrap();
    sqlx::query(&format!("CREATE SCHEMA \"{schema}\""))
        .execute(admin.pool())
        .await
        .unwrap();
    let dsn_for_task = dsn.clone();
    let schema_for_task = schema.clone();
    let local = tokio::task::LocalSet::new();
    let result = local
        .run_until(local.spawn_local(async move {
            bootstrap::migrate(&PgPoolConfig::new(&dsn_for_task).with_schema(&schema_for_task))
                .await;
            exercise_verification_lease_fence(&dsn_for_task, &schema_for_task).await;
        }))
        .await;
    sqlx::query(&format!("DROP SCHEMA IF EXISTS \"{schema}\" CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
    admin.close().await;
    result.unwrap();
}

async fn exercise_verification_lease_fence(dsn: &str, schema: &str) {
    let pool = PgPoolHandle::connect(&PgPoolConfig {
        max_connections: 4,
        acquire_timeout: Duration::from_secs(10),
        statement_timeout: Some(Duration::from_secs(15)),
        ..PgPoolConfig::new(dsn).with_schema(schema)
    })
    .await
    .unwrap();
    let repo = PgRepositories::new(pool.clone())
        .with_notify_channel(queue_channel_for_schema(Some(schema)));
    sqlx::query(
        "INSERT INTO verifier_workers(worker_id,trusted,member_id,backend,worker_version,
             max_concurrency,last_heartbeat_at)
         VALUES ('w-fence',1,'alice','lean','2.14.0',4,100.0)",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO verification_jobs(job_id,kind,backend,status,source,created_at,
             worker_id,worker_member_id,worker_admission,lease_epoch,lease_expires_at,
             attempts,max_attempts,started_at,baseline_id,required_profile,trust_tier)
         VALUES ('vj-fence','L1','lean','CLAIMED','s',100.0,
             'w-fence','alice','adm-fence',1,500.0,1,3,100.0,'base-1','heavy','AUTHORITATIVE')",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO verifier_admissions(token_hash,member_id,worker_id,tier,baseline_id,expires_at)
         VALUES ('adm-fence','alice','w-fence','heavy','base-1',400.0)",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO verification_attempts(job_id,epoch,worker_id,member_id,wait_seconds,retry)
         VALUES ('vj-fence',1,'w-fence','alice',0.0,0)",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let heartbeat = HeartbeatJobRequest {
        job_id: "vj-fence".into(),
        worker_id: "w-fence".into(),
        lease_epoch: 1,
        lease_ttl_seconds: 60.0,
        now: 200.0,
    };
    let complete = CompleteVerificationJobRequest {
        job_id: "vj-fence".into(),
        worker_id: "w-fence".into(),
        lease_epoch: 1,
        terminal_status: VerificationTerminalStatus::Done,
        result_json: Some("{}".into()),
        completion_digest: None,
        execution_class: None,
        retryable: Some(true),
        counts_toward_job_outcome: Some(true),
        now: 201.0,
    };
    repo.heartbeat_verification_job(&heartbeat).await.unwrap();

    for (mutation, restore) in [
        (
            "UPDATE verifier_admissions SET expires_at=150.0 WHERE token_hash='adm-fence'",
            "UPDATE verifier_admissions SET expires_at=400.0 WHERE token_hash='adm-fence'",
        ),
        (
            "UPDATE verifier_admissions SET baseline_id='base-2' WHERE token_hash='adm-fence'",
            "UPDATE verifier_admissions SET baseline_id='base-1' WHERE token_hash='adm-fence'",
        ),
        (
            "UPDATE verifier_admissions SET tier='basic' WHERE token_hash='adm-fence'",
            "UPDATE verifier_admissions SET tier='heavy' WHERE token_hash='adm-fence'",
        ),
        (
            "UPDATE verifier_workers SET member_id='bob' WHERE worker_id='w-fence'",
            "UPDATE verifier_workers SET member_id='alice' WHERE worker_id='w-fence'",
        ),
        (
            "UPDATE verifier_workers SET trusted=0 WHERE worker_id='w-fence'",
            "UPDATE verifier_workers SET trusted=1 WHERE worker_id='w-fence'",
        ),
    ] {
        sqlx::query(mutation).execute(pool.pool()).await.unwrap();
        assert!(
            matches!(
                repo.heartbeat_verification_job(&heartbeat).await,
                Err(DataError::Conflict(_))
            ),
            "heartbeat must reject after {mutation}"
        );
        assert!(
            matches!(
                repo.complete_verification_job(&complete).await,
                Err(DataError::Conflict(_))
            ),
            "complete must reject after {mutation}"
        );
        sqlx::query(restore).execute(pool.pool()).await.unwrap();
    }
    let status: String =
        sqlx::query_scalar("SELECT status FROM verification_jobs WHERE job_id='vj-fence'")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(status, "CLAIMED");
    repo.heartbeat_verification_job(&heartbeat).await.unwrap();
    repo.complete_verification_job(&complete).await.unwrap();
    let status: String =
        sqlx::query_scalar("SELECT status FROM verification_jobs WHERE job_id='vj-fence'")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(status, "DONE");

    // Claim-time admission baseline/tier filters are applied in SQL as well.
    sqlx::query(
        "INSERT INTO verification_jobs(job_id,kind,backend,source,created_at,priority,
             baseline_id,required_profile,trust_tier,seq)
         VALUES ('vj-other-base','L1','lean','s',250.0,30,'base-2','basic','DRAFT',10),
                ('vj-heavy','L1','lean','s',250.0,20,'base-1','heavy','DRAFT',11),
                ('vj-ok','L1','lean','s',250.0,10,'base-1','basic','DRAFT',12)",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let claim = |baseline: Option<&str>, tier: Option<&str>| ClaimVerificationJobRequest {
        caller_trusted: true,
        worker_id: "w-fence".into(),
        worker_member_id: Some("alice".into()),
        backend: "lean".into(),
        kinds: vec!["L1".into()],
        worker_admission: Some("adm-fence".into()),
        worker_baseline_id: baseline.map(str::to_owned),
        worker_admission_tier: tier.map(str::to_owned),
        lease_ttl_seconds: 60.0,
        now: 300.0,
        ..Default::default()
    };
    // The claim transaction reads the effective grant tier from the database,
    // so the downgraded grant can only claim the basic baseline job.
    sqlx::query(
        "UPDATE verifier_admissions SET tier='basic', baseline_id='base-1'
         WHERE token_hash='adm-fence'",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let basic = repo
        .claim_verification_job(&claim(Some("base-1"), Some("basic")))
        .await
        .unwrap()
        .expect("basic admission claims basic baseline job");
    assert_eq!(basic.job_id, "vj-ok");
    sqlx::query("UPDATE verifier_admissions SET tier='heavy' WHERE token_hash='adm-fence'")
        .execute(pool.pool())
        .await
        .unwrap();
    let heavy = repo
        .claim_verification_job(&claim(Some("base-1"), Some("heavy")))
        .await
        .unwrap()
        .expect("heavy admission claims heavy baseline job");
    assert_eq!(heavy.job_id, "vj-heavy");

    // Two-connection revocation race: while a trust revocation is uncommitted,
    // completion must wait on the worker authorization row, then reject after
    // the revocation commits instead of writing DONE from a stale snapshot.
    sqlx::query(
        "INSERT INTO verification_jobs(job_id,kind,backend,status,source,created_at,
             worker_id,worker_member_id,worker_admission,lease_epoch,lease_expires_at,
             attempts,max_attempts,started_at,baseline_id,required_profile,trust_tier)
         VALUES ('vj-concurrent','L1','lean','CLAIMED','s',300.0,
             'w-fence','alice','adm-fence',1,700.0,1,3,300.0,'base-1','heavy','AUTHORITATIVE')",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO verification_attempts(job_id,epoch,worker_id,member_id,wait_seconds,retry)
         VALUES ('vj-concurrent',1,'w-fence','alice',0.0,0)",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let concurrent = CompleteVerificationJobRequest {
        job_id: "vj-concurrent".into(),
        worker_id: "w-fence".into(),
        lease_epoch: 1,
        terminal_status: VerificationTerminalStatus::Done,
        result_json: Some("{}".into()),
        completion_digest: None,
        execution_class: None,
        retryable: Some(true),
        counts_toward_job_outcome: Some(true),
        now: 350.0,
    };
    let mut blocker = pool.begin_read_write().await.unwrap();
    sqlx::query("UPDATE verifier_workers SET trusted=0 WHERE worker_id='w-fence'")
        .execute(&mut *blocker)
        .await
        .unwrap();
    let release = async move {
        tokio::time::sleep(Duration::from_millis(200)).await;
        blocker.commit().await.unwrap();
    };
    let (result, ()) = tokio::join!(repo.complete_verification_job(&concurrent), release);
    assert!(
        matches!(result, Err(DataError::Conflict(_))),
        "completion must reject after the concurrent revocation commits: {result:?}"
    );
    let status: String =
        sqlx::query_scalar("SELECT status FROM verification_jobs WHERE job_id='vj-concurrent'")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(status, "CLAIMED");
    sqlx::query("UPDATE verifier_workers SET trusted=1 WHERE worker_id='w-fence'")
        .execute(pool.pool())
        .await
        .unwrap();
    repo.complete_verification_job(&concurrent).await.unwrap();
    let status: String =
        sqlx::query_scalar("SELECT status FROM verification_jobs WHERE job_id='vj-concurrent'")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(status, "DONE");
}

#[tokio::test]
async fn postgres_claim_and_replay_revalidate_transactional_admission_and_trust() {
    let Ok(dsn) = env::var("PROOFMESH_DATABASE_URL") else {
        if env::var("PROOFMESH_REQUIRE_PG_TEST").as_deref() == Ok("1") {
            panic!("PROOFMESH_REQUIRE_PG_TEST=1 requires PROOFMESH_DATABASE_URL");
        }
        eprintln!("Skipping claim replay scope contract (PROOFMESH_DATABASE_URL unset)");
        return;
    };
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let schema = format!(
        "pm_replayscope_{}_{}",
        std::process::id(),
        nanos % 1_000_000_000
    );
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
        .await
        .unwrap();
    sqlx::query(&format!("CREATE SCHEMA \"{schema}\""))
        .execute(admin.pool())
        .await
        .unwrap();
    let dsn_for_task = dsn.clone();
    let schema_for_task = schema.clone();
    let local = tokio::task::LocalSet::new();
    let result = local
        .run_until(local.spawn_local(async move {
            bootstrap::migrate(&PgPoolConfig::new(&dsn_for_task).with_schema(&schema_for_task))
                .await;
            let pool = PgPoolHandle::connect(&PgPoolConfig {
                max_connections: 4,
                acquire_timeout: Duration::from_secs(10),
                statement_timeout: Some(Duration::from_secs(15)),
                ..PgPoolConfig::new(&dsn_for_task).with_schema(&schema_for_task)
            })
            .await
            .unwrap();
            let repo = PgRepositories::new(pool.clone())
                .with_notify_channel(queue_channel_for_schema(Some(&schema_for_task)));
            sqlx::query(
                "INSERT INTO verifier_workers(worker_id, trusted, member_id, backend, max_concurrency, last_heartbeat_at)
                 VALUES ('w-scope-replay', 1, 'ada', 'lean', 2, 100.0)",
            )
            .execute(pool.pool())
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO verifier_admissions(token_hash,member_id,worker_id,tier,baseline_id,expires_at)
                 VALUES ('adm-scope','ada','w-scope-replay','heavy','base-a',900.0)",
            )
            .execute(pool.pool())
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO verification_jobs(job_id,kind,backend,status,source,created_at,
                     priority,baseline_id,required_profile,trust_tier,seq)
                 VALUES ('job-scope-heavy','L1','lean','QUEUED','s',100.0,20,'base-a','heavy','DRAFT',1),
                        ('job-scope-auth','L1','lean','QUEUED','s',100.0,10,'base-a','basic','AUTHORITATIVE',2)",
            )
            .execute(pool.pool())
            .await
            .unwrap();
            let claim = |claim_id: &str, now: f64| ClaimVerificationJobRequest {
                caller_trusted: true,
                worker_id: "w-scope-replay".into(),
                worker_member_id: Some("ada".into()),
                backend: "lean".into(),
                kinds: vec!["L1".into()],
                worker_admission: Some("adm-scope".into()),
                worker_baseline_id: Some("base-a".into()),
                worker_admission_tier: Some("heavy".into()),
                claim_id: Some(claim_id.into()),
                lease_ttl_seconds: 60.0,
                now,
                ..Default::default()
            };
            let first = repo
                .claim_verification_job(&claim("claim-heavy", 200.0))
                .await
                .unwrap()
                .expect("heavy admission claims heavy baseline job");
            assert_eq!(first.job_id, "job-scope-heavy");

            // Downgrade/rotate the grant in place. Both replay entrypoints must
            // refuse the old heavy/base-a lease, and a stale service snapshot
            // passed into a new claim must not authorize it either.
            sqlx::query(
                "UPDATE verifier_admissions SET tier='basic', baseline_id='base-b'
                 WHERE token_hash='adm-scope'",
            )
            .execute(pool.pool())
            .await
            .unwrap();
            assert!(matches!(
                repo.dispatch_verification_job(&claim("claim-heavy", 201.0), false)
                    .await,
                Err(DataError::Conflict(_))
            ));
            assert!(matches!(
                repo.claim_verification_job(&claim("claim-heavy", 201.0))
                    .await,
                Err(DataError::Conflict(_))
            ));
            assert!(repo
                .claim_verification_job(&claim("claim-new-stale", 202.0))
                .await
                .unwrap()
                .is_none());

            sqlx::query(
                "UPDATE verifier_admissions SET tier='heavy', baseline_id='base-a'
                 WHERE token_hash='adm-scope'",
            )
            .execute(pool.pool())
            .await
            .unwrap();
            let replayed = repo
                .dispatch_verification_job(&claim("claim-heavy", 203.0), false)
                .await
                .unwrap()
                .expect("restored grant replays the original lease");
            assert_eq!(replayed.job_id, first.job_id);
            let replayed_claim = repo
                .claim_verification_job(&claim("claim-heavy", 203.0))
                .await
                .unwrap()
                .expect("restored grant replays via claim_verification_job");
            assert_eq!(replayed_claim.job_id, first.job_id);

            let auth = repo
                .claim_verification_job(&claim("claim-auth", 204.0))
                .await
                .unwrap()
                .expect("trusted admission claims authoritative job");
            assert_eq!(auth.job_id, "job-scope-auth");
            sqlx::query("UPDATE verifier_workers SET trusted=0 WHERE worker_id='w-scope-replay'")
                .execute(pool.pool())
                .await
                .unwrap();
            assert!(matches!(
                repo.dispatch_verification_job(&claim("claim-auth", 205.0), false)
                    .await,
                Err(DataError::Conflict(_))
            ));
            assert!(matches!(
                repo.claim_verification_job(&claim("claim-auth", 205.0))
                    .await,
                Err(DataError::Conflict(_))
            ));

            // Expired admission must not authorize a new claim even with a stale
            // service-level baseline/tier snapshot.
            sqlx::query(
                "INSERT INTO verification_jobs(job_id,kind,backend,status,source,created_at,
                     priority,baseline_id,required_profile,trust_tier,seq)
                 VALUES ('job-scope-basic','L1','lean','QUEUED','s',100.0,5,'base-a','basic','DRAFT',3)",
            )
            .execute(pool.pool())
            .await
            .unwrap();
            sqlx::query(
                "UPDATE verifier_workers SET max_concurrency=3 WHERE worker_id='w-scope-replay'",
            )
            .execute(pool.pool())
            .await
            .unwrap();
            sqlx::query(
                "UPDATE verifier_admissions SET expires_at=100.0 WHERE token_hash='adm-scope'",
            )
            .execute(pool.pool())
            .await
            .unwrap();
            assert!(repo
                .claim_verification_job(&claim("claim-expired-adm", 206.0))
                .await
                .unwrap()
                .is_none());
            pool.close().await;
        }))
        .await;
    sqlx::query(&format!("DROP SCHEMA IF EXISTS \"{schema}\" CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
    admin.close().await;
    result.unwrap();
}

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

fn require_pg_dsn() -> Option<String> {
    let required = env::var("PROOFMESH_REQUIRE_PG_TEST").ok().as_deref() == Some("1");
    match env::var("PROOFMESH_DATABASE_URL") {
        Ok(dsn) if !dsn.trim().is_empty() => Some(dsn),
        _ if required => {
            panic!("PROOFMESH_REQUIRE_PG_TEST=1 requires PROOFMESH_DATABASE_URL to be set")
        }
        _ => None,
    }
}

#[tokio::test]
async fn postgres_shares_one_worker_slot_across_all_job_kinds() {
    let Some(dsn) = require_pg_dsn() else {
        return;
    };
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
        .await
        .unwrap();
    let suffix: String = sqlx::query_scalar("SELECT replace(gen_random_uuid()::text, '-', '')")
        .fetch_one(admin.pool())
        .await
        .unwrap();
    let schema = format!("pm_slot_{suffix}");
    sqlx::query(&format!("CREATE SCHEMA {schema}"))
        .execute(admin.pool())
        .await
        .unwrap();

    let pool = PgPoolHandle::connect(&PgPoolConfig {
        max_connections: 4,
        acquire_timeout: Duration::from_secs(10),
        statement_timeout: Some(Duration::from_secs(15)),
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

    sqlx::query(
        "INSERT INTO verifier_workers(worker_id, trusted, member_id, backend, max_concurrency, last_heartbeat_at)
         VALUES ('shared-worker', 1, 'ada', 'lean', 1, 100.0)",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO verifier_admissions(token_hash, member_id, worker_id, tier, baseline_id, expires_at)
         VALUES ('adm', 'ada', 'shared-worker', 'heavy', 'base-cap', 900.0)",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO tasks(task_id, module_name, frozen_statement, imports, backend, merge_version, merged_source)
         VALUES ('capacity-certificate', 'Demo.Cap', 'True', '[]', 'lean', 1, 'theorem cap : True := trivial')",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO verification_jobs(job_id, kind, backend, status, source, created_at)
         VALUES ('capacity-verification', 'L1', 'lean', 'QUEUED', 'src', 100.0)",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO certificate_jobs(task_id, merge_version, source_sha256, baseline_id, baseline_json, created_at)
         VALUES ('capacity-certificate', 1,
                 encode(sha256(convert_to('theorem cap : True := trivial', 'UTF8')), 'hex'),
                 'base-cap', '{}', 100.0)",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO module_build_jobs(build_key, module, backend, status, baseline_id, created_at, updated_at)
         VALUES ('capacity-build', 'Lib.Capacity', 'lean', 'QUEUED', 'base-cap', 100.0, 100.0)",
    )
    .execute(pool.pool())
    .await
    .unwrap();

    let verification = repo
        .claim_verification_job(&ClaimVerificationJobRequest {
            caller_trusted: true,
            worker_id: "shared-worker".into(),
            worker_member_id: Some("ada".into()),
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
    sqlx::query("UPDATE verifier_workers SET active_jobs = 0 WHERE worker_id = 'shared-worker'")
        .execute(pool.pool())
        .await
        .unwrap();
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
    sqlx::query("UPDATE verifier_workers SET active_jobs = 0 WHERE worker_id = 'shared-worker'")
        .execute(pool.pool())
        .await
        .unwrap();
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
    let active_jobs: i32 = sqlx::query_scalar(
        "SELECT active_jobs FROM verifier_workers WHERE worker_id = 'shared-worker'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(active_jobs, 1);

    pool.close().await;
    sqlx::query(&format!("DROP SCHEMA IF EXISTS {schema} CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
    admin.close().await;
}

#[tokio::test]
async fn postgres_mathlib_inventory_does_not_satisfy_build_pins_or_other_modules() {
    let Some(dsn) = require_pg_dsn() else {
        return;
    };
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
        .await
        .unwrap();
    let suffix: String = sqlx::query_scalar("SELECT replace(gen_random_uuid()::text, '-', '')")
        .fetch_one(admin.pool())
        .await
        .unwrap();
    let schema = format!("pm_mathlib_{suffix}");
    sqlx::query(&format!("CREATE SCHEMA {schema}"))
        .execute(admin.pool())
        .await
        .unwrap();

    let pool = PgPoolHandle::connect(&PgPoolConfig {
        max_connections: 4,
        acquire_timeout: Duration::from_secs(10),
        statement_timeout: Some(Duration::from_secs(15)),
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

    sqlx::query(
        r#"INSERT INTO verifier_workers(worker_id, trusted, member_id, backend, max_concurrency, capabilities, last_heartbeat_at)
           VALUES ('math', 1, 'ada', 'lean', 4, '{"mathlib_available":true,"modules":[]}', 100.0)"#,
    )
    .execute(pool.pool())
    .await
    .unwrap();
    for (id, needed) in [
        ("pin", format!("Mathlib.X@{}", "aa".repeat(32))),
        ("extension", "MathlibExtra".into()),
        ("standard", "Mathlib.X".into()),
    ] {
        sqlx::query(
            "INSERT INTO verification_jobs(job_id, kind, backend, status, source, created_at, required_imports)
             VALUES ($1, 'L1', 'lean', 'QUEUED', 'example : True := trivial', 100.0, $2)",
        )
        .bind(id)
        .bind(serde_json::json!([needed]).to_string())
        .execute(pool.pool())
        .await
        .unwrap();
    }

    let request = ClaimVerificationJobRequest {
        worker_id: "math".into(),
        worker_member_id: Some("ada".into()),
        backend: "lean".into(),
        caller_trusted: true,
        lease_ttl_seconds: 60.0,
        now: 101.0,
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

    pool.close().await;
    sqlx::query(&format!("DROP SCHEMA IF EXISTS {schema} CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
    admin.close().await;
}
