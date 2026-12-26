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

#[path = "common/test_schema.rs"]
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

#[tokio::test]
async fn owner_index_collisions_keep_exact_lease_ownership_and_quota() {
    let Some((dsn, schema, pool, repo)) = setup_fixture("pm_claim_owner").await else {
        return;
    };
    // Same first 64 characters, including an embedded delimiter and LIKE metacharacters.
    let prefix = "甲".repeat(64);
    let member = format!("{prefix}A:team%_");
    let agent = format!("{member}:prover-1");
    let sibling = format!("{prefix}B:team%_:prover-1");
    sqlx::raw_sql(
        "INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend)
         VALUES ('t','Demo','True','[]','lean');
         INSERT INTO nodes(task_id,node_id,status,statement,imports)
         VALUES ('t','new','OPEN','True','[]'),('t','other','OPEN','True','[]');",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO prover_instances(member_id,slot,agent_id,enabled,session_hash,issuer_hash,last_seen_at)
         VALUES ($1,1,$2,1,'session','issuer',1000)",
    )
    .bind(&member)
    .bind(&agent)
    .execute(pool.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO nodes(task_id,node_id,status,statement,imports,claimed_by,lease_expires_at)
         VALUES ('t','bare','LEASED','True','[]',$1,1050),
                ('t','sibling','LEASED','True','[]',$2,1200),
                ('t','expired','LEASED','True','[]',$3,1000)",
    )
    .bind(&member)
    .bind(&sibling)
    .bind(&agent)
    .execute(pool.pool())
    .await
    .unwrap();

    let req = |node, limit| claim_node_req(node, &member, &agent, 1000., limit, false);
    assert_conflict_contains(
        repo.claim_node(&req("new", Some(1)), &|_| false).await,
        "LEASE_LIMIT_REACHED",
    );
    repo.claim_node(&req("new", Some(2)), &|_| false)
        .await
        .unwrap();
    assert_conflict_contains(
        repo.claim_node(&req("other", None), &|_| false).await,
        "INSTANCE_BUSY",
    );
    let active = repo.list_active_leases(&member, 1000.).await.unwrap();
    let ids: Vec<_> = active.iter().map(|lease| lease.node_id.as_str()).collect();
    assert_eq!(ids, ["bare", "new"]);
    pool.close().await;
    test_schema::drop(&dsn, &schema).await;
}

#[tokio::test]
async fn disabled_instance_blocks_claims_while_non_instance_and_planner_override_pass() {
    let Some((dsn, schema, pool, repo)) = setup_fixture("pm_claim_inst_stop").await else {
        return;
    };

    sqlx::raw_sql(
        r#"INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,owner_planner)
           VALUES ('t1','Demo','True','[]','lean','owner');
           INSERT INTO nodes(task_id,node_id,status,statement,imports)
           VALUES ('t1','n1','OPEN','True','[]'),
                  ('t1','n2','OPEN','True','[]'),
                  ('t1','n3','OPEN','True','[]');
           INSERT INTO prover_instances(member_id,slot,agent_id,enabled,session_hash,issuer_hash,last_seen_at)
           VALUES ('Ada',1,'Ada:prover-1',0,'sess-1','pat-1',1000.0),
                  ('Ada',2,'Ada:prover-2',1,'sess-2','pat-1',1000.0);"#,
    )
    .execute(pool.pool())
    .await
    .unwrap();

    // Disabled slot cannot claim via claim_node or claim_next_node.
    let err_direct = repo
        .claim_node(
            &claim_node_req("n1", "Ada", "Ada:prover-1", 1000.0, None, false),
            &|_| false,
        )
        .await;
    assert_conflict_contains(err_direct, "INSTANCE_STOPPING");

    let err_next = repo
        .claim_next_node(&claim_next_req(
            &["n1", "n2"],
            "Ada",
            "Ada:prover-1",
            1000.0,
            None,
        ))
        .await;
    assert_conflict_contains(err_next, "INSTANCE_STOPPING");

    let open_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM nodes WHERE status = 'OPEN'")
        .fetch_one(pool.pool())
        .await
        .unwrap();
    assert_eq!(open_count, 3);

    // Enabled sibling slot succeeds.
    let slot2 = repo
        .claim_node(
            &claim_node_req("n1", "Ada", "Ada:prover-2", 1000.0, None, false),
            &|_| false,
        )
        .await
        .unwrap();
    assert_eq!(slot2.node_id, "n1");
    assert_eq!(slot2.claimed_by, "Ada:prover-2");

    // Non-instance agent_id (no row in prover_instances) is unaffected.
    let manual = repo
        .claim_next_node(&claim_next_req(
            &["n2", "n3"],
            "Bob",
            "Bob:manual",
            1000.0,
            None,
        ))
        .await
        .unwrap()
        .expect("non-instance agent should claim n2");
    assert_eq!(manual.node_id, "n2");
    assert_eq!(manual.claimed_by, "Bob:manual");

    // Planner override bypasses instance gate cleanly.
    let override_lease = repo
        .claim_node(
            &claim_node_req("n3", "Ada", "Ada:prover-1", 1000.0, None, true),
            &|_| false,
        )
        .await
        .unwrap();
    assert_eq!(override_lease.node_id, "n3");

    pool.close().await;
    test_schema::drop(&dsn, &schema).await;
}

