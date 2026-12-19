//! Real PostgreSQL 16 concurrency & chaos contract for Phase 3 `NodeWriteRepository` (#348).
//!
//! Verifies that all proof-graph mutations eliminate global schema advisory locks and enforce:
//! 1. Multi-task concurrent `claim_next_node` via `FOR UPDATE SKIP LOCKED` with zero double-claims.
//! 2. Same-node dual `claim_node` race -> exactly 1 winner and 1 `DataError::Conflict`.
//! 3. Optimistic `lease_epoch` / `version` CAS fencing rejecting stale/expired writebacks.
//! 4. Disconnect-replay idempotency on `submission_receipts` (even after lease release!) +
//!    digest mismatch rejection (`DataError::Conflict`).
//! 5. Trigger-faithful lease release (`clear_participant_budget` clears budget columns).
//! 6. Randomized concurrent parent/child/sibling `lock_nodes_ascending` -> ZERO deadlocks (`40P01`).

#[path = "common/bootstrap.rs"]
mod bootstrap;
#[path = "pg_nodes_cas_integration/member_quota.rs"]
mod member_quota;
use pm_data::{
    queue_channel_for_schema, DataError, McpReadRepository, NodeWriteRepository, PgPoolConfig,
    PgPoolHandle, PgQueueNotifier, PgRepositories, TaskRepository, VerifierQueueRepository,
};
use pm_domain::*;
use std::collections::HashSet;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::task::JoinSet;

#[path = "pg_nodes_cas_integration/takeover.rs"]
mod takeover;

fn test_dsn() -> Option<String> {
    let required = std::env::var("PROOFMESH_REQUIRE_PG_TEST").ok().as_deref() == Some("1");
    match std::env::var("PROOFMESH_DATABASE_URL") {
        Ok(dsn) if !dsn.trim().is_empty() => Some(dsn),
        _ if required => {
            panic!("PROOFMESH_REQUIRE_PG_TEST=1 requires PROOFMESH_DATABASE_URL to be set")
        }
        _ => None,
    }
}

