//! Track 10B / #890. Real-process Host restart and cutover recovery coverage.
//!
//! Every test uses a private migrated PostgreSQL schema and real `pm-host`
//! children. The schema is removed by the parent test task after the child
//! task exits, including when an assertion panics.

mod fixture;
mod host;
#[cfg(target_os = "linux")]
mod retired_worker;
mod verifier;
mod workflow;

use fixture::{durable_counts, durable_state, run_fixture};
use host::{host_command, Host};
use reqwest::{Method, StatusCode};
use serde_json::json;
#[cfg(target_os = "linux")]
use serde_json::Value;
#[cfg(target_os = "linux")]
use std::{
    env,
    io::{Read, Write},
    process::{Child, Command},
    thread,
};
use std::{
    net::TcpListener,
    process::Stdio,
    time::{Duration, Instant},
};
use tokio::time::sleep;
use workflow::{assert_live_claim, checkpoint, claim, renew, seed_task, submit_proof};

const MEMBER: &str = "Ada";
const AGENT: &str = "Ada:host-cutover";
const CHECKPOINT: &str = "by trivial";
const PROOF_SUBMISSION: &str = "proof-recovery-1";

#[cfg(target_os = "linux")]
#[test]
fn non_utf8_background_lock_must_not_start_unlocked() {
    use std::os::unix::ffi::OsStrExt;

    let output = Command::new(env!("CARGO_BIN_EXE_pm-host"))
        .env_clear()
        .env("PROOFMESH_RUST_ALLOW_UNWIRED", "0")
        .env(
            "PROOFMESH_RUST_BACKGROUND_LOCK_FILE",
            std::ffi::OsStr::from_bytes(b"/invalid-\xff"),
        )
        .output()
        .expect("spawn Host");
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr)
        .contains("PROOFMESH_RUST_BACKGROUND_LOCK_FILE must be UTF-8"));
}

