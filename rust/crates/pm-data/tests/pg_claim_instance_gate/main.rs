//! Issue #411 §3.1e: PostgreSQL 16 integration tests for atomic prover-instance
//! gating (`INSTANCE_STOPPING` and single-slot `INSTANCE_BUSY`) in `claim_node`
//! and `claim_next_node`, including canonical `prover_instances -> nodes` lock
//! ordering and concurrent revocation serialization.

use pm_data::{
    AccountAdminRepository, DataError, NodeWriteRepository, PgPoolConfig, PgPoolHandle,
    PgRepositories,
};
use pm_domain::{ClaimCandidate, ClaimNextNodeRequest, ClaimNodeRequest, ProverConfigureCommand};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Barrier;

#[path = "../common/test_schema.rs"]
mod test_schema;

async fn setup_fixture(prefix: &str) -> Option<(String, String, PgPoolHandle, PgRepositories)> {
    let Ok(dsn) = std::env::var("PROOFMESH_DATABASE_URL") else {
        assert_ne!(
            std::env::var("PROOFMESH_REQUIRE_PG_TEST").as_deref(),
            Ok("1"),
            "PROOFMESH_REQUIRE_PG_TEST=1 requires PROOFMESH_DATABASE_URL"
        );
        return None;
    };
    let schema = test_schema::create_and_migrate(&dsn, prefix).await;
    let pool = PgPoolHandle::connect(&PgPoolConfig {
        max_connections: 8,
        ..PgPoolConfig::new(&dsn).with_schema(&schema)
    })
    .await
    .unwrap();
    let repo = PgRepositories::new(pool.clone());
    Some((dsn, schema, pool, repo))
}

fn claim_node_req(
    node_id: &str,
    member: &str,
    agent_id: &str,
    now: f64,
    max_active_leases_per_member: Option<i64>,
    planner_override: bool,
) -> ClaimNodeRequest {
    ClaimNodeRequest {
        node_id: node_id.into(),
        agent_id: agent_id.into(),
        member_key: member.into(),
        model_id: "gpt-6-luna".into(),
        allowed_tiers: vec!["S".into(), "A".into(), "B".into()],
        model_family: "openai".into(),
        harness: "codex".into(),
        harness_version: "1.0".into(),
        available_minutes: None,
        max_verify_attempts: None,
        lease_ttl_seconds: 1800.0,
        initial_activity_ttl_seconds: 600.0,
        now,
        force_takeover: false,
        planner_override,
        max_active_leases_per_member,
    }
}

fn claim_next_req(
    candidates: &[&str],
    member: &str,
    agent_id: &str,
    now: f64,
    max_active_leases_per_member: Option<i64>,
) -> ClaimNextNodeRequest {
    ClaimNextNodeRequest {
        task_ids: Some(vec!["t1".into()]),
        exclude_task_ids: vec![],
        required_tags: vec![],
        candidates: candidates
            .iter()
            .map(|id| ClaimCandidate {
                node_id: (*id).into(),
                version: 1,
            })
            .collect(),
        agent_id: agent_id.into(),
        member_key: member.into(),
        model_id: "gpt-6-luna".into(),
        model_family: "openai".into(),
        harness: "codex".into(),
        harness_version: "1.0".into(),
        allowed_tiers: vec!["S".into(), "A".into(), "B".into()],
        lease_ttl_seconds: 1800.0,
        initial_activity_ttl_seconds: 600.0,
        now,
        max_active_leases_per_member,
        available_minutes: None,
        max_verify_attempts: None,
    }
}

fn assert_conflict_contains<T: std::fmt::Debug>(res: Result<T, DataError>, needle: &str) {
    match res {
        Err(DataError::Conflict(msg)) if msg.contains(needle) => {}
        other => panic!("expected DataError::Conflict containing {needle:?}, got {other:?}"),
    }
}

async fn wait_until_blocked_by(db: &sqlx::PgPool, holder_pid: i32) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let blocked: bool = sqlx::query_scalar(
            "SELECT EXISTS(
                 SELECT 1 FROM pg_stat_activity
                 WHERE $1 = ANY(pg_blocking_pids(pid))
             )",
        )
        .bind(holder_pid)
        .fetch_one(db)
        .await
        .unwrap();
        if blocked {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for transaction to block on pid {holder_pid}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

// Keep direct tests at the crate root so their libtest names stay unchanged.
include!("eligibility.rs");
include!("concurrent_claims.rs");
include!("concurrent_revocation.rs");