#[tokio::test]
async fn postgres_phase3_nodes_cas_and_chaos_contract() {
    let Some(dsn) = test_dsn() else {
        return;
    };
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let schema = format!("pm_n3_{}_{}", std::process::id(), nanos % 1_000_000_000);
    bootstrap::migrate(&PgPoolConfig::new(&dsn).with_schema(&schema)).await;

    let pool = PgPoolHandle::connect(&PgPoolConfig {
        max_connections: 20,
        acquire_timeout: Duration::from_secs(10),
        statement_timeout: Some(Duration::from_secs(15)),
        ..PgPoolConfig::new(&dsn).with_schema(&schema)
    })
    .await
    .expect("connect test schema");
    let repo = PgRepositories::new(pool.clone())
        .with_notify_channel(queue_channel_for_schema(Some(&schema)));

    let now = 1_700_000_000.0;

    // Seed 8 tasks x 4 open leaf nodes = 32 open nodes across independent tasks.
    for t in 0..8_i32 {
        let task_id = format!("task_{t}");
        sqlx::query(
            "INSERT INTO tasks(task_id, module_name, frozen_statement, imports, backend, priority)
             VALUES ($1, $2, 'True', '[]', 'lean', $3)",
        )
        .bind(&task_id)
        .bind(format!("Chaos.Task{t}"))
        .bind(10 + t)
        .execute(pool.pool())
        .await
        .expect("seed task");

        for n in 0..4_i32 {
            let node_id = format!("node_{t}_{n}");
            sqlx::query(
                "INSERT INTO nodes(task_id, node_id, status, statement, imports)
                 VALUES ($1, $2, 'OPEN', 'True', '[]')",
            )
            .bind(&task_id)
            .bind(&node_id)
            .execute(pool.pool())
            .await
            .expect("seed open node");
        }
    }

    // The tier predicate must apply before a direct lease or a SKIP LOCKED
    // claim mutates the node. The unrestricted race below should still win all 32.
    sqlx::query("UPDATE nodes SET min_tier = 'S' WHERE task_id = 'task_0'")
        .execute(pool.pool())
        .await
        .unwrap();
    let blocked = repo
        .claim_node(&ClaimNodeRequest {
            node_id: "node_0_0".into(),
            member_key: "tier-check".into(),
            agent_id: "tier-check:1".into(),
            allowed_tiers: vec!["C".into(), "B".into(), "A".into()],
            now,
            ..Default::default()
        })
        .await;
    assert!(
        matches!(blocked, Err(DataError::Conflict(message)) if message.contains("minimum tier"))
    );
    let skipped = repo
        .claim_next_node(&ClaimNextNodeRequest {
            task_ids: Some(vec!["task_0".into()]),
            member_key: "tier-check".into(),
            agent_id: "tier-check:1".into(),
            allowed_tiers: vec!["C".into()],
            now,
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(skipped.is_none());
    let unchanged: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM nodes WHERE task_id = 'task_0' AND status = 'OPEN'
         AND claimed_by IS NULL AND lease_epoch = 0",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(unchanged, 4);

    // 1. Eight concurrent provers claim 32 nodes from two disjoint four-task scopes.
    let mut set = JoinSet::new();
    for p in 0..8_usize {
        let r = repo.clone();
        set.spawn(async move {
            let task_ids: Vec<_> = (p % 2..8)
                .step_by(2)
                .map(|task| format!("task_{task}"))
                .collect();
            let mut claimed = Vec::new();
            for step in 0..5_usize {
                let req = ClaimNextNodeRequest {
                    task_ids: Some(task_ids.clone()),
                    agent_id: format!("prover_{p}:slot1"),
                    member_key: format!("prover_{p}"),
                    model_id: "gpt-6.2-astra".into(),
                    model_family: "openai".into(),
                    harness: "codex".into(),
                    harness_version: "1.0".into(),
                    allowed_tiers: Vec::new(),
                    lease_ttl_seconds: 600.0,
                    initial_activity_ttl_seconds: 300.0,
                    now: now + step as f64 * 0.01,
                    max_active_leases_per_member: None,
                };
                if let Some(lease) = r.claim_next_node(&req).await.expect("claim_next_node") {
                    assert!(
                        task_ids.contains(&lease.task_id),
                        "claim escaped request scope"
                    );
                    claimed.push(lease.node_id);
                }
            }
            claimed
        });
    }
    let mut seen = HashSet::new();
    let mut total_claimed = 0_usize;
    while let Some(res) = set.join_next().await {
        for id in res.expect("prover task join") {
            assert!(seen.insert(id.clone()), "duplicate claim on {id}");
            total_claimed += 1;
        }
    }
    assert_eq!(total_claimed, 32, "all 32 open nodes claimed exactly once");

    // 2. Same-node dual `claim_node` race -> strictly 1 winner and 1 Conflict.
    sqlx::query(
        "INSERT INTO nodes(task_id, node_id, status, statement, imports)
         VALUES ('task_0', 'race_node', 'OPEN', 'True', '[]')",
    )
    .execute(pool.pool())
    .await
    .expect("seed race node");

    let mut race_set = JoinSet::new();
    for idx in 0..8_usize {
        let r = repo.clone();
        race_set.spawn(async move {
            r.claim_node(&ClaimNodeRequest {
                node_id: "race_node".into(),
                agent_id: format!("racer_{idx}:1"),
                member_key: format!("racer_{idx}"),
                model_id: "claude-opus-5-5".into(),
                model_family: "anthropic".into(),
                harness: "claude-code".into(),
                harness_version: "1.0".into(),
                lease_ttl_seconds: 600.0,
                initial_activity_ttl_seconds: 300.0,
                now,
                ..Default::default()
            })
            .await
        });
    }
    let mut winners = Vec::new();
    let mut conflicts = 0_usize;
    while let Some(res) = race_set.join_next().await {
        match res.expect("race join") {
            Ok(lease) => winners.push(lease),
            Err(DataError::Conflict(_)) => conflicts += 1,
            Err(other) => panic!("unexpected race error: {other:?}"),
        }
    }
    assert_eq!(winners.len(), 1, "exactly one winner in dual claim race");
    assert_eq!(conflicts, 7, "all 7 losers receive Conflict");
    let winner = winners.pop().unwrap();

    // 3. Renew lease + optimistic CAS fencing on stale epoch & wrong agent.
    let renewed = repo
        .renew_lease(&RenewLeaseRequest {
            node_id: winner.node_id.clone(),
            agent_id: winner.claimed_by.clone(),
            lease_epoch: Some(winner.lease_epoch),
            lease_ttl_seconds: 500.0,
            now: now + 10.0,
            ..Default::default()
        })
        .await
        .expect("valid renew succeeds");
    // Initial activity deadline (now + 300) caps rolling renewal before first checkpoint.
    assert!((renewed.lease_expires_at.unwrap() - (now + 300.0)).abs() < 1e-6);

    assert!(matches!(
        repo.renew_lease(&RenewLeaseRequest {
            node_id: winner.node_id.clone(),
            agent_id: winner.claimed_by.clone(),
            lease_epoch: Some(winner.lease_epoch + 99),
            lease_ttl_seconds: 500.0,
            now: now + 15.0,
            ..Default::default()
        })
        .await,
        Err(DataError::Conflict(_))
    ));
    assert!(matches!(
        repo.renew_lease(&RenewLeaseRequest {
            node_id: winner.node_id.clone(),
            agent_id: "intruder:1".into(),
            lease_epoch: Some(winner.lease_epoch),
            lease_ttl_seconds: 500.0,
            now: now + 15.0,
            ..Default::default()
        })
        .await,
        Err(DataError::Conflict(_))
    ));

    // 4. Disconnect replay idempotency + trigger-faithful lease release.
    let winner_member = winner.claimed_by.split(':').next().unwrap().to_string();
    let cp_req = SaveCheckpointRequest {
        node_id: winner.node_id.clone(),
        agent_id: winner.claimed_by.clone(),
        member_key: winner_member.clone(),
        lease_epoch: Some(winner.lease_epoch),
        expected_version: Some(winner.version),
        checkpoint_code: String::new(),
        release: true,
        input_tokens: 120,
        output_tokens: 45,
        total_tokens: 165,
        submission_id: Some("sub_cp_001".into()),
        request_digest: Some("digest_aaa".into()),
        now: now + 20.0,
    };
    let mut save_draft = SaveCheckpointRequest {
        checkpoint_code: "by trivial".into(),
        release: false,
        submission_id: None,
        request_digest: None,
        input_tokens: 0,
        output_tokens: 0,
        now: now + 18.0,
        ..cp_req.clone()
    };
    repo.save_checkpoint(&save_draft)
        .await
        .expect("save draft while keeping lease");
    save_draft.checkpoint_code = " \n".into();
    repo.save_checkpoint(&save_draft)
        .await
        .expect("empty heartbeat preserves draft");
    let cp1 = repo
        .save_checkpoint(&cp_req)
        .await
        .expect("first checkpoint");
    assert!(cp1.released);
    assert!(!cp1.replayed);
    assert_eq!(cp1.status, "OPEN");

    // Verify PG trigger `clear_participant_budget` automatically nulled `initial_activity_deadline_at`.
    let init_after: Option<f64> = sqlx::query_scalar(
        "SELECT initial_activity_deadline_at FROM nodes WHERE node_id = 'race_node'",
    )
    .fetch_one(pool.pool())
    .await
    .expect("query budget column");
    assert!(
        init_after.is_none(),
        "clear_participant_budget trigger must null initial_activity_deadline_at on release"
    );

    // Retry AFTER lease release with identical submission_id & digest replays cleanly!
    let cp_replay = repo
        .save_checkpoint(&cp_req)
        .await
        .expect("disconnect replay succeeds even after release");
    assert!(cp_replay.replayed);
    assert_eq!(cp_replay.lease_epoch, cp1.lease_epoch);

    // Same submission_id with mismatched digest MUST fail with Conflict!
    let mut bad_replay = cp_req.clone();
    bad_replay.request_digest = Some("digest_tampered".into());
    assert!(matches!(
        repo.save_checkpoint(&bad_replay).await,
        Err(DataError::Conflict(_))
    ));

    // 5. Re-claim released node, record failure into `negative_cache`, notes, and presence.
    let reclaimed = repo
        .claim_node(&ClaimNodeRequest {
            node_id: "race_node".into(),
            agent_id: "ada:slot2".into(),
            member_key: "ada".into(),
            model_id: "gpt-6.2-astra".into(),
            model_family: "openai".into(),
            harness: "codex".into(),
            harness_version: "1.0".into(),
            lease_ttl_seconds: 600.0,
            initial_activity_ttl_seconds: 300.0,
            now: now + 30.0,
            ..Default::default()
        })
        .await
        .expect("reclaim released node");
    assert_eq!(reclaimed.lease_epoch, winner.lease_epoch + 1);
    assert_eq!(reclaimed.draft_checkpoint.as_deref(), Some("by trivial"));

    let fail_out = repo
        .report_failure(&ReportFailureRequest {
            node_id: "race_node".into(),
            agent_id: "ada:slot2".into(),
            member_key: "ada".into(),
            model_family: "openai".into(),
            lease_epoch: Some(reclaimed.lease_epoch),
            expected_version: Some(reclaimed.version),
            failure_class: "LOCAL_STUCK".into(),
            strategy_fingerprint: "fp_1".into(),
            tried_approach: "simp".into(),
            lean_error_digest: "unsolved goals".into(),
            verifiable_fact: "simp failed".into(),
            recommended_action: "try omega".into(),
            compiler_fact: "error".into(),
            compiler_digest: "unsolved goals".into(),
            input_tokens: 0,
            output_tokens: 0,
            total_tokens: 0,
            release: true,
            submission_id: Some("sub_fail_1".into()),
            request_digest: Some("fail_digest_1".into()),
            now: now + 40.0,
        })
        .await
        .expect("report failure");
    assert!(fail_out.failure_id > 0);
    assert!(fail_out.released);

    let note = repo
        .post_note(&PostNoteRequest {
            task_id: "task_0".into(),
            node_id: Some("race_node".into()),
            author_member: "ada".into(),
            author_role: "prover".into(),
            kind: "proof_idea".into(),
            authority: "member".into(),
            content: "try omega on goal".into(),
            now: now + 45.0,
        })
        .await
        .expect("post note");
    let notes = repo
        .list_notes(&ListNotesQuery {
            task_id: "task_0".into(),
            node_id: Some("race_node".into()),
            kind: None,
            after_note_id: 0,
            limit: 20,
        })
        .await
        .expect("list notes");
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0].note_id, note.note_id);

    repo.report_presence(&ReportPresenceRequest {
        member_key: "ada".into(),
        role: "prover".into(),
        roles: vec!["prover".into()],
        harness: "codex".into(),
        model_id: "gpt-6.2-astra".into(),
        last_action: "report_presence".into(),
        now: now + 50.0,
    })
    .await
    .expect("report presence");

    // 6. Concurrent randomized-order ascending row-lock stress (16 tasks x 10 rounds, ZERO deadlocks!).
    let mut lock_set = JoinSet::new();
    for worker in 0..16_usize {
        let r = repo.clone();
        lock_set.spawn(async move {
            for round in 0..10_usize {
                let mut ids = vec![
                    "node_0_0".to_string(),
                    "node_0_1".to_string(),
                    "node_0_2".to_string(),
                    "node_0_3".to_string(),
                    "race_node".to_string(),
                ];
                if (worker + round) % 2 == 1 {
                    ids.reverse();
                }
                let locked = r
                    .lock_nodes_ascending(&ids)
                    .await
                    .expect("ascending row locks must never deadlock");
                assert_eq!(locked.len(), 5);
                for pair in locked.windows(2) {
                    assert!(pair[0].node_id < pair[1].node_id);
                }
            }
        });
    }
    while let Some(res) = lock_set.join_next().await {
        res.expect("lock worker task");
    }

    // 7. Durable public verification jobs (`verify_draft` / `submit_proof`), budget guard,
    //    `commit_verified_proof` CAS, `merge_version` bump, and post-commit receipt replay.
    sqlx::query(
        "INSERT INTO tasks(task_id, module_name, frozen_statement, imports, backend, status, \
         priority, dispatch_enabled)
         VALUES ('task_leaf', 'Leaf.Mod', 'theorem leaf : True', '[]', 'mock', 'ACTIVE', 50, 1)",
    )
    .execute(pool.pool())
    .await
    .expect("seed leaf task");
    sqlx::query(
        "INSERT INTO nodes(node_id, task_id, statement, imports, status, max_verify_attempts)
         VALUES ('leaf_1', 'task_leaf', 'theorem leaf : True := by sorry', '[]', 'OPEN', 1)",
    )
    .execute(pool.pool())
    .await
    .expect("seed leaf node");

    let leaf_lease = repo
        .claim_node(&ClaimNodeRequest {
            node_id: "leaf_1".into(),
            agent_id: "ada:leaf".into(),
            member_key: "ada".into(),
            model_id: "gpt-6.2-astra".into(),
            model_family: "openai".into(),
            harness: "codex".into(),
            harness_version: "1.0".into(),
            lease_ttl_seconds: 600.0,
            initial_activity_ttl_seconds: 300.0,
            now: now + 60.0,
            ..Default::default()
        })
        .await
        .expect("claim leaf_1");
    // Re-apply max_verify_attempts=1 on active lease (simulating participant budget).
    sqlx::query("UPDATE nodes SET max_verify_attempts = 1 WHERE node_id = 'leaf_1'")
        .execute(pool.pool())
        .await
        .expect("set leaf verify budget");

    let draft_req = EnqueueVerificationJobRequest {
        operation: "verify_draft".into(),
        node_id: "leaf_1".into(),
        agent_id: "ada:leaf".into(),
        member_id: "ada".into(),
        authenticated_member: Some("ada".into()),
        instance_session: None,
        caller_role: Some("prover".into()),
        lease_epoch: Some(leaf_lease.lease_epoch),
        submission_id: Some("sub_draft_1".into()),
        explicit_submission: true,
        request_digest: "draft_digest_1".into(),
        request_json: r#"{"proof_body":"by sorry","helpers":""}"#.into(),
        lease_ttl_seconds: 600.0,
        now: now + 65.0,
    };
    let vj1 = repo
        .enqueue_verification_job(&draft_req)
        .await
        .expect("enqueue verify_draft");
    assert_eq!(vj1.status, "QUEUED");
    assert!(vj1.pending);
    assert_eq!(vj1.node_id, "leaf_1");
    assert!(
        vj1.job_id.starts_with("vj_")
            && vj1.job_id.len() == 35
            && vj1.job_id[3..]
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
        "job_id must use 32-hex CSPRNG format from gen_random_uuid(), got {}",
        vj1.job_id
    );

    // Idempotent retry returns the exact same job_id; tampered digest fails with Conflict.
    let vj1_replay = repo
        .enqueue_verification_job(&draft_req)
        .await
        .expect("replay verify_draft");
    assert_eq!(vj1_replay.job_id, vj1.job_id);

    let mut bad_draft = draft_req.clone();
    bad_draft.request_digest = "draft_digest_tampered".into();
    assert!(matches!(
        repo.enqueue_verification_job(&bad_draft).await,
        Err(DataError::Conflict(_))
    ));

    // Second distinct draft attempt hits max_verify_attempts=1 budget cap.
    let mut second_draft = draft_req.clone();
    second_draft.submission_id = Some("sub_draft_2".into());
    second_draft.request_digest = "draft_digest_2".into();
    assert!(matches!(
        repo.enqueue_verification_job(&second_draft).await,
        Err(DataError::Conflict(_))
    ));

    let fetched_vj = repo
        .get_verification_job(&vj1.job_id, now + 66.0)
        .await
        .expect("get verification job")
        .expect("job exists");
    assert_eq!(fetched_vj.job_id, vj1.job_id);
    assert_eq!(fetched_vj.authenticated_member.as_deref(), Some("ada"));

    // Implicit submission_id on `submit_proof` generates CSPRNG 32-hex `sub_*` and `vj_*`.
    let implicit_proof_vj = repo
        .enqueue_verification_job(&EnqueueVerificationJobRequest {
            operation: "submit_proof".into(),
            node_id: "leaf_1".into(),
            agent_id: "ada:leaf".into(),
            member_id: "ada".into(),
            authenticated_member: Some("ada".into()),
            instance_session: None,
            caller_role: Some("prover".into()),
            lease_epoch: None,
            submission_id: None,
            explicit_submission: false,
            request_digest: "proof_implicit_digest".into(),
            request_json: r#"{"proof_body":"by trivial","helpers":""}"#.into(),
            lease_ttl_seconds: 600.0,
            now: now + 67.0,
        })
        .await
        .expect("enqueue implicit submit_proof");
    assert_ne!(implicit_proof_vj.job_id, vj1.job_id);
    assert!(
        implicit_proof_vj.submission_id.starts_with("sub_")
            && implicit_proof_vj.submission_id.len() == 36
            && implicit_proof_vj.submission_id[4..]
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
        "implicit submission_id must use 32-hex CSPRNG format, got {}",
        implicit_proof_vj.submission_id
    );

    // Commit verified leaf proof -> VERIFIED, merge_version bumped, receipt replay idempotent.
    let commit_req = CommitVerifiedProofRequest {
        node_id: "leaf_1".into(),
        agent_id: "ada:leaf".into(),
        member_key: "ada".into(),
        lease_epoch: leaf_lease.lease_epoch,
        expected_version: leaf_lease.version,
        proof_body: "by trivial".into(),
        helpers: String::new(),
        imports: vec!["Init".into()],
        input_tokens: 200,
        output_tokens: 80,
        total_tokens: 280,
        submission_id: Some("sub_proof_1".into()),
        request_digest: Some("proof_digest_1".into()),
        now: now + 70.0,
    };
    let committed = repo
        .commit_verified_proof(&commit_req)
        .await
        .expect("commit verified proof");
    assert_eq!(committed.status, "VERIFIED");
    assert!(committed.task_ready_for_merge);
    assert_eq!(committed.merge_version, 1);
    assert!(!committed.replayed);

    let committed_replay = repo
        .commit_verified_proof(&commit_req)
        .await
        .expect("replay verified proof receipt");
    assert!(committed_replay.replayed);
    assert_eq!(committed_replay.merge_version, 1);
    assert_eq!(
        session_token_totals(&pool, "leaf_1", leaf_lease.lease_epoch).await,
        (200, 80, 280)
    );

    let budget_after: Option<i32> =
        sqlx::query_scalar("SELECT max_verify_attempts FROM nodes WHERE node_id = 'leaf_1'")
            .fetch_one(pool.pool())
            .await
            .expect("query budget after verify");
    assert!(
        budget_after.is_none(),
        "clear_participant_budget trigger must clear max_verify_attempts on VERIFIED"
    );

    // 8. `submit_skeleton` atomic `keep_hole` rollback under GLOBAL_SCHEDULE vs permitted lease.
    sqlx::query(
        "INSERT INTO tasks(task_id, module_name, frozen_statement, imports, backend, status, \
         priority, dispatch_enabled)
         VALUES ('task_skel', 'Skel.Mod', 'theorem skel : True', '[]', 'mock', 'ACTIVE', 40, 1)",
    )
    .execute(pool.pool())
    .await
    .expect("seed skeleton task");
    sqlx::query(
        "INSERT INTO nodes(node_id, task_id, statement, imports, status)
         VALUES ('skel_parent', 'task_skel', 'theorem skel : True := by sorry', '[]', 'OPEN')",
    )
    .execute(pool.pool())
    .await
    .expect("seed skeleton parent");

    let skel_lease = repo
        .claim_node(&ClaimNodeRequest {
            node_id: "skel_parent".into(),
            agent_id: "ada:skel".into(),
            member_key: "ada".into(),
            model_id: "gpt-6.2-astra".into(),
            model_family: "openai".into(),
            harness: "codex".into(),
            harness_version: "1.0".into(),
            lease_ttl_seconds: 600.0,
            initial_activity_ttl_seconds: 300.0,
            now: now + 80.0,
            ..Default::default()
        })
        .await
        .expect("claim skel_parent");

    // Focus global schedule on another task so `keep_fallback=rollback` aborts atomically.
    sqlx::query(
        "INSERT INTO global_notices(publisher, request_key, audience, body, level, public, \
         action, task_id, created_at, starts_at, expires_at)
         VALUES ('admin', 'rk_focus_1', 'agent', 'Focus task_0', 'info', 1, \
         'focus', 'task_0', $1, $1, $2)",
    )
    .bind(now + 75.0)
    .bind(now + 900.0)
    .execute(pool.pool())
    .await
    .expect("insert focus notice");

    let skel_req = CommitDecompositionRequest {
        operation: "submit_skeleton".into(),
        parent_node_id: "skel_parent".into(),
        agent_id: "ada:skel".into(),
        member_key: "ada".into(),
        lease_epoch: Some(skel_lease.lease_epoch),
        expected_version: Some(skel_lease.version),
        glue_proof: "by have h1 : True := by exact skel_c1; exact h1".into(),
        glue_helpers: String::new(),
        parent_imports: Vec::new(),
        children: vec![
            ChildNodeSpec {
                node_id: "skel_c1".into(),
                hole_name: Some("h1".into()),
                statement: "True".into(),
                difficulty: "hard".into(),
                ..Default::default()
            },
            ChildNodeSpec {
                node_id: "skel_c2".into(),
                hole_name: Some("h2".into()),
                statement: "True".into(),
                difficulty: "chore".into(),
                ..Default::default()
            },
        ],
        shared_child_ids: Vec::new(),
        keep_child_id: Some("skel_c1".into()),
        keep_fallback: "rollback".into(),
        allowed_tiers: Vec::new(),
        max_active_leases_per_member: None,
        lease_ttl_seconds: 600.0,
        initial_activity_ttl_seconds: 300.0,
        input_tokens: 50,
        output_tokens: 25,
        total_tokens: 75,
        submission_id: Some("sub_skel_1".into()),
        request_digest: Some("skel_digest_1".into()),
        now: now + 85.0,
    };
    assert!(matches!(
        repo.commit_decomposition(&skel_req).await,
        Err(DataError::Conflict(_))
    ));
    let parent_status_after_rb: String =
        sqlx::query_scalar("SELECT status FROM nodes WHERE node_id = 'skel_parent'")
            .fetch_one(pool.pool())
            .await
            .expect("query parent after rollback");
    assert_eq!(parent_status_after_rb, "LEASED");
    let orphan_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM nodes WHERE parent_node_id = 'skel_parent'")
            .fetch_one(pool.pool())
            .await
            .expect("query orphan children");
    assert_eq!(orphan_count, 0);

    // Lift focus schedule -> decomposition commits AND atomically leases `skel_c1`.
    sqlx::query("DELETE FROM global_notices")
        .execute(pool.pool())
        .await
        .expect("clear focus notice");
    let skel_ok = repo
        .commit_decomposition(&skel_req)
        .await
        .expect("commit skeleton with keep_hole");
    assert_eq!(skel_ok.status, "DECOMPOSED");
    let kept = skel_ok.kept_claim.as_ref().expect("kept_claim leased");
    assert_eq!(kept.node_id, "skel_c1");
    assert_eq!(kept.lease_epoch, 1);

    let kept_receipt: (Option<String>, Option<i32>) = sqlx::query_as(
        "SELECT kept_node_id, kept_epoch FROM submission_receipts
         WHERE operation = 'submit_skeleton' AND submission_id = 'sub_skel_1'",
    )
    .fetch_one(pool.pool())
    .await
    .expect("query kept receipt");
    assert_eq!(kept_receipt, (Some("skel_c1".into()), Some(1)));

    let skel_replay = repo
        .commit_decomposition(&skel_req)
        .await
        .expect("replay skeleton receipt");
    assert!(skel_replay.replayed);

    // 9. Concurrent parent/shared-child decomposition chaos (8 workers overlapping shared nodes,
    //    ZERO AB-BA deadlocks) + DAG cycle rejection.
    sqlx::query(
        "INSERT INTO tasks(task_id, module_name, frozen_statement, imports, backend, status, \
         priority, dispatch_enabled)
         VALUES ('task_dag', 'Dag.Mod', 'theorem dag : True', '[]', 'mock', 'ACTIVE', 30, 1)",
    )
    .execute(pool.pool())
    .await
    .expect("seed dag task");
    for s in 0..4_usize {
        sqlx::query(
            "INSERT INTO nodes(node_id, task_id, statement, imports, status)
             VALUES ($1, 'task_dag', 'True', '[]', $2)",
        )
        .bind(format!("shared_{s}"))
        .bind(if s == 0 { "VERIFIED" } else { "OPEN" })
        .execute(pool.pool())
        .await
        .expect("seed shared child");
    }
    let mut parent_leases = Vec::new();
    for p in 0..8_usize {
        let pid = format!("par_{p}");
        sqlx::query(
            "INSERT INTO nodes(node_id, task_id, statement, imports, status)
             VALUES ($1, 'task_dag', 'True', '[]', 'OPEN')",
        )
        .bind(&pid)
        .execute(pool.pool())
        .await
        .expect("seed dag parent");
        let lease = repo
            .claim_node(&ClaimNodeRequest {
                node_id: pid,
                agent_id: format!("dag_prover_{p}:1"),
                member_key: format!("dag_prover_{p}"),
                model_id: "gpt-6.2-astra".into(),
                model_family: "openai".into(),
                harness: "codex".into(),
                harness_version: "1.0".into(),
                lease_ttl_seconds: 600.0,
                initial_activity_ttl_seconds: 300.0,
                now: now + 90.0,
                ..Default::default()
            })
            .await
            .expect("claim dag parent");
        parent_leases.push((p, lease));
    }

    let mut decomp_set = JoinSet::new();
    for (p, lease) in parent_leases {
        let r = repo.clone();
        decomp_set.spawn(async move {
            let mut shared = vec![
                format!("shared_{}", p % 4),
                format!("shared_{}", (p + 1) % 4),
                format!("shared_{}", (p + 2) % 4),
            ];
            if p % 2 == 1 {
                shared.reverse();
            }
            // The final parent reuses existing children exclusively.
            let children = if p == 7 {
                Vec::new()
            } else {
                vec![ChildNodeSpec {
                    node_id: format!("par_{p}_c1"),
                    statement: "True".into(),
                    difficulty: "normal".into(),
                    ..Default::default()
                }]
            };
            r.commit_decomposition(&CommitDecompositionRequest {
                operation: "submit_refinement".into(),
                parent_node_id: lease.node_id.clone(),
                agent_id: lease.claimed_by.clone(),
                member_key: format!("dag_prover_{p}"),
                lease_epoch: Some(lease.lease_epoch),
                expected_version: Some(lease.version),
                glue_proof: "by trivial".into(),
                glue_helpers: String::new(),
                parent_imports: Vec::new(),
                children,
                shared_child_ids: shared,
                keep_child_id: None,
                keep_fallback: "rollback".into(),
                allowed_tiers: Vec::new(),
                max_active_leases_per_member: None,
                lease_ttl_seconds: 600.0,
                initial_activity_ttl_seconds: 300.0,
                input_tokens: 10,
                output_tokens: 10,
                total_tokens: 20,
                submission_id: Some(format!("sub_dag_{p}")),
                request_digest: Some(format!("dag_digest_{p}")),
                now: now + 95.0,
            })
            .await
            .expect("concurrent overlapping decomposition must not deadlock")
        });
    }
    let mut decomposed_count = 0;
    while let Some(res) = decomp_set.join_next().await {
        let out = res.expect("decomp worker");
        assert_eq!(out.status, "DECOMPOSED");
        assert_eq!(out.shared_child_ids.len(), 3);
        decomposed_count += 1;
    }
    assert_eq!(decomposed_count, 8);
    // A retained edge to a pruned child must leave the parent a leaf.
    sqlx::query(
        "WITH pruned AS (
            INSERT INTO nodes(node_id, task_id, statement, imports, status)
            VALUES ('shared_pruned', 'task_dag', 'True', '[]', 'PRUNED')
            RETURNING task_id, node_id
         )
         INSERT INTO node_edges(task_id, parent_id, child_id)
         SELECT task_id, 'par_6_c1', node_id FROM pruned",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let dag_summary = repo
        .task_summaries(now + 95.0, &TaskListFilter::default())
        .await
        .unwrap()
        .into_iter()
        .find(|task| task.task_id == "task_dag")
        .unwrap();
    // Seven ordinary leaves and four shared leaves, one already verified.
    assert_eq!(
        (
            dag_summary.total_leaves,
            dag_summary.verified_leaves,
            dag_summary.open_nodes
        ),
        (11, 1, 10)
    );

    // Ancestor cycle guard: child `par_0_c1` referencing its ancestor `par_0` MUST fail!
    let c1_lease = repo
        .claim_node(&ClaimNodeRequest {
            node_id: "par_0_c1".into(),
            agent_id: "ada:cycle".into(),
            member_key: "ada".into(),
            model_id: "gpt-6.2-astra".into(),
            model_family: "openai".into(),
            harness: "codex".into(),
            harness_version: "1.0".into(),
            lease_ttl_seconds: 600.0,
            initial_activity_ttl_seconds: 300.0,
            now: now + 100.0,
            ..Default::default()
        })
        .await
        .expect("claim child for cycle test");
    assert!(matches!(
        repo.commit_decomposition(&CommitDecompositionRequest {
            operation: "submit_refinement".into(),
            parent_node_id: "par_0_c1".into(),
            agent_id: "ada:cycle".into(),
            member_key: "ada".into(),
            lease_epoch: Some(c1_lease.lease_epoch),
            expected_version: Some(c1_lease.version),
            glue_proof: "by trivial".into(),
            glue_helpers: String::new(),
            parent_imports: Vec::new(),
            children: vec![ChildNodeSpec {
                node_id: "par_0_c1_sub".into(),
                statement: "True".into(),
                difficulty: "normal".into(),
                ..Default::default()
            }],
            shared_child_ids: vec!["par_0".into()],
            keep_child_id: None,
            keep_fallback: "rollback".into(),
            allowed_tiers: Vec::new(),
            max_active_leases_per_member: None,
            lease_ttl_seconds: 600.0,
            initial_activity_ttl_seconds: 300.0,
            input_tokens: 0,
            output_tokens: 0,
            total_tokens: 0,
            submission_id: None,
            request_digest: None,
            now: now + 105.0,
        })
        .await,
        Err(DataError::Conflict(_))
    ));

    // 10. Dual-connection concurrent last-two-leaves commit regression test:
    //     Two simultaneous `commit_verified_proof` transactions completing the final two
    //     leaves of a task MUST serialize on the `tasks` row so `merge_version` bumps
    //     EXACTLY ONCE (never lost under PG READ COMMITTED, never double-bumped).
    for round in 0..8_usize {
        let tid = format!("task_last2_{round}");
        let nid_a = format!("last2_a_{round}");
        let nid_b = format!("last2_b_{round}");
        sqlx::query(
            "INSERT INTO tasks(task_id, module_name, frozen_statement, imports, backend, \
             status, priority, dispatch_enabled)
             VALUES ($1, 'Last2.Mod', 'theorem last2 : True', '[]', 'mock', 'ACTIVE', 45, 1)",
        )
        .bind(&tid)
        .execute(pool.pool())
        .await
        .expect("seed last2 task");
        for nid in [&nid_a, &nid_b] {
            sqlx::query(
                "INSERT INTO nodes(node_id, task_id, statement, imports, status)
                 VALUES ($1, $2, 'True', '[]', 'OPEN')",
            )
            .bind(nid)
            .bind(&tid)
            .execute(pool.pool())
            .await
            .expect("seed last2 leaf");
        }
        let lease_a = repo
            .claim_node(&ClaimNodeRequest {
                node_id: nid_a.clone(),
                agent_id: format!("last2_prover_a_{round}:1"),
                member_key: format!("last2_prover_a_{round}"),
                model_id: "gpt-6.2-astra".into(),
                model_family: "openai".into(),
                harness: "codex".into(),
                harness_version: "1.0".into(),
                lease_ttl_seconds: 600.0,
                initial_activity_ttl_seconds: 300.0,
                now: now + 110.0,
                ..Default::default()
            })
            .await
            .expect("claim leaf a");
        let lease_b = repo
            .claim_node(&ClaimNodeRequest {
                node_id: nid_b.clone(),
                agent_id: format!("last2_prover_b_{round}:1"),
                member_key: format!("last2_prover_b_{round}"),
                model_id: "gpt-6.2-astra".into(),
                model_family: "openai".into(),
                harness: "codex".into(),
                harness_version: "1.0".into(),
                lease_ttl_seconds: 600.0,
                initial_activity_ttl_seconds: 300.0,
                now: now + 110.0,
                ..Default::default()
            })
            .await
            .expect("claim leaf b");

        let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(2));
        let mut pair_set = JoinSet::new();
        for (idx, lease) in [lease_a, lease_b].into_iter().enumerate() {
            let r = repo.clone();
            let b = barrier.clone();
            let member = format!("last2_prover_{}_{round}", if idx == 0 { "a" } else { "b" });
            pair_set.spawn(async move {
                b.wait().await;
                r.commit_verified_proof(&CommitVerifiedProofRequest {
                    node_id: lease.node_id,
                    agent_id: lease.claimed_by,
                    member_key: member,
                    lease_epoch: lease.lease_epoch,
                    expected_version: lease.version,
                    proof_body: "by trivial".into(),
                    helpers: String::new(),
                    imports: Vec::new(),
                    input_tokens: 10,
                    output_tokens: 5,
                    total_tokens: 15,
                    submission_id: Some(format!("sub_last2_{round}_{idx}")),
                    request_digest: Some(format!("last2_digest_{round}_{idx}")),
                    now: now + 115.0,
                })
                .await
                .expect("concurrent leaf commit must succeed")
            });
        }
        let mut outcomes = Vec::new();
        while let Some(res) = pair_set.join_next().await {
            outcomes.push(res.expect("leaf commit task"));
        }
        assert_eq!(outcomes.len(), 2);
        let ready_count = outcomes.iter().filter(|o| o.task_ready_for_merge).count();
        assert_eq!(
            ready_count, 1,
            "round {round}: exactly one of the final two concurrent leaves must trigger merge"
        );
        let final_merge_version: i32 =
            sqlx::query_scalar("SELECT merge_version FROM tasks WHERE task_id = $1")
                .bind(&tid)
                .fetch_one(pool.pool())
                .await
                .expect("query final merge_version");
        assert_eq!(
            final_merge_version, 1,
            "round {round}: tasks.merge_version must bump exactly once"
        );
    }

    // 11. Dual-connection concurrent 4-node DAG cycle race (`A->B`, `C->D` with simultaneous
    //     `B->C` and `D->A` shared-child decompositions) MUST serialize via `nodes -> tasks`
    //     so EVERY round yields exactly 1 Ok + 1 Conflict (never forming cycle A->B->C->D->A).
    for round in 0..8_usize {
        let tid = format!("task_cyc4_{round}");
        let nid_a = format!("cyc4_{round}_a");
        let nid_b = format!("cyc4_{round}_b");
        let nid_c = format!("cyc4_{round}_c");
        let nid_d = format!("cyc4_{round}_d");
        sqlx::query(
            "INSERT INTO tasks(task_id, module_name, frozen_statement, imports, backend, \
             status, priority, dispatch_enabled)
             VALUES ($1, 'Cyc4.Mod', 'theorem cyc4 : True', '[]', 'mock', 'ACTIVE', 46, 1)",
        )
        .bind(&tid)
        .execute(pool.pool())
        .await
        .expect("seed cyc4 task");
        sqlx::query(
            "INSERT INTO nodes(node_id, task_id, parent_node_id, statement, imports, status)
             VALUES ($1, $5, NULL, 'True', '[]', 'DECOMPOSED'),
                    ($2, $5, $1,   'True', '[]', 'OPEN'),
                    ($3, $5, NULL, 'True', '[]', 'DECOMPOSED'),
                    ($4, $5, $3,   'True', '[]', 'OPEN')",
        )
        .bind(&nid_a)
        .bind(&nid_b)
        .bind(&nid_c)
        .bind(&nid_d)
        .bind(&tid)
        .execute(pool.pool())
        .await
        .expect("seed cyc4 nodes");

        let lease_b = repo
            .claim_node(&ClaimNodeRequest {
                node_id: nid_b.clone(),
                agent_id: format!("cyc4_b_{round}:1"),
                member_key: format!("cyc4_b_{round}"),
                model_id: "gpt-6.2-astra".into(),
                model_family: "openai".into(),
                harness: "codex".into(),
                harness_version: "1.0".into(),
                lease_ttl_seconds: 600.0,
                initial_activity_ttl_seconds: 300.0,
                now: now + 120.0,
                ..Default::default()
            })
            .await
            .expect("claim cyc4 b");
        let lease_d = repo
            .claim_node(&ClaimNodeRequest {
                node_id: nid_d.clone(),
                agent_id: format!("cyc4_d_{round}:1"),
                member_key: format!("cyc4_d_{round}"),
                model_id: "gpt-6.2-astra".into(),
                model_family: "openai".into(),
                harness: "codex".into(),
                harness_version: "1.0".into(),
                lease_ttl_seconds: 600.0,
                initial_activity_ttl_seconds: 300.0,
                now: now + 120.0,
                ..Default::default()
            })
            .await
            .expect("claim cyc4 d");

        let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(2));
        let mut cyc_set = JoinSet::new();
        for (lease, shared_target, child_suffix, member) in [
            (lease_b, nid_c.clone(), "bc", format!("cyc4_b_{round}")),
            (lease_d, nid_a.clone(), "da", format!("cyc4_d_{round}")),
        ] {
            let r = repo.clone();
            let b = barrier.clone();
            cyc_set.spawn(async move {
                b.wait().await;
                r.commit_decomposition(&CommitDecompositionRequest {
                    operation: "submit_refinement".into(),
                    parent_node_id: lease.node_id.clone(),
                    agent_id: lease.claimed_by,
                    member_key: member,
                    lease_epoch: Some(lease.lease_epoch),
                    expected_version: Some(lease.version),
                    glue_proof: "by trivial".into(),
                    glue_helpers: String::new(),
                    parent_imports: Vec::new(),
                    children: vec![ChildNodeSpec {
                        node_id: format!("cyc4_{round}_{child_suffix}_leaf"),
                        statement: "True".into(),
                        difficulty: "normal".into(),
                        ..Default::default()
                    }],
                    shared_child_ids: vec![shared_target],
                    keep_child_id: None,
                    keep_fallback: "rollback".into(),
                    allowed_tiers: Vec::new(),
                    max_active_leases_per_member: None,
                    lease_ttl_seconds: 600.0,
                    initial_activity_ttl_seconds: 300.0,
                    input_tokens: 0,
                    output_tokens: 0,
                    total_tokens: 0,
                    submission_id: None,
                    request_digest: None,
                    now: now + 125.0,
                })
                .await
            });
        }
        let mut ok_count = 0;
        let mut conflict_count = 0;
        while let Some(res) = cyc_set.join_next().await {
            match res.expect("cyc4 task") {
                Ok(_) => ok_count += 1,
                Err(DataError::Conflict(_)) => conflict_count += 1,
                Err(other) => panic!("round {round}: unexpected error {other:?}"),
            }
        }
        assert_eq!(
            (ok_count, conflict_count),
            (1, 1),
            "round {round}: 4-node concurrent DAG cycle must allow exactly 1 commit and reject 1"
        );
    }

    // 12. `hole_dependencies` subset enforcement & `keep_hole` lease governance:
    //     `KEEP_TIER_CHANGED` (rollback + open fallback), `INSTANCE_STOPPING`, and
    //     `LEASE_LIMIT_REACHED`.
    sqlx::query(
        "INSERT INTO tasks(task_id, module_name, frozen_statement, imports, backend, \
         status, priority, dispatch_enabled)
         VALUES ('task_gov', 'Gov.Mod', 'theorem gov : True', '[]', 'mock', 'ACTIVE', 47, 1)",
    )
    .execute(pool.pool())
    .await
    .expect("seed gov task");
    sqlx::query(
        "INSERT INTO nodes(node_id, task_id, statement, imports, depends_on, status, min_tier)
         VALUES ('gov_dep_ok', 'task_gov', 'True', '[]', '[]', 'VERIFIED', NULL),
                ('gov_parent', 'task_gov', 'True', '[]', '[\"gov_dep_ok\"]', 'OPEN', 'A'),
                ('gov_other',  'task_gov', 'True', '[]', '[]', 'OPEN', NULL)",
    )
    .execute(pool.pool())
    .await
    .expect("seed gov nodes");

    let gov_lease = repo
        .claim_node(&ClaimNodeRequest {
            node_id: "gov_parent".into(),
            agent_id: "gov_member:1".into(),
            member_key: "gov_member".into(),
            model_id: "gpt-6.2-astra".into(),
            model_family: "openai".into(),
            harness: "codex".into(),
            harness_version: "1.0".into(),
            lease_ttl_seconds: 600.0,
            initial_activity_ttl_seconds: 300.0,
            now: now + 130.0,
            ..Default::default()
        })
        .await
        .expect("claim gov_parent");

    let base_gov_req = CommitDecompositionRequest {
        operation: "submit_skeleton".into(),
        parent_node_id: "gov_parent".into(),
        agent_id: "gov_member:1".into(),
        member_key: "gov_member".into(),
        lease_epoch: Some(gov_lease.lease_epoch),
        expected_version: Some(gov_lease.version),
        glue_proof: "by exact gov_c1".into(),
        glue_helpers: String::new(),
        parent_imports: Vec::new(),
        children: vec![ChildNodeSpec {
            node_id: "gov_c1".into(),
            hole_name: Some("h1".into()),
            statement: "True".into(),
            depends_on: vec!["gov_dep_ok".into()],
            difficulty: "hard".into(),
            ..Default::default()
        }],
        shared_child_ids: Vec::new(),
        keep_child_id: Some("gov_c1".into()),
        keep_fallback: "rollback".into(),
        allowed_tiers: vec!["S".into(), "A".into()],
        max_active_leases_per_member: Some(4),
        lease_ttl_seconds: 600.0,
        initial_activity_ttl_seconds: 300.0,
        input_tokens: 10,
        output_tokens: 10,
        total_tokens: 20,
        submission_id: Some("sub_gov_1".into()),
        request_digest: Some("gov_digest_1".into()),
        now: now + 135.0,
    };

    // 12a. `hole_dependencies` outside parent's declared `depends_on` MUST fail.
    let mut bad_dep_req = base_gov_req.clone();
    bad_dep_req.children[0].depends_on = vec!["gov_not_declared".into()];
    assert!(matches!(
        repo.commit_decomposition(&bad_dep_req).await,
        Err(DataError::Conflict(_))
    ));

    // 12b. `KEEP_TIER_CHANGED` rollback retains parent lease when tier is no longer allowed.
    let mut tier_rb_req = base_gov_req.clone();
    tier_rb_req.allowed_tiers = vec!["B".into(), "C".into()];
    assert!(matches!(
        repo.commit_decomposition(&tier_rb_req).await,
        Err(DataError::Conflict(_))
    ));

    // 12c. `INSTANCE_STOPPING` (`prover_instances.enabled = 0`) rolls back keep_hole lease.
    sqlx::query(
        "INSERT INTO prover_instances(member_id, slot, agent_id, enabled, session_hash, \
         issuer_hash, last_seen_at)
         VALUES ('gov_member', 1, 'gov_member:1', 0, 'gov_sess', 'gov_iss', $1)",
    )
    .bind(now + 130.0)
    .execute(pool.pool())
    .await
    .expect("seed stopping prover instance");
    assert!(matches!(
        repo.commit_decomposition(&base_gov_req).await,
        Err(DataError::Conflict(_))
    ));
    sqlx::query("UPDATE prover_instances SET enabled = 1 WHERE agent_id = 'gov_member:1'")
        .execute(pool.pool())
        .await
        .expect("re-enable prover instance");

    // 12d. `LEASE_LIMIT_REACHED`: another active lease for `gov_member` hits cap = 1.
    let _other_lease = repo
        .claim_node(&ClaimNodeRequest {
            node_id: "gov_other".into(),
            agent_id: "gov_member:2".into(),
            member_key: "gov_member".into(),
            model_id: "gpt-6.2-astra".into(),
            model_family: "openai".into(),
            harness: "codex".into(),
            harness_version: "1.0".into(),
            lease_ttl_seconds: 600.0,
            initial_activity_ttl_seconds: 300.0,
            now: now + 131.0,
            ..Default::default()
        })
        .await
        .expect("claim gov_other");
    let mut cap_req = base_gov_req.clone();
    cap_req.max_active_leases_per_member = Some(1);
    assert!(matches!(
        repo.commit_decomposition(&cap_req).await,
        Err(DataError::Conflict(_))
    ));

    // 12e. `KEEP_TIER_CHANGED` with `keep_fallback = "open"` commits and leaves child OPEN.
    let mut tier_open_req = base_gov_req;
    tier_open_req.allowed_tiers = vec!["B".into(), "C".into()];
    tier_open_req.keep_fallback = "open".into();
    let gov_open = repo
        .commit_decomposition(&tier_open_req)
        .await
        .expect("keep_fallback=open commits under KEEP_TIER_CHANGED");
    assert_eq!(gov_open.status, "DECOMPOSED");
    assert!(gov_open.kept_claim.is_none());
    assert_eq!(gov_open.keep_status.as_deref(), Some("OPEN"));
    assert_eq!(gov_open.keep_reason.as_deref(), Some("KEEP_TIER_CHANGED"));

    // 13. Explicit submission retry & terminal worker-verdict sync parity
    //     (`proofmesh/service.py:3908-3918` + `_sync_terminal_verification_job`):
    //     resumable FAILED jobs (`retryable=true`, `verification_pending=true`, `TRANSPORT`)
    //     MUST sync settled worker verdicts first and reset back to `QUEUED` under an active
    //     lease without double-charging `verify_attempts_used`, while capped `ENV_FAULT`,
    //     `COMPILE_ERROR`, `exception_type`, and expired leases MUST NOT requeue.
    sqlx::query(
        "INSERT INTO tasks(task_id, module_name, frozen_statement, imports, backend, \
         status, priority, dispatch_enabled)
         VALUES ('task_retry', 'Retry.Mod', 'theorem retry_ok : True', '[]', 'mock', \
                 'ACTIVE', 48, 1)",
    )
    .execute(pool.pool())
    .await
    .expect("seed retry task");
    sqlx::query(
        "INSERT INTO nodes(node_id, task_id, statement, imports, status)
         VALUES ('retry_leaf', 'task_retry', 'True', '[]', 'OPEN')",
    )
    .execute(pool.pool())
    .await
    .expect("seed retry leaf");

    let retry_lease = repo
        .claim_node(&ClaimNodeRequest {
            node_id: "retry_leaf".into(),
            agent_id: "ada:retry".into(),
            member_key: "ada".into(),
            model_id: "gpt-6.2-astra".into(),
            model_family: "openai".into(),
            harness: "codex".into(),
            harness_version: "1.0".into(),
            lease_ttl_seconds: 600.0,
            initial_activity_ttl_seconds: 300.0,
            now: now + 140.0,
            ..Default::default()
        })
        .await
        .expect("claim retry_leaf");
    sqlx::query(
        "UPDATE nodes SET max_verify_attempts = 1, session_deadline_at = $1 \
         WHERE node_id = 'retry_leaf'",
    )
    .bind(now + 440.0)
    .execute(pool.pool())
    .await
    .expect("configure retry_leaf budget");

    let retry_req = EnqueueVerificationJobRequest {
        operation: "verify_draft".into(),
        node_id: "retry_leaf".into(),
        agent_id: "ada:retry".into(),
        member_id: "ada".into(),
        authenticated_member: Some("ada".into()),
        instance_session: None,
        caller_role: Some("prover".into()),
        lease_epoch: Some(retry_lease.lease_epoch),
        submission_id: Some("sub_retry_oom".into()),
        explicit_submission: true,
        request_digest: "retry_oom_digest".into(),
        request_json: r#"{"helpers":"","proof_body":"by trivial"}"#.into(),
        lease_ttl_seconds: 600.0,
        now: now + 145.0,
    };
    let retry_vj = repo
        .enqueue_verification_job(&retry_req)
        .await
        .expect("enqueue retry_leaf draft");
    assert_eq!(retry_vj.status, "QUEUED");

    // 13a. Park public job on ENV_FAULT (`verification_pending=true`), then settle worker
    //      job to FAILED + RESOURCE_LIMIT + retryable=true; polling must sync receipt.
    let parked_json = serde_json::json!({
        "ok": false,
        "execution_class": "ENV_FAULT",
        "verification_pending": true,
        "environment_unavailable": true,
        "failure_stage": "worker_exec",
        "failure_source": "verifier",
        "diagnostic_locations": [{"line": 1}],
        "budget": {"remaining_seconds": 999},
    })
    .to_string();
    sqlx::query(
        "UPDATE public_verification_jobs \
         SET status = 'FAILED', request_json = NULL, result_json = $1 \
         WHERE job_id = $2",
    )
    .bind(&parked_json)
    .bind(&retry_vj.job_id)
    .execute(pool.pool())
    .await
    .expect("park public job");

    let oom_verdict = serde_json::json!({
        "ok": false,
        "execution_class": "RESOURCE_LIMIT",
        "retryable": true,
        "counts_toward_job_outcome": false,
        "errors": ["RESOURCE_LIMIT: OOM escalation unavailable"],
        "suggested_action": "Provision a larger trusted verifier or increase the retry budget.",
    })
    .to_string();
    sqlx::query(
        "INSERT INTO verification_jobs( \
             job_id, kind, backend, status, source, created_at, execution_class, result_json, \
             node_id, submission_operation, submission_member_id, submission_agent_id, \
             submission_lease_epoch, submission_id, submission_request_digest \
         ) VALUES ( \
             'wvj_oom_1', 'L1', 'mock', 'FAILED', 'by trivial', $1, 'RESOURCE_LIMIT', $2, \
             'retry_leaf', 'verify_draft', 'ada', 'ada:retry', $3, 'sub_retry_oom', \
             'retry_oom_digest' \
         )",
    )
    .bind(now + 146.0)
    .bind(&oom_verdict)
    .bind(retry_lease.lease_epoch)
    .execute(pool.pool())
    .await
    .expect("seed settled OOM worker job");

    let synced_poll = repo
        .get_verification_job(&retry_vj.job_id, now + 150.0)
        .await
        .expect("poll parked job")
        .expect("job exists");
    assert_eq!(synced_poll.status, "FAILED");
    assert!(!synced_poll.pending);
    let synced_val: serde_json::Value =
        serde_json::from_str(synced_poll.result_json.as_deref().expect("result_json"))
            .expect("valid json");
    assert_eq!(synced_val["execution_class"], "RESOURCE_LIMIT");
    assert_eq!(synced_val["retryable"], true);
    assert!(synced_val.get("verification_pending").is_none());
    assert!(synced_val.get("failure_stage").is_none());
    assert!(synced_val.get("diagnostic_locations").is_none());
    assert_eq!(synced_val["budget"]["verify_attempts_used"], 1);
    assert_eq!(synced_val["budget"]["max_verify_attempts"], 1);

    let attempt_state_after_sync: String = sqlx::query_scalar(
        "SELECT state FROM submission_attempts \
         WHERE operation = 'verify_draft' AND member_id = 'ada' AND agent_id = 'ada:retry' \
           AND node_id = 'retry_leaf' AND lease_epoch = $1 AND submission_id = 'sub_retry_oom'",
    )
    .bind(retry_lease.lease_epoch)
    .fetch_one(pool.pool())
    .await
    .expect("query attempt state after sync");
    assert_eq!(attempt_state_after_sync, "FAILED");

    // 13b. Explicit resubmission of the same `(lease_epoch, submission_id)` while lease is
    //      active MUST reset the row to `QUEUED` (same `job_id`, `pending=true`), reset
    //      `submission_attempts.state='QUEUED'`, and preserve `verify_attempts_used = 1`.
    let mut retry_req_2 = retry_req.clone();
    retry_req_2.now = now + 155.0;
    let requeued = repo
        .enqueue_verification_job(&retry_req_2)
        .await
        .expect("requeue retryable OOM submission");
    assert_eq!(requeued.job_id, retry_vj.job_id);
    assert_eq!(requeued.status, "QUEUED");
    assert!(requeued.pending);
    assert!(requeued.result_json.is_none());

    let used_after_requeue: i32 =
        sqlx::query_scalar("SELECT verify_attempts_used FROM nodes WHERE node_id = 'retry_leaf'")
            .fetch_one(pool.pool())
            .await
            .expect("query verify_attempts_used");
    let attempt_state_requeued: String = sqlx::query_scalar(
        "SELECT state FROM submission_attempts \
         WHERE operation = 'verify_draft' AND member_id = 'ada' AND agent_id = 'ada:retry' \
           AND node_id = 'retry_leaf' AND lease_epoch = $1 AND submission_id = 'sub_retry_oom'",
    )
    .bind(retry_lease.lease_epoch)
    .fetch_one(pool.pool())
    .await
    .expect("query attempt state after requeue");
    let stored_req_json: Option<String> =
        sqlx::query_scalar("SELECT request_json FROM public_verification_jobs WHERE job_id = $1")
            .bind(&retry_vj.job_id)
            .fetch_one(pool.pool())
            .await
            .expect("query request_json after requeue");
    assert_eq!(
        used_after_requeue, 1,
        "retry must not double-charge draft budget"
    );
    assert_eq!(attempt_state_requeued, "QUEUED");
    assert_eq!(
        stored_req_json.as_deref(),
        Some(retry_req.request_json.as_str())
    );

    // 13c. Parked job whose worker settled to capped ENV_FAULT (`retryable=false`) MUST sync
    //      and stay FAILED on resubmission (never requeued).
    sqlx::query(
        "UPDATE public_verification_jobs \
         SET status = 'FAILED', request_json = NULL, result_json = $1 \
         WHERE job_id = $2",
    )
    .bind(&parked_json)
    .bind(&retry_vj.job_id)
    .execute(pool.pool())
    .await
    .expect("re-park job for ENV_FAULT cap test");
    let capped_env = serde_json::json!({
        "ok": false,
        "execution_class": "ENV_FAULT",
        "retryable": false,
        "counts_toward_job_outcome": false,
        "suggested_action": "ENV_FAULT retry cap reached.",
    })
    .to_string();
    sqlx::query(
        "INSERT INTO verification_jobs( \
             job_id, kind, backend, status, source, created_at, execution_class, result_json, \
             node_id, submission_operation, submission_member_id, submission_agent_id, \
             submission_lease_epoch, submission_id, submission_request_digest \
         ) VALUES ( \
             'wvj_env_cap_2', 'L1', 'mock', 'FAILED', 'by trivial', $1, 'ENV_FAULT', $2, \
             'retry_leaf', 'verify_draft', 'ada', 'ada:retry', $3, 'sub_retry_oom', \
             'retry_oom_digest' \
         )",
    )
    .bind(now + 158.0)
    .bind(&capped_env)
    .bind(retry_lease.lease_epoch)
    .execute(pool.pool())
    .await
    .expect("seed capped ENV_FAULT worker job");

    let mut capped_retry = retry_req.clone();
    capped_retry.now = now + 160.0;
    let capped_out = repo
        .enqueue_verification_job(&capped_retry)
        .await
        .expect("resubmit capped ENV_FAULT");
    assert_eq!(capped_out.status, "FAILED");
    assert!(!capped_out.pending);
    let capped_val: serde_json::Value =
        serde_json::from_str(capped_out.result_json.as_deref().expect("capped result"))
            .expect("valid json");
    assert_eq!(capped_val["execution_class"], "ENV_FAULT");
    assert_eq!(capped_val["retryable"], false);
    assert!(capped_val.get("verification_pending").is_none());

    // 13d. FAILED with non-empty `exception_type` MUST NOT requeue even if `retryable=true`.
    sqlx::query(
        "UPDATE public_verification_jobs \
         SET status = 'FAILED', exception_type = 'RuntimeError', \
             result_json = '{\"ok\":false,\"retryable\":true}' \
         WHERE job_id = $1",
    )
    .bind(&retry_vj.job_id)
    .execute(pool.pool())
    .await
    .expect("set exception_type on public job");
    let exc_out = repo
        .enqueue_verification_job(&capped_retry)
        .await
        .expect("resubmit job with exception_type");
    assert_eq!(exc_out.status, "FAILED");
    assert!(!exc_out.pending);

    // 13e. FAILED with `execution_class = "TRANSPORT"` (even when `retryable=false`) MUST requeue.
    sqlx::query(
        "UPDATE public_verification_jobs \
         SET status = 'FAILED', exception_type = NULL, \
             result_json = '{\"ok\":false,\"execution_class\":\"TRANSPORT\",\"retryable\":false}' \
         WHERE job_id = $1",
    )
    .bind(&retry_vj.job_id)
    .execute(pool.pool())
    .await
    .expect("set TRANSPORT failure");
    let transport_requeued = repo
        .enqueue_verification_job(&capped_retry)
        .await
        .expect("requeue TRANSPORT failure");
    assert_eq!(transport_requeued.status, "QUEUED");
    assert!(transport_requeued.pending);

    // 13f. Resubmitting a retryable FAILED job AFTER lease expiry MUST fail with Conflict.
    sqlx::query(
        "UPDATE public_verification_jobs \
         SET status = 'FAILED', exception_type = NULL, \
             result_json = '{\"ok\":false,\"execution_class\":\"RESOURCE_LIMIT\",\"retryable\":true}' \
         WHERE job_id = $1",
    )
    .bind(&retry_vj.job_id)
    .execute(pool.pool())
    .await
    .expect("set retryable failure for expiry test");
    let mut expired_retry = retry_req;
    expired_retry.now = now + 5000.0;
    assert!(matches!(
        repo.enqueue_verification_job(&expired_retry).await,
        Err(DataError::Conflict(_))
    ));

    // 7. Read-only McpReadRepository queries (`get_task_scope` & `get_task_overview_bundle`).
    let scope = repo
        .get_task_scope("task_0")
        .await
        .expect("get_task_scope")
        .expect("task_0 scope");
    assert_eq!(scope.task_id, "task_0");
    assert_eq!(scope.module_name, "Chaos.Task0");
    assert!(repo
        .get_task_scope("missing_task")
        .await
        .expect("missing scope")
        .is_none());

    let bundle = repo
        .get_task_overview_bundle("task_0", now + 6000.0)
        .await
        .expect("get_task_overview_bundle")
        .expect("task_0 bundle");
    assert_eq!(bundle.task.task_id, "task_0");
    assert!(bundle.nodes.len() >= 5);
    assert!(bundle.nodes.iter().any(|n| n.node_id == "race_node"));
    assert!(!bundle.recent_notes.is_empty());

    // Exercise exploration_settings, replan_proposals, and malformed candidate JSON resilience.
    sqlx::query(
        "INSERT INTO exploration_settings(task_id, enabled, max_active, draft_limit, drafts_used)
         VALUES ('task_0', 1, 3, 5, 1)",
    )
    .execute(pool.pool())
    .await
    .expect("seed exploration_settings");
    sqlx::query(
        "INSERT INTO explorations(
             work_id, task_id, node_id, version, direction, delegated_by, planner_agent,
             operations, minutes, token_budget, status, epoch, created_at
         ) VALUES (9001, 'task_0', 'race_node', 1, 'dir', 'pl', 'pl', '[]', 30, 1000, 'CANDIDATE', 1, $1)",
    )
    .bind(now)
    .execute(pool.pool())
    .await
    .expect("seed exploration");
    sqlx::query(
        "INSERT INTO exploration_events(
             work_id, operator, agent, epoch, kind, content, candidate, created_at
         ) VALUES (9001, 'ada', 'ada', 1, 'candidate', 'bad json', '{\"a\":', $1)",
    )
    .bind(now)
    .execute(pool.pool())
    .await
    .expect("seed malformed candidate event");
    sqlx::query(
        "INSERT INTO explorations(
             work_id, task_id, node_id, version, direction, delegated_by, planner_agent,
             operations, minutes, token_budget, status, epoch, created_at
         ) VALUES (9002, 'task_0', 'race_node', 1, 'dir2', 'pl', 'pl', '[]', 30, 1000, 'CANDIDATE', 1, $1)",
    )
    .bind(now)
    .execute(pool.pool())
    .await
    .expect("seed valid exploration");
    sqlx::query(
        "INSERT INTO exploration_events(
             work_id, operator, agent, epoch, kind, content, candidate, created_at
         ) VALUES (
             9002, 'ada', 'ada', 1, 'candidate', 'valid candidate',
             '{\"target_node_id\":\"race_node\",\"ancestor_versions\":{\"race_node\":\"1\"},\"keep_children\":[]}',
             $1
         )",
    )
    .bind(now)
    .execute(pool.pool())
    .await
    .expect("seed valid candidate event");
    sqlx::query(
        "INSERT INTO explorations(
             work_id, task_id, node_id, version, direction, delegated_by, planner_agent,
             operations, minutes, token_budget, status, epoch, created_at
         ) VALUES (9003, 'task_0', 'race_node', 1, 'dir3', 'pl', 'pl', '[]', 30, 1000, 'CANDIDATE', 1, $1)",
    )
    .bind(now)
    .execute(pool.pool())
    .await
    .expect("seed stale-version exploration");
    sqlx::query(
        "INSERT INTO exploration_events(
             work_id, operator, agent, epoch, kind, content, candidate, created_at
         ) VALUES (
             9003, 'ada', 'ada', 1, 'candidate', 'stale candidate',
             '{\"target_node_id\":\"race_node\",\"ancestor_versions\":{\"race_node\":\"99\"},\"keep_children\":[]}',
             $1
         )",
    )
    .bind(now)
    .execute(pool.pool())
    .await
    .expect("seed stale candidate event");
    sqlx::query(
        "INSERT INTO failure_aggregates(
             task_id, node_version, failure_class, prerequisite, status,
             failure_count, streak_count, pause_threshold, created_at, updated_at
         ) VALUES
             ('task_0', 1, 'MISSING_HYPOTHESIS', 'H_open', 'OPEN', 1, 1, 3, $1, $1),
             ('task_0', 1, 'MISSING_MATHLIB_LEMMA', 'M_paused', 'PAUSED', 3, 3, 3, $1 - 10.0, $1 - 10.0)",
    )
    .bind(now)
    .execute(pool.pool())
    .await
    .expect("seed failure_aggregates");
    sqlx::query(
        "INSERT INTO replan_proposals(
             proposal_id, task_id, target_node_id, proposer_member, status,
             child_specs, glue_proof, rationale, target_version, created_at
         ) VALUES ('pg-prop-1', 'task_0', 'race_node', 'ada', 'PENDING', '[]', 'trivial', 'r', 1, $1)",
    )
    .bind(now)
    .execute(pool.pool())
    .await
    .expect("seed replan_proposal");

    let rich_bundle = repo
        .get_task_overview_bundle("task_0", now + 6000.0)
        .await
        .expect("overview with exploration & malformed candidate must not fail")
        .expect("task_0 rich bundle");
    let exp = rich_bundle.exploration.expect("exploration settings");
    assert!(exp.enabled);
    assert_eq!(exp.pending_decisions, 2);
    assert_eq!(rich_bundle.pending_proposals.len(), 1);
    assert_eq!(rich_bundle.failure_aggregates.len(), 2);
    assert_eq!(rich_bundle.failure_aggregates[0].status, "PAUSED");
    member_quota::check_member_fence(&pool, &repo, now + 7000.).await;

    // Clean teardown.
    pool.close().await;
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
        .await
        .expect("connect admin pool");
    sqlx::query(&format!("DROP SCHEMA IF EXISTS \"{schema}\" CASCADE"))
        .execute(admin.pool())
        .await
        .expect("drop test schema");
    admin.close().await;
}

