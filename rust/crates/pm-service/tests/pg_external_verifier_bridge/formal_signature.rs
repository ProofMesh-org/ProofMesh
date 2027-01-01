use super::*;
use pm_service::formal_compute::FormalComputeConfig;
use pm_service::verifier::TrustedVerifierConfig;

fn pilot_service(rig: &BridgeRig, signature_max_bytes: usize) -> McpService<PgRepositories> {
    let pilot = FormalComputeConfig {
        project_id: "t-formal".into(),
        center_id: "center".into(),
        worker_id: "canonical".into(),
        reviewer_member: "Reviewer".into(),
        reviewer_worker: "draft-123456789abc".into(),
        signature_max_bytes,
    };
    let trusted = TrustedVerifierConfig {
        url: "http://127.0.0.1:8791".into(),
        submit_token: "s".repeat(32),
        receipt_key: "r".repeat(32),
        fallback_receipt_keys: vec![],
        pmev_receipt_keys: vec!["p".repeat(32)],
        worker_id: "*".into(),
        capability: "lean4:l1".into(),
        environment_id: "env-test-1".into(),
        required_modules: BTreeSet::new(),
        same_host_plans: None,
    };
    let bridge = ExternalVerifierBridge::new(rig.repo.clone(), Arc::new(rig.api.clone()))
        .with_formal_compute(Some(&pilot), Some(&trusted))
        .unwrap();
    McpService::new(
        rig.repo.clone(),
        McpConfig::default().with_external_verifier(Arc::new(bridge)),
    )
}

async fn oversize_pilot(rig: &BridgeRig, node: &str) -> (i32, String) {
    rig.task("t-formal").await;
    rig.open_node("t-formal", node).await;

    // Only the assembled UTF-8 signature crosses the limit. The raw statement
    // and the character count of the signature both fit.
    let statement = format!("\"{}\".length ≥ 0", "x".repeat(16_355));
    let signature = format!("theorem goal : {statement}");
    assert!(statement.len() < 16_384 && signature.chars().count() < 16_384);
    assert_eq!(signature.len(), 16_385);
    sqlx::query("UPDATE nodes SET statement = $1 WHERE node_id = $2")
        .bind(&statement)
        .bind(node)
        .execute(rig.pool.pool())
        .await
        .unwrap();
    let lease = rig.claim(node, "Ada:1", "Ada", T0, 1800.0).await;
    (lease.lease_epoch, signature)
}

fn pilot_args(node: &str, epoch: i32, key: &str) -> Value {
    json!({
        "operation": "submit_proof", "verifier_channel": "pmev",
        "node_id": node, "agent_id": "Ada:1", "proof_body": "by exact Nat.zero_le _",
        "lease_epoch": epoch, "submission_id": key
    })
}