#[tokio::test]
async fn single_slot_busy_allows_sibling_slot_and_ignores_expired_leases() {
    let Some((dsn, schema, pool, repo)) = setup_fixture("pm_claim_inst_busy").await else {
        return;
    };

    sqlx::raw_sql(
        r#"INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,owner_planner)
           VALUES ('t1','Demo','True','[]','lean','owner');
           INSERT INTO nodes(task_id,node_id,status,statement,imports)
           VALUES ('t1','n1','OPEN','True','[]'),
                  ('t1','n2','OPEN','True','[]'),
                  ('t1','n3','OPEN','True','[]'),
                  ('t1','n4','OPEN','True','[]');
           INSERT INTO prover_instances(member_id,slot,agent_id,enabled,session_hash,issuer_hash,last_seen_at)
           VALUES ('Bob',1,'Bob:prover-1',1,'sess-1','pat-1',1000.0),
                  ('Bob',2,'Bob:prover-2',1,'sess-2','pat-1',1000.0);"#,
    )
    .execute(pool.pool())
    .await
    .unwrap();

    // Slot 1 claims n1 (initial_activity_ttl = 600s -> expires at 1600.0).
    let l1 = repo
        .claim_node(
            &claim_node_req("n1", "Bob", "Bob:prover-1", 1000.0, Some(4), false),
            &|_| false,
        )
        .await
        .unwrap();
    assert_eq!(l1.node_id, "n1");
    assert_eq!(l1.lease_expires_at, 1600.0);

    // Same slot blocked on both claim_node and claim_next_node even when
    // max_active_leases_per_member is None or > 1.
    for limit in [None, Some(4)] {
        let err_direct = repo
            .claim_node(
                &claim_node_req("n2", "Bob", "Bob:prover-1", 1050.0, limit, false),
                &|_| false,
            )
            .await;
        assert_conflict_contains(err_direct, "INSTANCE_BUSY");

        let err_next = repo
            .claim_next_node(&claim_next_req(
                &["n2", "n3"],
                "Bob",
                "Bob:prover-1",
                1050.0,
                limit,
            ))
            .await;
        assert_conflict_contains(err_next, "INSTANCE_BUSY");
    }

    // Sibling slot 2 of the same member can claim concurrently.
    let l2 = repo
        .claim_node(
            &claim_node_req("n2", "Bob", "Bob:prover-2", 1050.0, Some(4), false),
            &|_| false,
        )
        .await
        .unwrap();
    assert_eq!(l2.node_id, "n2");
    assert_eq!(l2.claimed_by, "Bob:prover-2");

    // Slot 2 is now busy as well.
    let err_slot2 = repo
        .claim_next_node(&claim_next_req(
            &["n3", "n4"],
            "Bob",
            "Bob:prover-2",
            1060.0,
            Some(4),
        ))
        .await;
    assert_conflict_contains(err_slot2, "INSTANCE_BUSY");

    // Once slot 1's lease expires (now = 1600.0 >= 1600.0), it is NOT busy and can claim n3.
    let l3 = repo
        .claim_node(
            &claim_node_req("n3", "Bob", "Bob:prover-1", 1600.0, None, false),
            &|_| false,
        )
        .await
        .unwrap();
    assert_eq!(l3.node_id, "n3");

    // Once slot 2's lease expires (1050 + 600 = 1650.0), slot 2 can reclaim n2 itself
    // and later claim via claim_next_node once expired again.
    let reclaimed = repo
        .claim_node(
            &claim_node_req("n2", "Bob", "Bob:prover-2", 1650.0, None, false),
            &|_| false,
        )
        .await
        .unwrap();
    assert_eq!(reclaimed.node_id, "n2");
    assert_eq!(reclaimed.lease_epoch, l2.lease_epoch + 1);

    let next_after_expiry = repo
        .claim_next_node(&claim_next_req(
            &["n4"],
            "Bob",
            "Bob:prover-2",
            2250.0,
            None,
        ))
        .await
        .unwrap()
        .expect("slot 2 should claim n4 once its lease on n2 expired");
    assert_eq!(next_after_expiry.node_id, "n4");

    pool.close().await;
    test_schema::drop(&dsn, &schema).await;
}