async fn session_token_totals(pool: &PgPoolHandle, node_id: &str, epoch: i32) -> (i64, i64, i64) {
    sqlx::query_as(
        "SELECT reported_input_tokens::bigint, reported_output_tokens::bigint,
                reported_total_tokens::bigint
         FROM contribution_sessions
         WHERE node_id = $1 AND lease_epoch = $2",
    )
    .bind(node_id)
    .bind(epoch)
    .fetch_one(pool.pool())
    .await
    .expect("query contribution token totals")
}

#[tokio::test]
async fn postgres_mcp_writes_preserve_reported_token_totals() {
    let Some(dsn) = test_dsn() else {
        return;
    };
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let schema = format!("pm_n5_{}_{}", std::process::id(), nanos % 1_000_000_000);
    bootstrap::migrate(&PgPoolConfig::new(&dsn).with_schema(&schema)).await;

    let pool = PgPoolHandle::connect(&PgPoolConfig {
        max_connections: 4,
        acquire_timeout: Duration::from_secs(10),
        statement_timeout: Some(Duration::from_secs(15)),
        ..PgPoolConfig::new(&dsn).with_schema(&schema)
    })
    .await
    .expect("connect test schema");
    let repo = PgRepositories::new(pool.clone())
        .with_notify_channel(queue_channel_for_schema(Some(&schema)));
    let now = 1_700_000_000.0;

    sqlx::query(
        "INSERT INTO tasks(task_id, module_name, frozen_statement, imports, backend, priority)
         VALUES ('task_tokens', 'Tokens.Task', 'True', '[]', 'lean', 10)",
    )
    .execute(pool.pool())
    .await
    .expect("seed token task");
    for node_id in ["checkpoint_node", "failure_node", "decomp_node"] {
        sqlx::query(
            "INSERT INTO nodes(task_id, node_id, status, statement, imports)
             VALUES ('task_tokens', $1, 'OPEN', 'True', '[]')",
        )
        .bind(node_id)
        .execute(pool.pool())
        .await
        .expect("seed token node");
    }

    let checkpoint_lease = repo
        .claim_node(&ClaimNodeRequest {
            node_id: "checkpoint_node".into(),
            agent_id: "ada:cp".into(),
            member_key: "ada".into(),
            lease_ttl_seconds: 600.0,
            initial_activity_ttl_seconds: 300.0,
            now,
            ..Default::default()
        })
        .await
        .expect("claim checkpoint node");
    let checkpoint = SaveCheckpointRequest {
        node_id: "checkpoint_node".into(),
        agent_id: "ada:cp".into(),
        member_key: "ada".into(),
        lease_epoch: Some(checkpoint_lease.lease_epoch),
        expected_version: Some(checkpoint_lease.version),
        checkpoint_code: "by trivial".into(),
        release: true,
        input_tokens: 120,
        output_tokens: 45,
        total_tokens: 200,
        submission_id: Some("sub_cp_tokens".into()),
        request_digest: Some("cp_tokens_digest".into()),
        now: now + 10.0,
    };
    repo.save_checkpoint(&checkpoint)
        .await
        .expect("save checkpoint with explicit total");
    assert_eq!(
        session_token_totals(&pool, "checkpoint_node", checkpoint_lease.lease_epoch).await,
        (120, 45, 200)
    );
    repo.save_checkpoint(&checkpoint)
        .await
        .expect("replay checkpoint with explicit total");
    assert_eq!(
        session_token_totals(&pool, "checkpoint_node", checkpoint_lease.lease_epoch).await,
        (120, 45, 200)
    );

    let failure_lease = repo
        .claim_node(&ClaimNodeRequest {
            node_id: "failure_node".into(),
            agent_id: "ada:fail".into(),
            member_key: "ada".into(),
            lease_ttl_seconds: 600.0,
            initial_activity_ttl_seconds: 300.0,
            now,
            ..Default::default()
        })
        .await
        .expect("claim failure node");
    let failure_base = ReportFailureRequest {
        node_id: "failure_node".into(),
        agent_id: "ada:fail".into(),
        member_key: "ada".into(),
        model_family: "openai".into(),
        lease_epoch: Some(failure_lease.lease_epoch),
        expected_version: Some(failure_lease.version),
        failure_class: "LOCAL_STUCK".into(),
        strategy_fingerprint: "fp_tokens".into(),
        tried_approach: "simp".into(),
        input_tokens: 10,
        output_tokens: 20,
        total_tokens: 55,
        release: false,
        submission_id: Some("sub_fail_tokens_1".into()),
        request_digest: Some("fail_tokens_digest_1".into()),
        now: now + 20.0,
        ..Default::default()
    };
    repo.report_failure(&failure_base)
        .await
        .expect("report failure while keeping lease");
    assert_eq!(
        session_token_totals(&pool, "failure_node", failure_lease.lease_epoch).await,
        (10, 20, 55)
    );

    let mut failure_close = failure_base;
    failure_close.release = true;
    failure_close.submission_id = Some("sub_fail_tokens_2".into());
    failure_close.request_digest = Some("fail_tokens_digest_2".into());
    failure_close.input_tokens = 30;
    failure_close.output_tokens = 40;
    failure_close.total_tokens = 100;
    failure_close.now = now + 30.0;
    repo.report_failure(&failure_close)
        .await
        .expect("report failure and release lease");
    assert_eq!(
        session_token_totals(&pool, "failure_node", failure_lease.lease_epoch).await,
        (40, 60, 155)
    );
    repo.report_failure(&failure_close)
        .await
        .expect("replay closing failure request");
    assert_eq!(
        session_token_totals(&pool, "failure_node", failure_lease.lease_epoch).await,
        (40, 60, 155)
    );

    let decomp_lease = repo
        .claim_node(&ClaimNodeRequest {
            node_id: "decomp_node".into(),
            agent_id: "ada:decomp".into(),
            member_key: "ada".into(),
            lease_ttl_seconds: 600.0,
            initial_activity_ttl_seconds: 300.0,
            now,
            ..Default::default()
        })
        .await
        .expect("claim decomposition node");
    let decomposition = CommitDecompositionRequest {
        operation: "submit_skeleton".into(),
        parent_node_id: "decomp_node".into(),
        agent_id: "ada:decomp".into(),
        member_key: "ada".into(),
        lease_epoch: Some(decomp_lease.lease_epoch),
        expected_version: Some(decomp_lease.version),
        glue_proof: "by exact token_child".into(),
        glue_helpers: String::new(),
        parent_imports: Vec::new(),
        children: vec![ChildNodeSpec {
            node_id: "token_child".into(),
            statement: "True".into(),
            difficulty: "normal".into(),
            ..Default::default()
        }],
        shared_child_ids: Vec::new(),
        keep_child_id: None,
        keep_fallback: "rollback".into(),
        allowed_tiers: Vec::new(),
        max_active_leases_per_member: None,
        lease_ttl_seconds: 600.0,
        initial_activity_ttl_seconds: 300.0,
        input_tokens: 50,
        output_tokens: 25,
        total_tokens: 90,
        submission_id: Some("sub_decomp_tokens".into()),
        request_digest: Some("decomp_tokens_digest".into()),
        now: now + 40.0,
    };
    repo.commit_decomposition(&decomposition)
        .await
        .expect("decompose with explicit total");
    assert_eq!(
        session_token_totals(&pool, "decomp_node", decomp_lease.lease_epoch).await,
        (50, 25, 90)
    );
    repo.commit_decomposition(&decomposition)
        .await
        .expect("replay decomposition with explicit total");
    assert_eq!(
        session_token_totals(&pool, "decomp_node", decomp_lease.lease_epoch).await,
        (50, 25, 90)
    );

    pool.close().await;
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
        .await
        .expect("connect admin pool");
    sqlx::query(&format!("DROP SCHEMA IF EXISTS \"{schema}\" CASCADE"))
        .execute(admin.pool())
        .await
        .expect("drop test schema");
    admin.close().await;
}

