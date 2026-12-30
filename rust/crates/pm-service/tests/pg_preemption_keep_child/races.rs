// Queue both transactions on the same row before releasing it, in a known order.
async fn wait_for_waiter(db: &mut sqlx::PgConnection, blocker: Option<i32>) -> i32 {
    loop {
        let pid = sqlx::query_scalar(
            "SELECT pid FROM pg_locks WHERE NOT granted
             AND COALESCE($1, pg_backend_pid()) = ANY(pg_blocking_pids(pid))",
        )
        .bind(blocker)
        .fetch_optional(&mut *db)
        .await
        .unwrap();
        if let Some(pid) = pid {
            return pid;
        }
        tokio::task::yield_now().await;
    }
}

async fn race<A: Future, B: Future>(
    pool: &PgPoolHandle,
    first: A,
    second: B,
) -> (A::Output, B::Output) {
    tokio::time::timeout(Duration::from_secs(10), async {
        let mut lock = pool.begin_read_write().await.unwrap();
        sqlx::query("SELECT 1 FROM nodes WHERE node_id='root' FOR UPDATE")
            .execute(&mut *lock)
            .await
            .unwrap();
        tokio::join!(first, async {
            let pid = wait_for_waiter(&mut lock, None).await;
            let (result, ()) = tokio::join!(second, async {
                wait_for_waiter(&mut lock, Some(pid)).await;
                lock.commit().await.unwrap();
            });
            result
        })
    })
    .await
    .expect("preemption and decomposition must serialize without deadlock")
}

#[tokio::test]
async fn request_and_keep_serialize_without_moving_the_parent_request() {
    for request_first in [true, false] {
        let Some(f) = Fixture::new().await else {
            return;
        };
        let req = request("root", REQUEST);
        let split = refinement(REQUEST);
        let pending = f.repo.request_preemption(&req, &|_| false);
        let commit = f.repo.commit_decomposition(&split);
        let (requested, kept) = if request_first {
            race(&f.pool, pending, commit).await
        } else {
            let (kept, requested) = race(&f.pool, commit, pending).await;
            (requested, kept)
        };
        assert_eq!(kept.unwrap().kept_claim.unwrap().node_id, "child");
        if request_first {
            assert_eq!(requested.unwrap().status, "PENDING");
            f.assert_request("PENDING").await;
            let err = f
                .repo
                .execute_preemption(&claim("root", "Bob", TRANSFER), &|_| false)
                .await
                .unwrap_err();
            assert!(matches!(err, DataError::Conflict(msg) if msg.contains("DECOMPOSED")));
            f.assert_request("INVALIDATED").await;
        } else {
            assert!(
                matches!(requested, Err(DataError::Conflict(msg)) if msg.contains("DECOMPOSED"))
            );
        }
        f.assert_kept("child", "Ada:1", Some(START)).await;
        // A new request is eligible immediately, with its own grace period.
        let child = f
            .repo
            .request_preemption(&request("child", TRANSFER), &|_| false)
            .await
            .unwrap();
        assert_eq!(child.grace_until, TRANSFER + 100.);
        f.finish().await;
    }
}

#[tokio::test]
async fn transfer_and_verifier_settlement_have_exactly_one_winner() {
    for transfer_first in [true, false] {
        let Some(f) = Fixture::new().await else {
            return;
        };
        f.request_parent().await;
        let split = refinement(TRANSFER);
        let job = f
            .repo
            .reserve_external_job(&CreateExternalVerificationJobRequest {
                job_id: format!("vj_{:032x}", 1),
                operation: split.operation.clone(),
                node_id: "root".into(),
                task_id: "t".into(),
                node_version: 1,
                lease_epoch: 1,
                agent_id: "Ada:1".into(),
                member_id: "Ada".into(),
                authenticated_member: Some("Ada".into()),
                instance_session: None,
                submission_id: "split".into(),
                explicit_submission: true,
                request_digest: split.request_digest.clone().unwrap(),
                payload_json: serde_json::to_string(&split).unwrap(),
                verifier_target: "trusted".into(),
                verifier_request_id: "pending-split".into(),
                verifier_request_json: "{}".into(),
                lease_ttl_seconds: 1800.,
                now: REQUEST + 1.,
                ..Default::default()
            })
            .await
            .unwrap()
            .record;
        let bob = claim("root", "Bob", TRANSFER);
        let transfer = f.repo.execute_preemption(&bob, &|_| false);
        let settle =
            f.repo
                .commit_decomposition_and_complete_job(&split, &job.job_id, "{}", None, TRANSFER);
        let (moved, settled) = if transfer_first {
            race(&f.pool, transfer, settle).await
        } else {
            let (settled, moved) = race(&f.pool, settle, transfer).await;
            (moved, settled)
        };
        let job = settled.unwrap();
        assert!(!job.pending);
        let result: Value = serde_json::from_str(job.result_json.as_deref().unwrap()).unwrap();
        assert_eq!(result["ok"], !transfer_first, "{result}");
        let active: Vec<(String, String, i32)> = sqlx::query_as(
            "SELECT node_id, claimed_by, lease_epoch FROM nodes WHERE status='LEASED'",
        )
        .fetch_all(f.pool.pool())
        .await
        .unwrap();
        if transfer_first {
            assert_eq!(moved.unwrap().new_lease_epoch, Some(2));
            assert_eq!(result["execution_class"], "LEASE_CONFLICT");
            f.assert_request("EXECUTED").await;
            assert_eq!(active, [("root".into(), "Bob:1".into(), 2)]);
            let clean: bool = sqlx::query_scalar(
                "SELECT NOT EXISTS (SELECT 1 FROM nodes WHERE node_id='child')
                 AND NOT EXISTS (SELECT 1 FROM submission_receipts)
                 AND NOT EXISTS (SELECT 1 FROM contribution_sessions WHERE node_id='child')",
            )
            .fetch_one(f.pool.pool())
            .await
            .unwrap();
            assert!(clean);
        } else {
            assert!(matches!(moved, Err(DataError::Conflict(msg)) if msg.contains("DECOMPOSED")));
            f.assert_request("INVALIDATED").await;
            assert_eq!(active, [("child".into(), "Ada:1".into(), 1)]);
            f.assert_kept("child", "Ada:1", Some(START)).await;
        }
        f.finish().await;
    }
}