#[tokio::test]
async fn direct_and_next_claims_share_one_remaining_member_slot() {
    let Some((dsn, schema, pool, repo)) = setup_fixture("pm_claim_member_race").await else {
        return;
    };
    let repo = repo.with_notify_channel(pm_data::queue_channel_for_schema(Some(&schema)));
    sqlx::raw_sql(
        "INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend)
         VALUES ('t1','Demo','True','[]','lean');
         INSERT INTO nodes(task_id,node_id,status,statement,imports,claimed_by,lease_expires_at)
         VALUES ('t1','bare','LEASED','True','[]','Ada',1100),
                ('t1','nested','LEASED','True','[]','Ada:manual:1',1100),
                ('t1','other','LEASED','True','[]','Adam:1',1100),
                ('t1','expired','LEASED','True','[]','Ada:prover-1',1000),
                ('t1','n1','OPEN','True','[]',NULL,NULL),
                ('t1','n2','OPEN','True','[]',NULL,NULL);
         INSERT INTO prover_instances(member_id,slot,agent_id,enabled,session_hash,issuer_hash,last_seen_at)
         VALUES ('Ada',1,'Ada:prover-1',1,'sess-1','pat-1',1000),
                ('Ada',2,'Ada:prover-2',1,'sess-2','pat-1',1000);",
    )
    .execute(pool.pool())
    .await
    .unwrap();

    // Only bare and nested count. Both instances are idle at the exact
    // expiry boundary, but only one of them can take the last member slot.
    let direct = claim_node_req("n1", "Ada", "Ada:prover-1", 1000.0, Some(3), false);
    let next = claim_next_req(&["n2"], "Ada", "Ada:prover-2", 1000.0, Some(3));
    let results = tokio::join!(
        repo.claim_node(&direct, &|_| false),
        repo.claim_next_node(&next)
    );
    match results {
        (Ok(_), Err(DataError::Conflict(msg))) | (Err(DataError::Conflict(msg)), Ok(Some(_))) => {
            assert!(msg.contains("LEASE_LIMIT_REACHED"), "{msg}");
        }
        other => panic!("expected exactly one claim and one quota conflict, got {other:?}"),
    }
    let claimed: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM nodes WHERE node_id IN ('n1','n2') AND status = 'LEASED'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(claimed, 1);
    pool.close().await;
    test_schema::drop(&dsn, &schema).await;
}