/// #410§5: `report_failure` bounds `negative_cache` per node.
///
/// A lease-holding worker repeating `report_failure` (release=false, no
/// submission receipt, so every call inserts a fresh row) may not grow
/// `negative_cache` without limit: after the 33rd report the node keeps
/// exactly the newest 32 rows, the oldest (lowest id) is evicted first, and
/// a sibling node's rows stay untouched (the cap is per `node_id`).
#[tokio::test]
async fn postgres_report_failure_negative_cache_cap() {
    let Some(dsn) = test_dsn() else {
        return;
    };
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let schema = format!("pm_n4_{}_{}", std::process::id(), nanos % 1_000_000_000);
    bootstrap::migrate(&PgPoolConfig::new(&dsn).with_schema(&schema)).await;

    let pool = PgPoolHandle::connect(&PgPoolConfig {
        max_connections: 4,
        acquire_timeout: Duration::from_secs(10),
        statement_timeout: Some(Duration::from_secs(15)),
        ..PgPoolConfig::new(&dsn).with_schema(&schema)
    })
    .await
    .expect("connect test schema");
    let repo = PgRepositories::new(pool.clone())
        .with_notify_channel(queue_channel_for_schema(Some(&schema)));

    let now = 1_700_000_000.0;

    sqlx::query(
        "INSERT INTO tasks(task_id, module_name, frozen_statement, imports, backend, priority)
         VALUES ($1, $2, 'True', '[]', 'lean', 10)",
    )
    .bind("task_cap")
    .bind("Cap.Task")
    .execute(pool.pool())
    .await
    .expect("seed task");

    for node_id in ["cap_node", "sibling_node"] {
        sqlx::query(
            "INSERT INTO nodes(task_id, node_id, status, statement, imports)
             VALUES ($1, $2, 'OPEN', 'True', '[]')",
        )
        .bind("task_cap")
        .bind(node_id)
        .execute(pool.pool())
        .await
        .expect("seed open node");
    }

    // Seed a sibling failure BEFORE the eviction loop: checking a sibling that
    // is created only afterwards would not constrain the eviction itself
    // (#487 review).
    let sibling_lease = repo
        .claim_node(&ClaimNodeRequest {
            node_id: "sibling_node".into(),
            agent_id: "ada:sib".into(),
            member_key: "ada".into(),
            model_id: "gpt-6.2-astra".into(),
            model_family: "openai".into(),
            harness: "codex".into(),
            harness_version: "1.0".into(),
            lease_ttl_seconds: 600.0,
            initial_activity_ttl_seconds: 300.0,
            now,
            ..Default::default()
        })
        .await
        .expect("claim sibling node");
    let sibling_out = repo
        .report_failure(&ReportFailureRequest {
            node_id: "sibling_node".into(),
            agent_id: "ada:sib".into(),
            member_key: "ada".into(),
            model_family: "openai".into(),
            lease_epoch: Some(sibling_lease.lease_epoch),
            expected_version: Some(sibling_lease.version),
            failure_class: "LOCAL_STUCK".into(),
            strategy_fingerprint: "fp_sib".into(),
            tried_approach: "simp".into(),
            lean_error_digest: "unsolved goals".into(),
            verifiable_fact: "simp failed".into(),
            recommended_action: "try omega".into(),
            compiler_fact: "error".into(),
            compiler_digest: "unsolved goals".into(),
            input_tokens: 0,
            output_tokens: 0,
            total_tokens: 0,
            release: false,
            submission_id: None,
            request_digest: None,
            now: now + 0.5,
        })
        .await
        .expect("report sibling failure");

    let lease = repo
        .claim_node(&ClaimNodeRequest {
            node_id: "cap_node".into(),
            agent_id: "ada:cap".into(),
            member_key: "ada".into(),
            model_id: "gpt-6.2-astra".into(),
            model_family: "openai".into(),
            harness: "codex".into(),
            harness_version: "1.0".into(),
            lease_ttl_seconds: 600.0,
            initial_activity_ttl_seconds: 300.0,
            now,
            ..Default::default()
        })
        .await
        .expect("claim cap node");

    // 33 consecutive report_failure calls while holding the lease.
    // release=false keeps the node LEASED and no submission receipt is
    // attached, so every call inserts a fresh negative_cache row.
    let mut ids = Vec::new();
    for i in 0..33_i32 {
        let out = repo
            .report_failure(&ReportFailureRequest {
                node_id: "cap_node".into(),
                agent_id: "ada:cap".into(),
                member_key: "ada".into(),
                model_family: "openai".into(),
                lease_epoch: Some(lease.lease_epoch),
                expected_version: Some(lease.version),
                failure_class: "LOCAL_STUCK".into(),
                strategy_fingerprint: format!("fp_{i}"),
                tried_approach: "simp".into(),
                lean_error_digest: "unsolved goals".into(),
                verifiable_fact: "simp failed".into(),
                recommended_action: "try omega".into(),
                compiler_fact: "error".into(),
                compiler_digest: "unsolved goals".into(),
                input_tokens: 0,
                output_tokens: 0,
                total_tokens: 0,
                release: false,
                submission_id: None,
                request_digest: None,
                now: now + 1.0 + i as f64,
            })
            .await
            .expect("report failure under lease");
        assert_eq!(out.status, "LEASED");
        assert!(!out.replayed);
        ids.push(out.failure_id);
    }

    // The cap keeps the newest 32 rows per node: the first insert is evicted.
    let count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM negative_cache WHERE node_id = 'cap_node'")
            .fetch_one(pool.pool())
            .await
            .expect("count cap node rows");
    assert_eq!(count, 32);

    let remaining: Vec<i64> =
        sqlx::query_scalar("SELECT id FROM negative_cache WHERE node_id = 'cap_node' ORDER BY id")
            .fetch_all(pool.pool())
            .await
            .expect("fetch remaining ids");
    assert_eq!(remaining.len(), 32);
    assert!(!remaining.contains(&ids[0]), "oldest row must be evicted");
    assert_eq!(remaining, ids[1..].to_vec());

    // Per-node isolation: the sibling's pre-existing row survives the eviction
    // with its original id.
    let sibling_ids: Vec<i64> = sqlx::query_scalar(
        "SELECT id FROM negative_cache WHERE node_id = 'sibling_node' ORDER BY id",
    )
    .fetch_all(pool.pool())
    .await
    .expect("fetch sibling ids");
    assert_eq!(
        sibling_ids,
        vec![sibling_out.failure_id],
        "cap is per node_id, sibling must stay untouched"
    );

    // Clean teardown.
    pool.close().await;
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
        .await
        .expect("connect admin pool");
    sqlx::query(&format!("DROP SCHEMA IF EXISTS \"{schema}\" CASCADE"))
        .execute(admin.pool())
        .await
        .expect("drop test schema");
    admin.close().await;
}