#[tokio::test]
async fn pmev_formal_signature_rejects_before_reservation_and_replays_after_downgrade() {
    let Some(rig) = rig().await else { return };
    let node = "n-formal";
    let (epoch, signature) = oversize_pilot(&rig, node).await;
    let before = rig.lease_activity(node).await;
    let ada = prover_session("Ada", "1");
    let args = pilot_args(node, epoch, "formal-retry");

    // Catch even a reservation that would subsequently be aborted.
    sqlx::query("ALTER TABLE external_verification_jobs ADD CONSTRAINT no_reserve CHECK (false)")
        .execute(rig.pool.pool())
        .await
        .unwrap();
    let old = pilot_service(&rig, 16_384);
    let err = old
        .enqueue_verification_job_http(&ada, &args, T0 + 1.0)
        .await
        .unwrap_err();
    assert!(
        matches!(&err, DomainError::BadRequest(msg) if msg ==
            "PMEV_SIGNATURE_TOO_LARGE: signature_bytes=16385, limit_bytes=16384"),
        "{err:?}"
    );
    assert_eq!(rig.job_count_for_node(node).await, 0);
    assert_eq!(rig.api.enqueue_count(), 0);
    assert!(rig.api.pmev_enqueued.lock().unwrap().is_empty());
    assert!(rig.api.dag_enqueued.lock().unwrap().is_empty());
    assert_eq!(rig.api.poll_calls.load(Ordering::SeqCst), 0);
    assert_eq!(rig.lease_activity(node).await, before);
    let state: (String, Option<String>, i32) = sqlx::query_as(
        "SELECT status, verifying_job_id, verify_attempts_used FROM nodes WHERE node_id = $1",
    )
    .bind(node)
    .fetch_one(rig.pool.pool())
    .await
    .unwrap();
    assert_eq!(state, ("LEASED".into(), None, 0));

    sqlx::query("ALTER TABLE external_verification_jobs DROP CONSTRAINT no_reserve")
        .execute(rig.pool.pool())
        .await
        .unwrap();
    let accepted = pilot_service(&rig, 65_536)
        .enqueue_verification_job_http(&ada, &args, T0 + 2.0)
        .await
        .unwrap();
    assert_eq!(accepted["pending"], true);
    let job_id = accepted["job_id"].as_str().unwrap();
    let job = rig.repo.get_external_job(job_id).await.unwrap().unwrap();
    assert!(job.verifier_request_id.starts_with("pmformal-"));
    let stored: Value = serde_json::from_str(&job.payload_json).unwrap();
    assert_eq!(stored["formal_compute"]["worker_id"], "canonical");
    {
        let sent = rig.api.pmev_enqueued.lock().unwrap();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].request.request_id, job.verifier_request_id);
        assert_eq!(sent[0].request.delivery_id, job_id);
        assert_eq!(sent[0].signatures, [signature]);
    }

    let replay = old
        .enqueue_verification_job_http(&ada, &args, T0 + 3.0)
        .await
        .unwrap();
    assert_eq!(replay["job_id"], job_id);
    assert_eq!(replay["pending"], true);
    assert_eq!(rig.job_count_for_node(node).await, 1);
    assert_eq!(rig.api.pmev_enqueued.lock().unwrap().len(), 1);
    assert_eq!(rig.api.enqueue_count(), 0);
    rig.finish().await;
}