#[tokio::test]
async fn concurrent_same_slot_claims_serialize_to_strictly_one_active_lease() {
    let Some((dsn, schema, pool, repo)) = setup_fixture("pm_claim_inst_race").await else {
        return;
    };

    sqlx::raw_sql(
        r#"INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,owner_planner)
           VALUES ('t1','Demo','True','[]','lean','owner');
           INSERT INTO nodes(task_id,node_id,status,statement,imports)
           VALUES ('t1','n1','OPEN','True','[]'),
                  ('t1','n2','OPEN','True','[]'),
                  ('t1','n3','OPEN','True','[]'),
                  ('t1','n4','OPEN','True','[]'),
                  ('t1','n5','OPEN','True','[]'),
                  ('t1','n6','OPEN','True','[]');
           INSERT INTO prover_instances(member_id,slot,agent_id,enabled,session_hash,issuer_hash,last_seen_at)
           VALUES ('Cara',1,'Cara:prover-1',1,'sess-1','pat-1',1000.0);"#,
    )
    .execute(pool.pool())
    .await
    .unwrap();

    // Case A: Two concurrent claim_node calls on two distinct OPEN nodes.
    let barrier_a = Arc::new(Barrier::new(2));
    let (r1, r2) = tokio::join!(
        {
            let repo = repo.clone();
            let b = barrier_a.clone();
            async move {
                b.wait().await;
                repo.claim_node(
                    &claim_node_req("n1", "Cara", "Cara:prover-1", 1000.0, None, false),
                    &|_| false,
                )
                .await
            }
        },
        {
            let repo = repo.clone();
            let b = barrier_a.clone();
            async move {
                b.wait().await;
                repo.claim_node(
                    &claim_node_req("n2", "Cara", "Cara:prover-1", 1000.0, None, false),
                    &|_| false,
                )
                .await
            }
        }
    );
    match (r1, r2) {
        (Ok(_), Err(DataError::Conflict(msg))) | (Err(DataError::Conflict(msg)), Ok(_)) => {
            assert!(msg.contains("INSTANCE_BUSY"), "unexpected conflict: {msg}");
        }
        other => panic!("expected strictly 1 Ok and 1 INSTANCE_BUSY, got {other:?}"),
    }
    let active_a: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM nodes
         WHERE claimed_by = 'Cara:prover-1' AND status = 'LEASED' AND lease_expires_at > 1000.0",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(active_a, 1);

    // Case B: Two concurrent claim_next_node calls after previous lease expires (now = 2000.0).
    let barrier_b = Arc::new(Barrier::new(2));
    let (n1_res, n2_res) = tokio::join!(
        {
            let repo = repo.clone();
            let b = barrier_b.clone();
            async move {
                b.wait().await;
                repo.claim_next_node(&claim_next_req(
                    &["n3", "n4"],
                    "Cara",
                    "Cara:prover-1",
                    2000.0,
                    None,
                ))
                .await
            }
        },
        {
            let repo = repo.clone();
            let b = barrier_b.clone();
            async move {
                b.wait().await;
                repo.claim_next_node(&claim_next_req(
                    &["n4", "n3"],
                    "Cara",
                    "Cara:prover-1",
                    2000.0,
                    None,
                ))
                .await
            }
        }
    );
    match (n1_res, n2_res) {
        (Ok(Some(_)), Err(DataError::Conflict(msg)))
        | (Err(DataError::Conflict(msg)), Ok(Some(_))) => {
            assert!(msg.contains("INSTANCE_BUSY"), "unexpected conflict: {msg}");
        }
        other => panic!("expected strictly 1 Ok(Some) and 1 INSTANCE_BUSY, got {other:?}"),
    }
    let active_b: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM nodes
         WHERE claimed_by = 'Cara:prover-1' AND status = 'LEASED' AND lease_expires_at > 2000.0",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(active_b, 1);

    // Case C: Concurrent claim_node + claim_next_node after previous lease expires (now = 3000.0).
    let barrier_c = Arc::new(Barrier::new(2));
    let (c1, c2) = tokio::join!(
        {
            let repo = repo.clone();
            let b = barrier_c.clone();
            async move {
                b.wait().await;
                repo.claim_node(
                    &claim_node_req("n5", "Cara", "Cara:prover-1", 3000.0, None, false),
                    &|_| false,
                )
                .await
            }
        },
        {
            let repo = repo.clone();
            let b = barrier_c.clone();
            async move {
                b.wait().await;
                repo.claim_next_node(&claim_next_req(
                    &["n6"],
                    "Cara",
                    "Cara:prover-1",
                    3000.0,
                    None,
                ))
                .await
            }
        }
    );
    match (c1, c2) {
        (Ok(_), Err(DataError::Conflict(msg))) | (Err(DataError::Conflict(msg)), Ok(Some(_))) => {
            assert!(msg.contains("INSTANCE_BUSY"), "unexpected conflict: {msg}");
        }
        other => panic!("expected strictly 1 claim success and 1 INSTANCE_BUSY, got {other:?}"),
    }
    let active_c: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM nodes
         WHERE claimed_by = 'Cara:prover-1' AND status = 'LEASED' AND lease_expires_at > 3000.0",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(active_c, 1);

    pool.close().await;
    test_schema::drop(&dsn, &schema).await;
}