async fn check_shared_leaf_claims(repo: &impl NodeWriteRepository) {
    let now = 1_700_000_000.0;
    let open = repo.list_open_nodes("shared", now).await.unwrap();
    let ids: Vec<_> = open.iter().map(|node| node.node_id.as_str()).collect();
    assert_eq!(ids, ["child", "pruned-parent"]);
    let manual = ClaimNodeRequest {
        node_id: "parent".into(),
        agent_id: "ada:manual".into(),
        member_key: "ada".into(),
        lease_ttl_seconds: 60.0,
        initial_activity_ttl_seconds: 30.0,
        now,
        ..Default::default()
    };
    assert!(matches!(
        repo.claim_node(&manual).await,
        Err(DataError::Conflict(_))
    ));
    let automatic = ClaimNextNodeRequest {
        task_ids: Some(vec!["shared".into()]),
        agent_id: "ada:auto".into(),
        member_key: "ada".into(),
        lease_ttl_seconds: 60.0,
        initial_activity_ttl_seconds: 30.0,
        now,
        ..Default::default()
    };
    let leaf = repo.claim_next_node(&automatic).await.unwrap().unwrap();
    assert_eq!(leaf.node_id, "child");
    repo.claim_node(&ClaimNodeRequest {
        node_id: "pruned-parent".into(),
        ..manual
    })
    .await
    .unwrap();
    // A leased child is still active.
    assert!(repo.claim_next_node(&automatic).await.unwrap().is_none());
}

