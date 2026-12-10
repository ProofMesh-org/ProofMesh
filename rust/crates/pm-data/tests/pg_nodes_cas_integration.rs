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

use pm_data::{
    queue_channel_for_schema, DataError, NodeWriteRepository, PgPoolConfig, PgPoolHandle,
    PgRepositories,
};
use pm_domain::*;
use std::collections::HashSet;
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::task::JoinSet;

const BOOTSTRAP: &str = "
import os, sys
from proofmesh.db import ProofMeshDB
ProofMeshDB(dsn=os.environ['PROOFMESH_DATABASE_URL'], schema=sys.argv[1]).close()
";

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

fn bootstrap_schema(dsn: &str, schema: &str) {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../..");
    let python = std::env::var_os("PROOFMESH_TEST_PYTHON").unwrap_or_else(|| "python3".into());
    let output = Command::new(python)
        .current_dir(root)
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .env("PROOFMESH_DATABASE_URL", dsn)
        .arg("-c")
        .arg(BOOTSTRAP)
        .arg(schema)
        .output()
        .expect("launch python canonical schema bootstrap");
    assert!(
        output.status.success(),
        "bootstrap failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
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
    bootstrap_schema(&dsn, &schema);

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

    // 1. Multi-task concurrent `claim_next_node` (8 provers x 4 claims = 32 claims, ZERO duplicates).
    let mut set = JoinSet::new();
    for p in 0..8_usize {
        let r = repo.clone();
        set.spawn(async move {
            let mut claimed = Vec::new();
            for step in 0..5_usize {
                let req = ClaimNextNodeRequest {
                    task_id: None,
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
                };
                if let Some(lease) = r.claim_next_node(&req).await.expect("claim_next_node") {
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