#[tokio::test]
async fn concurrent_revoke_or_disable_vs_claim_preserves_lock_order_and_never_orphans_lease() {
    let Some((dsn, schema, pool, repo)) = setup_fixture("pm_claim_inst_revoke").await else {
        return;
    };

    sqlx::raw_sql(
        r#"INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,owner_planner)
           VALUES ('t1','Demo','True','[]','lean','owner');
           INSERT INTO nodes(task_id,node_id,status,statement,imports)
           VALUES ('t1','d_n1','OPEN','True','[]');
           INSERT INTO prover_instances(member_id,slot,agent_id,enabled,session_hash,issuer_hash,last_seen_at)
           VALUES ('Dana',1,'Dana:prover-1',1,'sess-0','pat-1',1000.0);"#,
    )
    .execute(pool.pool())
    .await
    .unwrap();

    // 1. Deterministic lock-order proof: claim_node locks prover_instances BEFORE nodes,
    //    and EPQ re-evaluation observes enabled = 0 committed by the lock holder.
    let mut holder = pool.pool().begin().await.unwrap();
    let holder_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *holder)
        .await
        .unwrap();
    sqlx::query(
        "SELECT agent_id FROM prover_instances WHERE agent_id = 'Dana:prover-1' FOR UPDATE",
    )
    .execute(&mut *holder)
    .await
    .unwrap();

    let repo_claim = repo.clone();
    let claim_task = tokio::spawn(async move {
        repo_claim
            .claim_node(
                &claim_node_req("d_n1", "Dana", "Dana:prover-1", 1000.0, None, false),
                &|_| false,
            )
            .await
    });
    wait_until_blocked_by(pool.pool(), holder_pid).await;

    // While claim_node is blocked on prover_instances, d_n1 must NOT be locked yet.
    let mut probe = pool.pool().begin().await.unwrap();
    sqlx::query("SELECT 1 FROM nodes WHERE node_id = 'd_n1' FOR UPDATE NOWAIT")
        .execute(&mut *probe)
        .await
        .expect("nodes row must not be locked before prover_instances");
    probe.rollback().await.unwrap();

    // Disable the instance before releasing the holder lock.
    sqlx::query("UPDATE prover_instances SET enabled = 0 WHERE agent_id = 'Dana:prover-1'")
        .execute(&mut *holder)
        .await
        .unwrap();
    holder.commit().await.unwrap();

    let blocked_claim_res = claim_task.await.unwrap();
    assert_conflict_contains(blocked_claim_res, "INSTANCE_STOPPING");
    let status_after_disable: String =
        sqlx::query_scalar("SELECT status FROM nodes WHERE node_id = 'd_n1'")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(status_after_disable, "OPEN");

    // 2. Concurrent prover_revoke vs claim_node / claim_next_node across 10 rounds:
    //    zero deadlocks and never leaves a disabled instance holding a newly claimed lease.
    for round in 0..10_i32 {
        let now = 2000.0 + f64::from(round) * 10.0;
        let sess = format!("sess-round-{round}");
        sqlx::query(
            "UPDATE prover_instances
             SET enabled = 1, session_hash = $1, issuer_hash = 'pat-1', last_seen_at = $2
             WHERE agent_id = 'Dana:prover-1'",
        )
        .bind(&sess)
        .bind(now)
        .execute(pool.pool())
        .await
        .unwrap();
        sqlx::query(
            "UPDATE nodes
             SET status = 'OPEN', claimed_by = NULL, lease_expires_at = NULL,
                 initial_activity_deadline_at = NULL
             WHERE node_id = 'd_n1'",
        )
        .execute(pool.pool())
        .await
        .unwrap();

        let barrier = Arc::new(Barrier::new(2));
        let (revoke_res, claim_res) = tokio::join!(
            {
                let repo = repo.clone();
                let b = barrier.clone();
                let sess = sess.clone();
                async move {
                    b.wait().await;
                    repo.prover_revoke("Dana", "Dana:prover-1", &sess, now + 1.0)
                        .await
                }
            },
            {
                let repo = repo.clone();
                let b = barrier.clone();
                async move {
                    b.wait().await;
                    if round % 2 == 0 {
                        repo.claim_node(
                            &claim_node_req("d_n1", "Dana", "Dana:prover-1", now, None, false),
                            &|_| false,
                        )
                        .await
                        .map(Some)
                    } else {
                        repo.claim_next_node(&claim_next_req(
                            &["d_n1"],
                            "Dana",
                            "Dana:prover-1",
                            now,
                            None,
                        ))
                        .await
                    }
                }
            }
        );

        revoke_res.unwrap_or_else(|e| panic!("round {round}: prover_revoke failed: {e}"));
        match claim_res {
            Ok(Some(_)) => {}
            Err(DataError::Conflict(msg)) if msg.contains("INSTANCE_STOPPING") => {}
            other => panic!("round {round}: unexpected claim outcome vs revoke: {other:?}"),
        }

        let (enabled, leased, active_sessions): (i32, i64, i64) = sqlx::query_as(
            "SELECT
                (SELECT enabled FROM prover_instances WHERE agent_id = 'Dana:prover-1'),
                (SELECT COUNT(*) FROM nodes
                 WHERE claimed_by = 'Dana:prover-1' AND status = 'LEASED'),
                (SELECT COUNT(*) FROM contribution_sessions
                 WHERE agent_id = 'Dana:prover-1' AND outcome = 'ACTIVE')",
        )
        .fetch_one(pool.pool())
        .await
        .unwrap();
        assert_eq!(enabled, 0, "round {round}: instance must be disabled");
        assert_eq!(
            leased, 0,
            "round {round}: disabled instance must never retain a leased node"
        );
        assert_eq!(
            active_sessions, 0,
            "round {round}: disabled instance must never retain an active session"
        );
    }

    // 3. Concurrent prover_configure(Stop([1])) vs claim_node also serializes without deadlock.
    sqlx::query("UPDATE prover_instances SET enabled = 1 WHERE agent_id = 'Dana:prover-1'")
        .execute(pool.pool())
        .await
        .unwrap();
    let barrier_stop = Arc::new(Barrier::new(2));
    let (stop_res, claim_stop_res) = tokio::join!(
        {
            let repo = repo.clone();
            let b = barrier_stop.clone();
            async move {
                b.wait().await;
                repo.prover_configure(
                    "Dana",
                    &ProverConfigureCommand::Stop(vec![1]),
                    "Dana:prover-1",
                    &[],
                )
                .await
            }
        },
        {
            let repo = repo.clone();
            let b = barrier_stop.clone();
            async move {
                b.wait().await;
                repo.claim_node(
                    &claim_node_req("d_n1", "Dana", "Dana:prover-1", 3000.0, None, false),
                    &|_| false,
                )
                .await
            }
        }
    );
    stop_res.unwrap();
    match claim_stop_res {
        Ok(_) => {}
        Err(DataError::Conflict(msg)) if msg.contains("INSTANCE_STOPPING") => {}
        other => panic!("unexpected claim outcome vs Stop([1]): {other:?}"),
    }

    pool.close().await;
    test_schema::drop(&dsn, &schema).await;
}