#[tokio::test]
async fn mock_claims_follow_shared_edges() {
    use pm_data::{
        mock::{MockProofNode, MockProofTask},
        MockNodeWriteRepo,
    };
    let repo = MockNodeWriteRepo::new();
    repo.seed(|s| {
        s.tasks.insert(
            "shared".into(),
            MockProofTask {
                task_id: "shared".into(),
                ..Default::default()
            },
        );
        for (index, id) in ["parent", "child", "pruned-parent", "pruned"]
            .into_iter()
            .enumerate()
        {
            s.nodes.insert(
                id.into(),
                MockProofNode {
                    node_id: id.into(),
                    task_id: "shared".into(),
                    seq: index as i64,
                    status: if id == "pruned" { "PRUNED" } else { "OPEN" }.into(),
                    ..Default::default()
                },
            );
        }
        s.shared_edges
            .insert(("shared".into(), "parent".into(), "child".into()));
        s.shared_edges
            .insert(("shared".into(), "pruned-parent".into(), "pruned".into()));
    });
    check_shared_leaf_claims(&repo).await;
}

#[tokio::test]
async fn postgres_claims_follow_shared_edges() {
    let Some(dsn) = test_dsn() else {
        return;
    };
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let schema = format!("pm_shared_{}_{nanos}", std::process::id());
    bootstrap::migrate(&PgPoolConfig::new(&dsn).with_schema(&schema)).await;
    let pool = PgPoolHandle::connect(&PgPoolConfig::new(&dsn).with_schema(&schema))
        .await
        .unwrap();
    let repo = PgRepositories::new(pool.clone())
        .with_notify_channel(queue_channel_for_schema(Some(&schema)));
    let result = tokio::spawn(async move {
        sqlx::raw_sql(
            "INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend)
               VALUES ('shared','Demo.Shared','True','[]','lean');
             INSERT INTO nodes(task_id,node_id,status,statement,imports) VALUES
               ('shared','parent','OPEN','True','[]'), ('shared','child','OPEN','True','[]'),
               ('shared','pruned-parent','OPEN','True','[]'), ('shared','pruned','PRUNED','True','[]');
             INSERT INTO node_edges(task_id,parent_id,child_id)
               VALUES ('shared','parent','child'), ('shared','pruned-parent','pruned')",
        ).execute(pool.pool()).await.unwrap();
        use pm_data::ClusterRepository;
        let nodes = repo.dispatch_nodes("shared", 1_700_000_000.0).await.unwrap();
        let find = |id: &str| nodes.iter().find(|n| n.node_id == id).unwrap();
        assert_eq!(find("parent").shared_children, ["child"]);
        assert!(find("pruned-parent").shared_children.is_empty());
        let summary = repo.list_task_nodes("shared", 1_700_000_000.0).await.unwrap();
        let parents: Vec<_> = summary.iter().filter(|n| n.has_active_shared_children).map(|n| n.node_id.as_str()).collect();
        assert_eq!(parents, ["parent"]);
        check_shared_leaf_claims(&repo).await;
        pool.close().await;
    }).await;
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
        .await
        .unwrap();
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
    admin.close().await;
    result.unwrap();
}

