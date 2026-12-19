use super::*;

#[tokio::test]
async fn native_glue_waits_for_authoritative_worker_and_rechecks_lease() {
    let Some(dsn) = test_dsn() else { return };
    let schema = format!(
        "pm_native_glue_{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_micros()
    );
    let config = PgPoolConfig::new(&dsn).with_schema(&schema);
    bootstrap::migrate(&config).await;
    let pool = PgPoolHandle::connect(&config).await.unwrap();
    let channel = queue_channel_for_schema(Some(&schema));
    let repo = PgRepositories::new(pool.clone())
        .with_native_verification(true)
        .with_notify_channel(channel.clone());
    sqlx::query(
        "INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend)
        VALUES ('glue','Demo','True','[]','lean')",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    for node in [
        "split",
        "refine",
        "reject",
        "revoked",
        "exhausted",
        "escalate",
        "expired",
        "slow",
    ] {
        sqlx::query(
            "INSERT INTO nodes(task_id,node_id,status,statement,imports)
            VALUES ('glue',$1,'OPEN','True','[]')",
        )
        .bind(node)
        .execute(pool.pool())
        .await
        .unwrap();
        let lease = repo
            .claim_node(&ClaimNodeRequest {
                node_id: node.into(),
                agent_id: "ada:1".into(),
                member_key: "ada".into(),
                lease_ttl_seconds: 600.,
                initial_activity_ttl_seconds: 300.,
                now: 100.,
                ..Default::default()
            })
            .await
            .unwrap();
        let skeleton = node == "split";
        let request = CommitDecompositionRequest {
            operation: if skeleton {
                "submit_skeleton"
            } else {
                "submit_refinement"
            }
            .into(),
            parent_node_id: node.into(),
            agent_id: "ada:1".into(),
            member_key: "ada".into(),
            lease_epoch: Some(lease.lease_epoch),
            submission_id: Some("sub_glue".into()),
            request_digest: Some("test_glue".into()),
            glue_proof: format!("by exact {node}_1"),
            children: (1..=if skeleton { 1 } else { 2 })
                .map(|i| ChildNodeSpec {
                    node_id: format!("{node}_{i}"),
                    statement: "True".into(),
                    difficulty: "normal".into(),
                    ..Default::default()
                })
                .collect(),
            now: 101.,
            ..Default::default()
        };
        let mut listener = PgQueueNotifier::connect(&pool, &channel, Duration::from_secs(4))
            .await
            .unwrap();
        let worker = async {
            // The transaction must be visible as soon as the worker is woken.
            let event = listener
                .wait_for_event()
                .await
                .unwrap()
                .expect("glue wakeup");
            let job = event.payload.strip_prefix("verification_queued:").unwrap();
            let queued: String = sqlx::query_scalar("SELECT job_id FROM verification_jobs
                WHERE node_id=$1 AND trust_tier='AUTHORITATIVE' AND kind='L1' AND allow_sorry=0
                AND audit_target IS NOT NULL AND expected_signature IS NOT NULL AND status='QUEUED'")
                .bind(node).fetch_one(pool.pool()).await.unwrap();
            assert_eq!(job, queued);
            if node == "slow" {
                sqlx::query(
                    "UPDATE verification_jobs SET status='CLAIMED',attempts=1 WHERE job_id=$1",
                )
                .bind(job)
                .execute(pool.pool())
                .await
                .unwrap();
                return;
            }
            let count: i64 =
                sqlx::query_scalar("SELECT count(*) FROM nodes WHERE parent_node_id=$1")
                    .bind(node)
                    .fetch_one(pool.pool())
                    .await
                    .unwrap();
            assert_eq!(count, 0);
            if node == "revoked" {
                sqlx::query("UPDATE nodes SET lease_epoch=lease_epoch+1 WHERE node_id=$1")
                    .bind(node)
                    .execute(pool.pool())
                    .await
                    .unwrap();
            }
            if matches!(node, "exhausted" | "escalate" | "expired") {
                let receipt = serde_json::json!({
                    "ok":false, "retryable":true, "execution_class":"RESOURCE_LIMIT",
                    "errors":["resource exhausted"]
                });
                sqlx::query(
                    "UPDATE verification_jobs SET status=$2, result_json=$3,
                     attempts=CASE WHEN $4 THEN 1 ELSE max_attempts END WHERE job_id=$1",
                )
                .bind(job)
                .bind(if node == "expired" {
                    "EXPIRED"
                } else {
                    "FAILED"
                })
                .bind(receipt.to_string())
                .bind(node == "escalate")
                .execute(pool.pool())
                .await
                .unwrap();
                return;
            }
            let receipt = serde_json::json!({"ok":true,"compiler_checked":true,"guard_ok":node!="reject","backend":"lean"});
            sqlx::query(
                "UPDATE verification_jobs SET status='DONE',result_json=$2 WHERE job_id=$1",
            )
            .bind(job)
            .bind(receipt.to_string())
            .execute(pool.pool())
            .await
            .unwrap();
        };
        let (result, ()) = tokio::time::timeout(Duration::from_secs(30), async {
            tokio::join!(repo.commit_decomposition(&request), worker)
        })
        .await
        .unwrap();
        if node == "slow" {
            let id: String =
                sqlx::query_scalar("SELECT job_id FROM verification_jobs WHERE node_id=$1")
                    .bind(node)
                    .fetch_one(pool.pool())
                    .await
                    .unwrap();
            assert!(matches!(result, Err(DataError::Unavailable(msg))
                if msg.contains(&id) && msg.contains("submission_id") && msg.contains("lease_epoch")));
            // Changing the generated source cannot start another execution
            // under an existing idempotency key.
            sqlx::query("UPDATE nodes SET statement='True ∧ True' WHERE node_id=$1")
                .bind(node)
                .execute(pool.pool())
                .await
                .unwrap();
            assert!(
                matches!(repo.commit_decomposition(&request).await, Err(DataError::Conflict(msg))
                if msg.contains("inputs changed"))
            );
            sqlx::query("UPDATE nodes SET statement='True' WHERE node_id=$1")
                .bind(node)
                .execute(pool.pool())
                .await
                .unwrap();
            // Reconnect while still in progress. Completion must use the first
            // job and only the successful commit should send a second event.
            let finish = async {
                tokio::time::sleep(Duration::from_millis(500)).await;
                sqlx::query(
                    "UPDATE verification_jobs SET status='DONE',result_json=$2 WHERE job_id=$1",
                )
                .bind(&id)
                .bind(r#"{"ok":true,"compiler_checked":true,"guard_ok":true,"backend":"lean"}"#)
                .execute(pool.pool())
                .await
                .unwrap();
            };
            let (completed, ()) = tokio::time::timeout(Duration::from_secs(5), async {
                tokio::join!(repo.commit_decomposition(&request), finish)
            })
            .await
            .unwrap();
            let committed = completed.unwrap();
            assert_eq!(committed.status, "DECOMPOSED");
            assert_eq!(committed.children.len(), 2);
            assert_eq!(
                listener.wait_for_event().await.unwrap().unwrap().payload,
                "node_decomposed:slow"
            );
            let replay = repo.commit_decomposition(&request).await.unwrap();
            assert!(replay.replayed);
            assert_eq!(replay.children, committed.children);
            let jobs: Vec<(String, i32)> =
                sqlx::query_as("SELECT job_id,attempts FROM verification_jobs WHERE node_id=$1")
                    .bind(node)
                    .fetch_all(pool.pool())
                    .await
                    .unwrap();
            assert_eq!(jobs, vec![(id, 1)]);
            continue;
        }
        if matches!(node, "exhausted" | "escalate" | "expired") {
            // Repeating the submission must not allocate a fresh attempt budget.
            assert!(matches!(
                repo.commit_decomposition(&request).await,
                Err(DataError::Conflict(_))
            ));
            let jobs: i64 =
                sqlx::query_scalar("SELECT count(*) FROM verification_jobs WHERE node_id=$1")
                    .bind(node)
                    .fetch_one(pool.pool())
                    .await
                    .unwrap();
            assert_eq!(jobs, 1);
        }
        let success = matches!(node, "split" | "refine");
        if success {
            assert_eq!(result.unwrap().status, "DECOMPOSED");
            assert!(repo.commit_decomposition(&request).await.unwrap().replayed);
        } else {
            assert!(matches!(result, Err(DataError::Conflict(_))));
        }
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM nodes WHERE parent_node_id=$1")
            .bind(node)
            .fetch_one(pool.pool())
            .await
            .unwrap();
        assert_eq!(
            count,
            if success {
                request.children.len() as i64
            } else {
                0
            }
        );
    }
}

#[tokio::test]
async fn native_glue_replays_real_queue_completion() {
    let Some(dsn) = test_dsn() else { return };
    for case in [
        "refine", "quorum", "implicit", "changed", "legacy", "overlap",
    ] {
        check_glue_completion(&dsn, case).await;
    }
}

async fn check_glue_completion(dsn: &str, case: &str) {
    let schema = format!(
        "pm_native_glue_{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_micros()
    );
    let config = PgPoolConfig::new(dsn).with_schema(&schema);
    bootstrap::migrate(&config).await;
    let pool = PgPoolHandle::connect(&config).await.unwrap();
    let channel = queue_channel_for_schema(Some(&schema));
    let repo = PgRepositories::new(pool.clone())
        .with_native_verification(true)
        .with_notify_channel(channel.clone());
    sqlx::query(
        "INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend)
        VALUES ('glue','Demo','True','[]','lean')",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let node = "refine";
    sqlx::query(
        "INSERT INTO nodes(task_id,node_id,status,statement,imports)
            VALUES ('glue',$1,'OPEN','True','[]')",
    )
    .bind(node)
    .execute(pool.pool())
    .await
    .unwrap();
    let lease = repo
        .claim_node(&ClaimNodeRequest {
            node_id: node.into(),
            agent_id: "ada:1".into(),
            member_key: "ada".into(),
            lease_ttl_seconds: 600.,
            initial_activity_ttl_seconds: 300.,
            now: 100.,
            ..Default::default()
        })
        .await
        .unwrap();

    let mut shared_child_ids = Vec::new();
    if case == "overlap" {
        sqlx::raw_sql(
            r#"INSERT INTO nodes(task_id,node_id,status,statement,imports)
               VALUES ('glue','dep','VERIFIED','True','[]');
               UPDATE nodes SET depends_on='["dep"]' WHERE node_id='refine';"#,
        )
        .execute(pool.pool())
        .await
        .unwrap();
        shared_child_ids.push("dep".to_owned());
    }
    let request = CommitDecompositionRequest {
        shared_child_ids,
        operation: "submit_refinement".into(),
        parent_node_id: node.into(),
        agent_id: "ada:1".into(),
        member_key: "ada".into(),
        lease_epoch: Some(lease.lease_epoch),
        submission_id: (case != "implicit").then(|| "sub_glue".into()),
        request_digest: (case != "implicit").then(|| "test_glue".into()),
        glue_proof: format!("by exact {node}_1"),
        children: (1..=2)
            .map(|i| ChildNodeSpec {
                node_id: format!("{node}_{i}"),
                statement: "True".into(),
                difficulty: "normal".into(),
                ..Default::default()
            })
            .collect(),
        now: 101.,
        ..Default::default()
    };
    let mut listener = PgQueueNotifier::connect(&pool, &channel, Duration::from_secs(4))
        .await
        .unwrap();
    let worker = async {
        // The transaction must be visible as soon as the worker is woken.
        let event = listener
            .wait_for_event()
            .await
            .unwrap()
            .expect("glue wakeup");
        let job = event.payload.strip_prefix("verification_queued:").unwrap();
        let queued: String = sqlx::query_scalar("SELECT job_id FROM verification_jobs
                WHERE node_id=$1 AND trust_tier='AUTHORITATIVE' AND kind='L1' AND allow_sorry=0
                AND audit_target IS NOT NULL AND expected_signature IS NOT NULL AND status='QUEUED'")
                .bind(node).fetch_one(pool.pool()).await.unwrap();
        assert_eq!(job, queued);
        if case == "overlap" {
            let signature: String = sqlx::query_scalar(
                "SELECT expected_signature FROM verification_jobs WHERE job_id=$1",
            )
            .bind(job)
            .fetch_one(pool.pool())
            .await
            .unwrap();
            assert_eq!(
                signature,
                "theorem goal (dep : (True)) (refine_1 : (True)) (refine_2 : (True)) : (True)"
            );
        }
        if case == "legacy" {
            sqlx::query("UPDATE verification_jobs SET source_sha256=NULL WHERE job_id=$1")
                .bind(job)
                .execute(pool.pool())
                .await
                .unwrap();
        }
        if case == "changed" {
            // Same target and signature, different generated source.
            sqlx::query("UPDATE tasks SET shared_prelude='def extra := 0' WHERE task_id='glue'")
                .execute(pool.pool())
                .await
                .unwrap();
        }
        // Only Lean compilation is simulated. The worker uses the actual queue API.
        let receipt =
            serde_json::json!({"ok":true,"compiler_checked":true,"guard_ok":true,"backend":"lean"});
        let voters = if case == "quorum" {
            sqlx::query("UPDATE verification_jobs SET required_replicas=2 WHERE job_id=$1")
                .bind(job)
                .execute(pool.pool())
                .await
                .unwrap();
            2
        } else {
            1
        };
        for worker in ["ada", "bob"].iter().copied().take(voters) {
            sqlx::query("INSERT INTO verifier_workers(worker_id,trusted,member_id,backend,max_concurrency,capabilities,last_heartbeat_at) VALUES($1,1,$1,'lean',4,'{}',100.)")
            .bind(worker).execute(pool.pool()).await.unwrap();
            let j = repo
                .claim_verification_job(&ClaimVerificationJobRequest {
                    caller_trusted: true,
                    worker_id: worker.into(),
                    worker_member_id: Some(worker.into()),
                    backend: "lean".into(),
                    kinds: vec!["L1".into()],
                    lease_ttl_seconds: 60.,
                    now: 102.,
                    ..Default::default()
                })
                .await
                .unwrap()
                .unwrap();
            assert_eq!(j.job_id, job);
            repo.complete_verification_job(&CompleteVerificationJobRequest {
                job_id: j.job_id,
                worker_id: worker.into(),
                lease_epoch: j.lease_epoch,
                terminal_status: VerificationTerminalStatus::Done,
                result_json: Some(receipt.to_string()),
                completion_digest: None,
                execution_class: None,
                retryable: None,
                counts_toward_job_outcome: Some(true),
                now: 103.,
            })
            .await
            .unwrap();
        }
        let db: (String, i32) =
            sqlx::query_as("SELECT status,length(source) FROM verification_jobs")
                .fetch_one(pool.pool())
                .await
                .unwrap();
        assert_eq!(db, ("DONE".into(), 0));
    };
    let (result, ()) = tokio::time::timeout(Duration::from_secs(30), async {
        tokio::join!(repo.commit_decomposition(&request), worker)
    })
    .await
    .unwrap();
    let jobs: i64 = sqlx::query_scalar("SELECT count(*) FROM verification_jobs")
        .fetch_one(pool.pool())
        .await
        .unwrap();
    assert_eq!(jobs, 1);
    if matches!(case, "changed" | "legacy") {
        assert!(matches!(result,Err(DataError::Conflict(msg)) if msg.contains("inputs changed")));
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM nodes")
            .fetch_one(pool.pool())
            .await
            .unwrap();
        assert_eq!(count, 1);
    } else {
        let committed = result.unwrap();
        assert_eq!(committed.status, "DECOMPOSED");
        assert_eq!(committed.children.len(), 2);
        assert_eq!(committed.shared_child_ids, request.shared_child_ids);
        if case != "implicit" {
            let replay = repo.commit_decomposition(&request).await.unwrap();
            assert!(replay.replayed);
            assert_eq!(committed.children, replay.children);
        }
    }
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(pool.pool())
        .await
        .unwrap();
}