#[tokio::test]
async fn graceful_rolling_cutover_preserves_mcp_leases_checkpoints_and_live_snapshot() {
    run_fixture(|dsn, pool, schema, verifier_url| async move {
        let started = Instant::now();
        let mut host_a = Host::start(&dsn, &schema, &verifier_url).await;
        let health = host_a
            .call(MEMBER, Method::GET, "/api/health", None, StatusCode::OK)
            .await;
        assert!(health.is_object(), "health response: {health}");
        let (task_id, node_id) = seed_task(&host_a).await;
        let lease = claim(&host_a, &node_id).await;
        assert_eq!(lease["node_id"], node_id);
        assert_eq!(lease["claimed_by"], AGENT);
        assert_eq!(lease["lease_epoch"], 1);
        let lease_epoch = lease["lease_epoch"].as_i64().expect("lease epoch");
        let saved = checkpoint(&host_a, &node_id, lease_epoch).await;
        assert_eq!(saved["replayed"], false);
        assert_live_claim(&host_a).await;

        let cutover_ready = Instant::now();
        let mut host_b = Host::start(&dsn, &schema, &verifier_url).await;
        host_b.wait_until_healthy().await.unwrap();
        assert!(
            cutover_ready.elapsed() < Duration::from_secs(5),
            "candidate readiness exceeded 5s: {:?}",
            cutover_ready.elapsed()
        );
        host_a.stop_gracefully();

        let renewed = renew(&host_b, &node_id, lease_epoch).await;
        assert_eq!(renewed["node_id"], node_id);
        assert_eq!(renewed["lease_epoch"], lease_epoch);
        let replayed_checkpoint = checkpoint(&host_b, &node_id, lease_epoch).await;
        assert_eq!(replayed_checkpoint["replayed"], true);
        assert_live_claim(&host_b).await;
        let proof = submit_proof(&host_b, &node_id, lease_epoch).await;
        assert_eq!(proof["status"], "QUEUED");
        let proof_replay = submit_proof(&host_b, &node_id, lease_epoch).await;
        assert_eq!(proof_replay["job_id"], proof["job_id"]);
        let claim_replay = host_b
            .mcp_error(
                MEMBER,
                "claim_node",
                json!({
                    "node_id": node_id,
                    "agent_id": AGENT,
                    "model_id": "gpt-6-luna",
                    "model_family": "recovery-test",
                    "harness": "pm-host-integration",
                    "harness_version": "1"
                }),
            )
            .await;
        assert!(claim_replay["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("not claimable"));

        let (checkpoint_text, epoch, node_count) = durable_state(&pool, &task_id, &node_id).await;
        assert_eq!(checkpoint_text, CHECKPOINT);
        assert_eq!(epoch, 1);
        assert_eq!(node_count, 1);
        assert_eq!(durable_counts(&pool, &node_id).await.0, 1);
        eprintln!(
            "graceful_rolling_cutover_ms={}",
            started.elapsed().as_millis()
        );
    })
    .await;
}

#[tokio::test]
async fn abrupt_sigkill_failover_recovers_within_five_seconds_with_idempotent_replay() {
    run_fixture(|dsn, pool, schema, verifier_url| async move {
        let mut host_a = Host::start(&dsn, &schema, &verifier_url).await;
        let (task_id, node_id) = seed_task(&host_a).await;
        let lease = claim(&host_a, &node_id).await;
        let lease_epoch = lease["lease_epoch"].as_i64().expect("lease epoch");
        checkpoint(&host_a, &node_id, lease_epoch).await;
        assert_live_claim(&host_a).await;

        let failover_started = Instant::now();
        host_a.kill_abruptly();
        let host_b = Host::start(&dsn, &schema, &verifier_url).await;
        let recovered = failover_started.elapsed();
        assert!(
            recovered < Duration::from_secs(5),
            "SIGKILL failover exceeded 5s: {recovered:?}"
        );
        renew(&host_b, &node_id, lease_epoch).await;
        assert_live_claim(&host_b).await;
        let proof = submit_proof(&host_b, &node_id, lease_epoch).await;
        let replay = submit_proof(&host_b, &node_id, lease_epoch).await;
        assert_eq!(replay["job_id"], proof["job_id"]);

        let (checkpoint_text, epoch, node_count) = durable_state(&pool, &task_id, &node_id).await;
        assert_eq!(checkpoint_text, CHECKPOINT);
        assert_eq!(epoch, 1);
        assert_eq!(node_count, 1);
        let (nodes, sessions, jobs, receipts) = durable_counts(&pool, &node_id).await;
        assert_eq!((nodes, sessions, jobs), (1, 1, 1));
        assert_eq!(receipts, 1);
        eprintln!("abrupt_sigkill_failover_ms={}", recovered.as_millis());
    })
    .await;
}

#[tokio::test]
async fn failed_candidate_startup_does_not_disrupt_active_host() {
    run_fixture(|dsn, pool, schema, verifier_url| async move {
        let mut host_a = Host::start(&dsn, &schema, &verifier_url).await;
        let (_task_id, node_id) = seed_task(&host_a).await;
        let lease = claim(&host_a, &node_id).await;
        let lease_epoch = lease["lease_epoch"].as_i64().expect("lease epoch");
        checkpoint(&host_a, &node_id, lease_epoch).await;
        assert_live_claim(&host_a).await;

        let invalid_addr = TcpListener::bind("127.0.0.1:0")
            .expect("allocate invalid candidate port")
            .local_addr()
            .expect("read invalid candidate port");
        let mut candidate = host_command(
            "postgresql://invalid:invalid@127.0.0.1:1/invalid?connect_timeout=1",
            "pm_candidate_missing_890",
        )
        .env("PROOFMESH_RUST_BIND", invalid_addr.to_string())
        .env("PROOFMESH_RUST_ROUTES", "health,mcp,live")
        .env("PROOFMESH_RUST_BACKGROUND_TASKS", "0")
        .env("PROOFMESH_RUST_BACKEND", "mock")
        .env("PM_VERIFY_URL", &verifier_url)
        .env(
            "PM_VERIFY_SUBMIT_TOKEN",
            "test-submit-token-890-0123456789abcdef",
        )
        .env(
            "PM_VERIFY_RECEIPT_KEY",
            "test-receipt-key-890-0123456789abcdef",
        )
        .env("PM_VERIFY_WORKER_ID", "recovery-stub")
        .env(
            "PROOFMESH_RUST_MEMBER_TOKENS",
            format!("Ada:{}:prover", host_a.secret),
        )
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start failed candidate");
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            if candidate
                .try_wait()
                .expect("poll failed candidate")
                .is_some()
            {
                break;
            }
            if Instant::now() >= deadline {
                let _ = candidate.kill();
                let _ = candidate.wait();
                panic!("failed candidate did not exit");
            }
            sleep(Duration::from_millis(20)).await;
        }
        let output = candidate
            .wait_with_output()
            .expect("collect failed candidate output");
        assert!(
            !output.status.success(),
            "invalid candidate unexpectedly succeeded"
        );

        host_a.wait_until_healthy().await.unwrap();
        renew(&host_a, &node_id, lease_epoch).await;
        assert_live_claim(&host_a).await;
        let proof = submit_proof(&host_a, &node_id, lease_epoch).await;
        let replay = submit_proof(&host_a, &node_id, lease_epoch).await;
        assert_eq!(replay["job_id"], proof["job_id"]);
        assert_eq!(durable_counts(&pool, &node_id).await.0, 1);
    })
    .await;
}