#[tokio::test]
async fn native_verification_replays_receipts_without_dispatch() {
    let Some(dsn) = test_dsn() else { return };
    let schema = format!(
        "pm_receipts_{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let config = PgPoolConfig::new(&dsn).with_schema(&schema);
    bootstrap::migrate(&config).await;
    let pool = PgPoolHandle::connect(&config).await.unwrap();
    let repo = PgRepositories::new(pool.clone()).with_native_verification(true);
    sqlx::query(
        "INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend)
         VALUES ('native','Demo','True','[]','lean')",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO nodes(task_id,node_id,status,statement,imports)
         VALUES ('native','leaf','OPEN','True','[]')",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let lease = repo
        .claim_node(&ClaimNodeRequest {
            node_id: "leaf".into(),
            agent_id: "ada:1".into(),
            member_key: "ada".into(),
            lease_ttl_seconds: 600.,
            initial_activity_ttl_seconds: 300.,
            now: 100.,
            ..Default::default()
        })
        .await
        .unwrap();
    let req = EnqueueVerificationJobRequest {
        operation: "submit_proof".into(),
        node_id: "leaf".into(),
        agent_id: "ada:1".into(),
        member_id: "ada".into(),
        authenticated_member: Some("ada".into()),
        lease_epoch: Some(lease.lease_epoch),
        submission_id: Some("proof".into()),
        explicit_submission: true,
        request_digest: "digest".into(),
        request_json: r#"{"proof_body":"by trivial"}"#.into(),
        now: 102.,
        ..Default::default()
    };

    // A direct commit releases the lease and stores a receipt without a public job.
    let committed = repo
        .commit_verified_proof(&CommitVerifiedProofRequest {
            node_id: req.node_id.clone(),
            agent_id: req.agent_id.clone(),
            member_key: req.member_id.clone(),
            lease_epoch: lease.lease_epoch,
            expected_version: lease.version,
            proof_body: "by trivial".into(),
            submission_id: req.submission_id.clone(),
            request_digest: Some(req.request_digest.clone()),
            now: 101.,
            ..Default::default()
        })
        .await
        .unwrap();
    let job = repo.enqueue_verification_job(&req).await.unwrap();
    assert_eq!(job.status, "DONE");
    assert!(!job.pending);
    let result: serde_json::Value =
        serde_json::from_str(job.result_json.as_deref().unwrap()).unwrap();
    assert_eq!(result["ok"], true);
    assert_eq!(result["commit"], serde_json::json!(committed));
    assert_eq!(repo.enqueue_verification_job(&req).await.unwrap(), job);

    // An explicit verdict takes precedence over a status field and is preserved.
    let failed = r#"{"ok":false,"status":"VERIFIED","errors":["failed"]}"#;
    sqlx::query(
        "INSERT INTO submission_receipts(operation,member_id,agent_id,node_id,lease_epoch,
         submission_id,request_digest,result_json)
         VALUES ('submit_proof','ada','ada:1','leaf',$1,'failed','digest',$2)",
    )
    .bind(lease.lease_epoch)
    .bind(failed)
    .execute(pool.pool())
    .await
    .unwrap();
    let rejected = repo
        .enqueue_verification_job(&EnqueueVerificationJobRequest {
            submission_id: Some("failed".into()),
            ..req
        })
        .await
        .unwrap();
    assert_eq!(rejected.status, "FAILED");
    assert!(!rejected.pending);
    assert_eq!(rejected.result_json.as_deref(), Some(failed));
    let jobs: i64 = sqlx::query_scalar("SELECT count(*) FROM verification_jobs")
        .fetch_one(pool.pool())
        .await
        .unwrap();
    assert_eq!(jobs, 0);
    assert!(!repo.settle_native_verification(103.).await.unwrap());
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(pool.pool())
        .await
        .unwrap();
}

#[tokio::test]
async fn native_verification_survives_restart_and_fences_stale_proofs() {
    let Some(dsn) = test_dsn() else { return };
    let schema = format!(
        "pm_native_{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_micros()
    );
    let config = PgPoolConfig::new(&dsn).with_schema(&schema);
    bootstrap::migrate(&config).await;
    let pool = PgPoolHandle::connect(&config).await.unwrap();
    let repo = PgRepositories::new(pool.clone()).with_native_verification(true);
    sqlx::query(
        "INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend)
        VALUES ('native','Demo','True','[]','lean')",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    for (node, operation, status) in [
        ("draft", "verify_draft", "DONE"),
        ("proof", "submit_proof", "DONE"),
        ("stale", "submit_proof", "FAILED"),
        ("unchecked", "submit_proof", "FAILED"),
    ] {
        sqlx::query(
            "INSERT INTO nodes(task_id,node_id,status,statement,imports)
            VALUES ('native',$1,'OPEN','True','[]')",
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
        let req = EnqueueVerificationJobRequest {
            operation: operation.into(),
            node_id: node.into(),
            agent_id: "ada:1".into(),
            member_id: "ada".into(),
            authenticated_member: Some("ada".into()),
            instance_session: None,
            caller_role: Some("prover".into()),
            lease_epoch: Some(lease.lease_epoch),
            submission_id: Some("sub_native".into()),
            explicit_submission: true,
            request_digest: "native_test".into(),
            request_json: r#"{"proof_body":"by trivial","helpers":""}"#.into(),
            lease_ttl_seconds: 600.,
            now: 101.,
        };
        let job = repo.enqueue_verification_job(&req).await.unwrap();
        assert_eq!(job.status, "RUNNING");
        assert_eq!(
            repo.enqueue_verification_job(&req).await.unwrap().job_id,
            job.job_id
        );
        assert!(!repo.settle_native_verification(102.).await.unwrap());
        let report = serde_json::json!({"ok":true,"compiler_checked":node!="unchecked","guard_ok":true,"backend":"lean"});
        let (tier, source, target): (String, String, String) = sqlx::query_as(
            "UPDATE verification_jobs SET status='DONE',result_json=$2
            WHERE node_id=$1 RETURNING trust_tier,source,COALESCE(audit_target,'')",
        )
        .bind(node)
        .bind(report.to_string())
        .fetch_one(pool.pool())
        .await
        .unwrap();
        assert_eq!(
            tier,
            if node == "draft" {
                "DRAFT"
            } else {
                "AUTHORITATIVE"
            }
        );
        assert!(source.contains("theorem goal"));
        if node == "draft" {
            assert!(target.is_empty());
        } else {
            assert_eq!(target, format!("ProofMesh.Node_{node}.goal"));
        }
        if node == "stale" {
            sqlx::query("UPDATE nodes SET lease_epoch=lease_epoch+1 WHERE node_id=$1")
                .bind(node)
                .execute(pool.pool())
                .await
                .unwrap();
        }
        let restarted = PgRepositories::new(pool.clone());
        assert!(restarted.settle_native_verification(103.).await.unwrap());
        assert!(!restarted.settle_native_verification(104.).await.unwrap());
        let public = repo
            .get_verification_job(&job.job_id, 105.)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(public.status, status);
        let actual: String = sqlx::query_scalar("SELECT status FROM nodes WHERE node_id=$1")
            .bind(node)
            .fetch_one(pool.pool())
            .await
            .unwrap();
        assert_eq!(
            actual,
            if node == "proof" {
                "VERIFIED"
            } else {
                "LEASED"
            }
        );
    }
}

fn graph_request(parent: &str, deps: &[&str]) -> CommitDecompositionRequest {
    CommitDecompositionRequest {
        operation: "submit_refinement".into(),
        parent_node_id: parent.into(),
        agent_id: "ada:1".into(),
        member_key: "ada".into(),
        lease_epoch: Some(1),
        submission_id: Some(format!("split_{parent}")),
        request_digest: Some(format!("digest_{parent}")),
        glue_proof: format!("by exact {parent}_1"),
        children: (1..=2)
            .map(|i| ChildNodeSpec {
                node_id: format!("{parent}_{i}"),
                statement: "True".into(),
                difficulty: "normal".into(),
                depends_on: if i == 1 {
                    deps.iter().map(|s| s.to_string()).collect()
                } else {
                    vec![]
                },
                ..Default::default()
            })
            .collect(),
        now: 101.,
        ..Default::default()
    }
}

#[tokio::test]
async fn decomposition_graph_checks_all_live_edges_before_dispatch_and_commit() {
    let Some(dsn) = test_dsn() else { return };
    let (pool, repo, schema) = native_queue(&dsn).await;
    sqlx::query(
        "INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend)
        VALUES ('other','Other','True','[]','lean')",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO nodes(task_id,node_id,statement,imports,status,parent_node_id,depends_on)
        VALUES ('native','root','True','[]','OPEN',NULL,'[]'),
               ('native','x','True','[]','DECOMPOSED',NULL,'[]'),
               ('native','y','True','[]','DECOMPOSED',NULL,'[]'),
               ('native','z','True','[]','OPEN','y','["root"]'),
               ('native','old','True','[]','PRUNED',NULL,'[]'),
               ('other','foreign_node','True','[]','OPEN',NULL,'[]'),
               ('native','base','True','[]','OPEN',NULL,'[]')"#,
    )
    .execute(pool.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO node_edges(task_id,parent_id,child_id)
        VALUES ('native','x','y'), ('native','base','old')",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    repo.claim_node(&ClaimNodeRequest {
        node_id: "root".into(),
        agent_id: "ada:1".into(),
        member_key: "ada".into(),
        now: 100.,
        lease_ttl_seconds: 600.,
        ..Default::default()
    })
    .await
    .unwrap();

    // x -> y (shared) -> z (ordinary child) -> root (dependency).
    for dep in ["root_1", "root", "x", "old", "missing", "foreign_node"] {
        let request = graph_request("root", &[dep]);
        let result = repo.commit_decomposition(&request).await;
        assert!(
            matches!(result, Err(DataError::Conflict(_))),
            "{dep}: {result:?}"
        );
    }
    let mut siblings = graph_request("root", &["root_2"]);
    siblings.children[1].depends_on = vec!["root_1".into()];
    assert!(matches!(
        repo.commit_decomposition(&siblings).await,
        Err(DataError::Conflict(_))
    ));
    let mut shared = graph_request("root", &[]);
    shared.shared_child_ids.push("x".into());
    assert!(matches!(
        repo.commit_decomposition(&shared).await,
        Err(DataError::Conflict(_))
    ));
    let unchanged: (String, i64, i64, i64) = sqlx::query_as(
        "SELECT status,(SELECT count(*) FROM verification_jobs),
          (SELECT count(*) FROM nodes WHERE parent_node_id='root'),
          (SELECT count(*) FROM submission_receipts) FROM nodes WHERE node_id='root'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(unchanged, ("LEASED".into(), 0, 0, 0));

    // While glue is pending, a new edge makes the proposed split cyclic.
    let request = graph_request("root", &["root_2", "base", "root_2"]);
    let channel = queue_channel_for_schema(Some(&schema));
    let mut listener = PgQueueNotifier::connect(&pool, &channel, Duration::from_secs(4))
        .await
        .unwrap();
    let change = async {
        let event = listener.wait_for_event().await.unwrap().unwrap();
        let id = event.payload.strip_prefix("verification_queued:").unwrap();
        sqlx::query(r#"UPDATE nodes SET depends_on='["root"]' WHERE node_id='base'"#)
            .execute(pool.pool())
            .await
            .unwrap();
        sqlx::query("UPDATE verification_jobs SET status='DONE' WHERE job_id=$1")
            .bind(id)
            .execute(pool.pool())
            .await
            .unwrap();
    };
    let (result, ()) = tokio::join!(repo.commit_decomposition(&request), change);
    assert!(matches!(result, Err(DataError::Conflict(msg)) if msg.contains("cycle")));

    // Exercise the same write transaction with an already verified caller.
    sqlx::query("UPDATE nodes SET depends_on='[]' WHERE node_id='base'")
        .execute(pool.pool())
        .await
        .unwrap();
    let verified = PgRepositories::new(pool.clone());
    let outcome = verified.commit_decomposition(&request).await.unwrap();
    assert_eq!(outcome.status, "DECOMPOSED");
    let deps: String = sqlx::query_scalar("SELECT depends_on FROM nodes WHERE node_id='root_1'")
        .fetch_one(pool.pool())
        .await
        .unwrap();
    assert_eq!(deps, r#"["root_2","base"]"#);
    assert!(
        verified
            .commit_decomposition(&request)
            .await
            .unwrap()
            .replayed
    );
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(pool.pool())
        .await
        .unwrap();
}

#[tokio::test]
async fn decomposition_graph_serializes_disjoint_parent_dependency_writes() {
    let Some(dsn) = test_dsn() else { return };
    let (pool, _, schema) = native_queue(&dsn).await;
    let repo = PgRepositories::new(pool.clone());
    // Independent node lock sets (a,u) and (b,v). Either split is valid
    // alone, but together they would add a -> a_1 -> u -> b -> b_1 -> v -> a.
    sqlx::query(
        r#"INSERT INTO nodes(task_id,node_id,statement,imports,status,claimed_by,
            lease_epoch,lease_expires_at,depends_on)
        VALUES ('native','a','True','[]','LEASED','ada:1',1,600.,'[]'),
               ('native','b','True','[]','LEASED','ada:1',1,600.,'[]'),
               ('native','u','True','[]','OPEN',NULL,0,NULL,'["b"]'),
               ('native','v','True','[]','OPEN',NULL,0,NULL,'["a"]')"#,
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let a = graph_request("a", &["u"]);
    let b = graph_request("b", &["v"]);
    let (left, right) = tokio::join!(repo.commit_decomposition(&a), repo.commit_decomposition(&b));
    match (left, right) {
        (Ok(_), Err(DataError::Conflict(message))) | (Err(DataError::Conflict(message)), Ok(_)) => {
            assert!(message.contains("cycle"))
        }
        other => panic!("expected exactly one commit and one cycle conflict: {other:?}"),
    }
    let counts: (i64, i64) = sqlx::query_as(
        "SELECT count(*), (SELECT count(*) FROM submission_receipts)
         FROM nodes WHERE parent_node_id IS NOT NULL",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(counts, (2, 1));
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(pool.pool())
        .await
        .unwrap();
}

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

async fn native_queue(dsn: &str) -> (PgPoolHandle, PgRepositories, String) {
    let schema = format!(
        "pm_native_queue_{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let config = PgPoolConfig::new(dsn).with_schema(&schema);
    bootstrap::migrate(&config).await;
    let pool = PgPoolHandle::connect(&config).await.unwrap();
    let repo = PgRepositories::new(pool.clone())
        .with_native_verification(true)
        .with_notify_channel(queue_channel_for_schema(Some(&schema)));
    let pin = "ab".repeat(32);
    let pins = serde_json::json!({"modules":{"Main":{"build_sha256":pin},"Mathlib.X":{"build_sha256":pin}}});
    sqlx::query("INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,allowed_imports,trusted_module_versions)
        VALUES ('native','Demo','True','[]','lean',$1,$2)")
        .bind(r#"["Mathlib","Mathlib.Data.Nat","Mathlib.X","Main","Statements","Unused"]"#)
        .bind(pins.to_string()).execute(pool.pool()).await.unwrap();
    (pool, repo, schema)
}

async fn enqueue_native_proof(
    pool: &PgPoolHandle,
    repo: &PgRepositories,
    node: &str,
    imports: &[&str],
) {
    sqlx::query(
        "INSERT INTO nodes(task_id,node_id,status,statement,imports)
        VALUES ('native',$1,'OPEN','True','[]')",
    )
    .bind(node)
    .execute(pool.pool())
    .await
    .unwrap();
    if node == "inherited" {
        sqlx::query(
            r#"INSERT INTO nodes(task_id,node_id,status,statement,imports)
            VALUES ('native','dep','VERIFIED','True','["Main","Mathlib","Main"]')"#,
        )
        .execute(pool.pool())
        .await
        .unwrap();
        sqlx::query(r#"UPDATE nodes SET depends_on='["dep"]' WHERE node_id=$1"#)
            .bind(node)
            .execute(pool.pool())
            .await
            .unwrap();
    }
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
    let job = repo
        .enqueue_verification_job(&EnqueueVerificationJobRequest {
            operation: "submit_proof".into(),
            node_id: node.into(),
            agent_id: "ada:1".into(),
            member_id: "ada".into(),
            authenticated_member: Some("ada".into()),
            lease_epoch: Some(lease.lease_epoch),
            submission_id: Some("proof".into()),
            explicit_submission: true,
            request_digest: "digest".into(),
            request_json: serde_json::json!({"proof_body":"by trivial","imports":imports})
                .to_string(),
            lease_ttl_seconds: 600.,
            now: 101.,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(job.status, "RUNNING");
}

#[tokio::test]
async fn native_settlement_drains_invalid_jobs_before_a_valid_proof() {
    let Some(dsn) = test_dsn() else { return };
    let (pool, repo, schema) = native_queue(&dsn).await;
    let nodes = ["bad_json", "missing", "bad_imports", "wrong_tier", "valid"];
    for node in nodes {
        enqueue_native_proof(&pool, &repo, node, &[]).await;
    }
    sqlx::query(
        "UPDATE public_verification_jobs SET request_json=CASE node_id
        WHEN 'bad_json' THEN '{' WHEN 'missing' THEN NULL ELSE request_json END",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    sqlx::query(
        "UPDATE verification_jobs SET status='DONE',result_json=$1,
        allowed_imports=CASE WHEN node_id='bad_imports' THEN '{}' ELSE allowed_imports END,
        trust_tier=CASE WHEN node_id='wrong_tier' THEN 'DRAFT' ELSE trust_tier END",
    )
    .bind(r#"{"ok":true,"compiler_checked":true,"guard_ok":true,"backend":"lean"}"#)
    .execute(pool.pool())
    .await
    .unwrap();
    for node in nodes {
        assert!(repo.settle_native_verification(102.).await.unwrap());
        let (status, attempt, cleared, outcome, state): (String, String, bool, String, String) =
            sqlx::query_as(
                "SELECT p.status,a.state,p.runner IS NULL AND p.runner_expires_at IS NULL,
                    p.result_json,n.status
             FROM public_verification_jobs p JOIN submission_attempts a USING(node_id)
             JOIN nodes n USING(node_id) WHERE node_id=$1",
            )
            .bind(node)
            .fetch_one(pool.pool())
            .await
            .unwrap();
        assert!(cleared);
        assert_eq!(status, attempt);
        let verdict: serde_json::Value = serde_json::from_str(&outcome).unwrap();
        if node == "valid" {
            assert_eq!(status, "DONE", "{outcome}");
            assert_eq!(state, "VERIFIED");
            assert_eq!(verdict["ok"], true);
        } else {
            assert_eq!(status, "FAILED");
            assert_eq!(state, "LEASED");
            assert_eq!(verdict["ok"], false);
            assert_eq!(verdict["retryable"], false);
            assert!(verdict["errors"][0].is_string());
        }
    }
    assert!(!repo.settle_native_verification(103.).await.unwrap());
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(pool.pool())
        .await
        .unwrap();
}

#[tokio::test]
async fn native_required_imports_route_by_name_and_exact_build() {
    use serde_json::json;
    let Some(dsn) = test_dsn() else { return };
    let (pool, repo, schema) = native_queue(&dsn).await;
    let pin = format!("Main@{}", "ab".repeat(32));
    let math_pin = format!("Mathlib.X@{}", "ab".repeat(32));
    for (id, caps) in [
        ("none", json!({})),
        ("math", json!({"mathlib_available":true,"modules":[]})),
        ("build", json!({"module_builds":[pin]})),
        (
            "wrong",
            json!({"modules":["Statements","Mathlib","Main"],"module_builds":[format!("Main@{}", "cd".repeat(32))]}),
        ),
        (
            "mixed",
            json!({"mathlib_rev":"ab".repeat(20),"modules":["Statements"],"module_builds":[pin]}),
        ),
        ("pinned_math", json!({"module_builds":[math_pin]})),
    ] {
        sqlx::query("INSERT INTO verifier_workers(worker_id,trusted,member_id,backend,max_concurrency,capabilities,last_heartbeat_at)
            VALUES($1,1,'ada','lean',4,$2,100.)").bind(id).bind(caps.to_string()).execute(pool.pool()).await.unwrap();
    }
    let claim = |id: &str| ClaimVerificationJobRequest {
        caller_trusted: true,
        worker_id: id.into(),
        worker_member_id: Some("ada".into()),
        backend: "lean".into(),
        kinds: vec!["L1".into()],
        lease_ttl_seconds: 60.,
        now: 102.,
        ..Default::default()
    };
    for (node, imports, worker, misses, required, builds) in [
        (
            "math",
            vec!["Mathlib"],
            "math",
            vec!["none", "build"],
            vec!["Mathlib"],
            vec![],
        ),
        (
            "pinned",
            vec!["Main"],
            "build",
            vec!["math", "wrong"],
            vec![pin.as_str()],
            vec![pin.as_str()],
        ),
        (
            "combined",
            vec!["Statements", "Main", "Mathlib.Data.Nat", "Main"],
            "mixed",
            vec!["math", "wrong", "build"],
            vec![pin.as_str(), "Mathlib.Data.Nat", "Statements"],
            vec![pin.as_str()],
        ),
        (
            "inherited",
            vec![],
            "mixed",
            vec!["none", "math", "build", "wrong"],
            vec![pin.as_str(), "Mathlib"],
            vec![pin.as_str()],
        ),
        (
            "strict",
            vec!["Mathlib.X"],
            "pinned_math",
            vec!["math", "mixed"],
            vec![math_pin.as_str()],
            vec![math_pin.as_str()],
        ),
    ] {
        enqueue_native_proof(&pool, &repo, node, &imports).await;
        if node == "inherited" {
            let source: String =
                sqlx::query_scalar("SELECT source FROM verification_jobs WHERE node_id=$1")
                    .bind(node)
                    .fetch_one(pool.pool())
                    .await
                    .unwrap();
            assert!(source.starts_with("import Main\nimport Mathlib\nsection"));
            assert!(source.contains("theorem goal (dep : (True))"));
        }
        for id in misses {
            assert!(
                repo.claim_verification_job(&claim(id))
                    .await
                    .unwrap()
                    .is_none(),
                "{id} claimed {node}"
            );
        }
        let job = repo
            .claim_verification_job(&claim(worker))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(job.node_id.as_deref(), Some(node));
        assert_eq!(job.required_imports, required);
        assert_eq!(job.required_modules, builds);
        assert!(!job.allowed_imports.iter().any(|name| name == "Unused"));
    }
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(pool.pool())
        .await
        .unwrap();
}

#[tokio::test]
async fn native_glue_replays_real_queue_completion() {
    let Some(dsn) = test_dsn() else { return };
    for case in ["refine", "quorum", "implicit", "changed", "legacy"] {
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

    let request = CommitDecompositionRequest {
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
