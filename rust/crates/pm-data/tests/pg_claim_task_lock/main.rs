//! Issue #411 §1.1b & §3.1c: PostgreSQL 16 concurrency & lock-order integration tests:
//! 1. `claim_node` acquires `nodes FOR UPDATE -> tasks FOR SHARE`, serializes with
//!    concurrent task pause (`dispatch_enabled = 0`) and archive (`status = 'ARCHIVED'`),
//!    and never commits an active lease on a paused/archived task (zero deadlock).
//! 2. `claim_next_node` acquires `nodes FOR UPDATE SKIP LOCKED -> tasks FOR SHARE`
//!    before mutating `nodes`, rolls back & excludes tasks paused/archived/untagged
//!    concurrently, falls through cleanly to another active task (or returns `None`
//!    with the paused task untouched).
//! 3. `resolve_failure_aggregate` acquires `failure_aggregates -> nodes (ASC) -> tasks FOR SHARE`,
//!    observes concurrent co-planner revocation under `FOR SHARE`, and never deadlocks
//!    against concurrent `set_node_dispatch` + `update_task_policy`.

use pm_data::{
    DataError, NodeWriteRepository, PgPoolConfig, PgPoolHandle, PgRepositories,
    PlannerWriteRepository,
};
use pm_domain::{
    ClaimCandidate, ClaimNextNodeRequest, ClaimNodeRequest, DomainError, PlannerActor,
    SetNodeDispatchDbParams, UpdateTaskPolicyDbParams,
};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Barrier;

mod cooldown;
mod policy;
mod release;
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
        max_connections: 12,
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
        max_active_leases_per_member: None,
    }
}

fn claim_next_req(
    task_ids: Option<Vec<&str>>,
    required_tags: Vec<&str>,
    candidates: &[&str],
    member: &str,
    agent_id: &str,
    now: f64,
) -> ClaimNextNodeRequest {
    ClaimNextNodeRequest {
        task_ids: task_ids.map(|ids| ids.into_iter().map(str::to_string).collect()),
        exclude_task_ids: vec![],
        required_tags: required_tags.into_iter().map(str::to_string).collect(),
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
        max_active_leases_per_member: None,
        available_minutes: None,
        max_verify_attempts: None,
    }
}

fn owner_actor() -> PlannerActor {
    PlannerActor {
        role: "planner".into(),
        member_id: Some("owner".into()),
    }
}

fn co_planner_actor(id: &str) -> PlannerActor {
    PlannerActor {
        role: "planner".into(),
        member_id: Some(id.into()),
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

async fn assert_node_is_locked(db: &sqlx::PgPool, node_id: &str) {
    let mut probe = db.begin().await.unwrap();
    let err = sqlx::query("SELECT 1 FROM nodes WHERE node_id = $1 FOR UPDATE NOWAIT")
        .bind(node_id)
        .execute(&mut *probe)
        .await
        .expect_err("expected node row to already be locked FOR UPDATE");
    let code = err
        .as_database_error()
        .and_then(|db_err| db_err.code())
        .map(|c| c.into_owned());
    assert_eq!(
        code.as_deref(),
        Some("55P03"),
        "expected lock_not_available (55P03) for locked node {node_id}, got {err:?}"
    );
    probe.rollback().await.unwrap();
}

// Keep direct tests at the crate root so their libtest names stay unchanged.
include!("claim_node.rs");
include!("claim_next_node.rs");
include!("resolve_failure_aggregate.rs");