#[tokio::test]
async fn pmev_signature_recheck_waits_for_the_reserving_node_transaction() {
    for (writer_key, reader_key, repeatable_read) in [
        ("commit", "commit", false),
        ("commit", "commit", true),
        ("rollback", "rollback", false),
        ("commit", "other", false),
    ] {
        let Some(rig) = rig_with_connections(2).await else {
            return;
        };
        let node = "n-formal";
        let (epoch, _) = oversize_pilot(&rig, node).await;
        let ada = prover_session("Ada", "1");
        let writer_args = pilot_args(node, epoch, writer_key);
        let reader_args = pilot_args(node, epoch, reader_key);
        let wide = pilot_service(&rig, 65_536);
        let strict = pilot_service(&rig, 16_384);

        // Stop the real reservation after INSERT, while it still owns nodes FOR UPDATE.
        // Sequence changes are visible immediately and survive the forced rollback.
        // Only a waiter locking this fixture's nodes table can release the writer.
        sqlx::raw_sql(
            "CREATE SEQUENCE signature_lock_steps;
             CREATE FUNCTION hold_signature_reservation() RETURNS trigger LANGUAGE plpgsql AS $$
             DECLARE deadline timestamptz := clock_timestamp() + interval '10 seconds';
             BEGIN
                 PERFORM nextval('signature_lock_steps');
                 WHILE NOT EXISTS (
                     SELECT FROM pg_locks WHERE locktype = 'relation'
                       AND relation = 'nodes'::regclass AND mode = 'RowShareLock' AND granted
                       AND pg_backend_pid() = ANY(pg_blocking_pids(pid))
                 ) LOOP
                     IF clock_timestamp() >= deadline THEN
                         RAISE EXCEPTION 'missing signature recheck waiter';
                     END IF;
                     PERFORM pg_sleep(0.005);
                 END LOOP;
                 PERFORM nextval('signature_lock_steps');
                 IF NEW.submission_id = 'rollback' THEN
                     RAISE EXCEPTION 'roll back the reservation';
                 END IF;
                 RETURN NEW;
             END; $$;
             CREATE TRIGGER hold_signature_reservation AFTER INSERT ON external_verification_jobs
                 FOR EACH ROW EXECUTE FUNCTION hold_signature_reservation();",
        )
        .execute(rig.pool.pool())
        .await
        .unwrap();

        if repeatable_read {
            // The fixture has a private two-connection pool. Whichever one
            // reads must see the winner after waiting, even with this default.
            let mut one = rig.pool.pool().acquire().await.unwrap();
            let mut two = rig.pool.pool().acquire().await.unwrap();
            for conn in [&mut one, &mut two] {
                sqlx::query("SET default_transaction_isolation TO 'repeatable read'")
                    .execute(&mut **conn)
                    .await
                    .unwrap();
            }
        }
        let writer = wide.enqueue_verification_job_http(&ada, &writer_args, T0 + 1.);
        let reader = async {
            while !sqlx::query_scalar::<_, bool>("SELECT is_called FROM signature_lock_steps")
                .fetch_one(rig.pool.pool())
                .await
                .unwrap()
            {
                tokio::task::yield_now().await;
            }
            assert_eq!(rig.job_count_for_node(node).await, 0);
            strict
                .enqueue_verification_job_http(&ada, &reader_args, T0 + 2.)
                .await
        };
        let (reserved, retried) = tokio::time::timeout(Duration::from_secs(15), async {
            tokio::join!(writer, reader)
        })
        .await
        .expect("timed out waiting for the two signature submissions");
        let steps: i64 = sqlx::query_scalar("SELECT last_value FROM signature_lock_steps")
            .fetch_one(rig.pool.pool())
            .await
            .unwrap();
        assert_eq!(steps, 2, "reader did not block on the writer's node lock");

        let expected = if writer_key == "rollback" {
            assert!(matches!(reserved, Err(DomainError::Internal(_))));
            assert!(rig.api.pmev_enqueued.lock().unwrap().is_empty());
            None
        } else {
            let accepted = reserved.unwrap();
            assert_eq!(accepted["pending"], true);
            let id = accepted["job_id"].as_str().unwrap().to_owned();
            let sent = rig.api.pmev_enqueued.lock().unwrap();
            assert_eq!(sent.len(), 1);
            assert_eq!(sent[0].request.delivery_id, id);
            assert!(sent[0].request.request_id.starts_with("pmformal-"));
            Some(id)
        };
        if let Some(id) = expected.as_deref().filter(|_| writer_key == reader_key) {
            let replay = retried.unwrap();
            assert_eq!(replay["job_id"], id);
            assert_eq!(replay["pending"], true);
        } else {
            let err = retried.unwrap_err();
            assert!(
                matches!(&err, DomainError::BadRequest(msg) if msg ==
                    "PMEV_SIGNATURE_TOO_LARGE: signature_bytes=16385, limit_bytes=16384"),
                "{err:?}"
            );
            assert_eq!(rig.api.poll_calls.load(Ordering::SeqCst), 0);
        }

        let state: (String, Option<String>, i32) = sqlx::query_as(
            "SELECT status, verifying_job_id, verify_attempts_used FROM nodes WHERE node_id = $1",
        )
        .bind(node)
        .fetch_one(rig.pool.pool())
        .await
        .unwrap();
        let status = if expected.is_some() {
            "VERIFYING"
        } else {
            "LEASED"
        };
        assert_eq!(
            rig.job_count_for_node(node).await,
            i64::from(expected.is_some())
        );
        assert_eq!(state, (status.into(), expected, 0));
        assert_eq!(rig.api.enqueue_count(), 0);
        assert!(rig.api.dag_enqueued.lock().unwrap().is_empty());
        rig.finish().await;
    }
}

#[tokio::test]
async fn formal_ack_and_replay_rotation_follow_the_latest_pending_row() {
    let Some(rig) = rig_with_connections(2).await else {
        return;
    };
    let node = "n-formal";
    let (epoch, _) = oversize_pilot(&rig, node).await;
    let before = rig.lease_activity(node).await;
    rig.api
        .pmev_503_ambiguous_with_404_probe
        .store(true, Ordering::SeqCst);
    let error = pilot_service(&rig, 65_536)
        .enqueue_verification_job_http(
            &prover_session("Ada", "1"),
            &pilot_args(node, epoch, "late-ack"),
            T0 + 1.,
        )
        .await
        .unwrap_err();
    assert!(pm_domain::is_pmev_unavailable(&error));
    assert!(!pm_domain::is_uncommitted_pmev_unavailable(&error));
    let jobs = rig.repo.list_pending_external_jobs(2).await.unwrap();
    assert_eq!(jobs.len(), 1);
    let job = &jobs[0];
    let id = &job.job_id;
    let frozen = &job.verifier_request_json;
    let request: VerifierRequestEnvelope = serde_json::from_str(frozen).unwrap();
    assert!(job.verifier_request_id.starts_with("pending-"));
    assert!(request.request_id.starts_with("pmformal-"));

    // Hold an uncommitted version, then wait for the other connection to
    // request that row. A stale snapshot would fail with a serialization error.
    for ack in [false, true] {
        let mut holder = rig.pool.begin_read_write().await.unwrap();
        sqlx::query(
            "UPDATE external_verification_jobs SET updated_at = updated_at + 1 WHERE job_id = $1",
        )
        .bind(id)
        .execute(&mut *holder)
        .await
        .unwrap();
        let pid = {
            let mut peer = rig.pool.pool().acquire().await.unwrap();
            sqlx::query("SET default_transaction_isolation TO 'repeatable read'")
                .execute(&mut *peer)
                .await
                .unwrap();
            sqlx::query_scalar::<_, i32>("SELECT pg_backend_pid()")
                .fetch_one(&mut *peer)
                .await
                .unwrap()
        };
        let release = async {
            while !sqlx::query_scalar::<_, bool>(
                "SELECT pg_backend_pid() = ANY(pg_blocking_pids($1))",
            )
            .bind(pid)
            .fetch_one(&mut *holder)
            .await
            .unwrap()
            {
                tokio::task::yield_now().await;
            }
            holder.commit().await.unwrap();
        };
        let update = async {
            if ack {
                let stored = rig
                    .repo
                    .attach_external_job_request(
                        id,
                        &request.request_id,
                        frozen,
                        job.created_at + 5.,
                    )
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(stored.verifier_request_id, request.request_id);
                assert_eq!(stored.verifier_request_json, *frozen);
                assert!(stored.updated_at >= job.created_at + 15.);
            } else {
                rig.repo
                    .rotate_external_job(id, job.created_at + 15.)
                    .await
                    .unwrap();
            }
        };
        tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(update, release)
        })
        .await
        .expect("pending row update did not wait and finish");
        if !ack {
            assert_eq!(rig.lease_activity(node).await, before);
        }
    }
    let credited = rig.lease_activity(node).await;
    assert_eq!(credited.2, job.created_at);
    assert!(rig
        .repo
        .attach_external_job_request(id, &request.request_id, frozen, job.created_at + 20.)
        .await
        .unwrap()
        .is_none());
    assert_eq!(rig.lease_activity(node).await, credited);
    assert_eq!(rig.job_count_for_node(node).await, 1);
    rig.finish().await;
}
