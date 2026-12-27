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

#[path = "common/test_schema.rs"]
mod test_schema;

#[path = "pg_claim_task_lock/release.rs"]
mod release;

#[path = "pg_claim_task_lock/cooldown.rs"]
mod cooldown;

#[path = "pg_claim_task_lock/policy.rs"]
mod policy;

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

#[tokio::test]
async fn claim_node_checks_both_parent_links_even_across_tasks() {
    let Some((dsn, schema, pool, repo)) = setup_fixture("pm_claim_parents").await else {
        return;
    };

    // Historical foreign keys allow a parent in another task. Shared links
    // still have to agree with the child's task, even for those old records.
    sqlx::raw_sql(
        "INSERT INTO tasks(task_id, module_name, frozen_statement, imports, backend)
         VALUES ('a', 'Demo.A', 'True', '[]', 'lean'), ('b', 'Demo.B', 'True', '[]', 'lean');
         INSERT INTO nodes(task_id, node_id, parent_node_id, statement, imports)
         VALUES ('a', 'direct', NULL, 'True', '[]'),
                ('a', 'shared', NULL, 'True', '[]'),
                ('a', 'cross_direct', NULL, 'True', '[]'),
                ('a', 'cross_shared', NULL, 'True', '[]'),
                ('a', 'wrong_edge_task', NULL, 'True', '[]'),
                ('a', 'leaf', NULL, 'True', '[]'),
                ('a', 'child_a', 'direct', 'True', '[]'),
                ('b', 'child_b', 'cross_direct', 'True', '[]');
         INSERT INTO node_edges(task_id, parent_id, child_id)
         VALUES ('a', 'shared', 'child_a'),
                ('b', 'cross_shared', 'child_b'),
                ('a', 'wrong_edge_task', 'child_b');",
    )
    .execute(pool.pool())
    .await
    .unwrap();

    let request = |id: &str| claim_node_req(id, "Ada", &format!("Ada:{id}"), 1000.0, false);
    let parents = ["direct", "shared", "cross_direct", "cross_shared"];
    for id in parents {
        let result = repo.claim_node(&request(id), &|_| false).await;
        assert!(
            matches!(&result, Err(DataError::Conflict(msg)) if msg.contains("active children")),
            "{id}: expected active child conflict, got {result:?}"
        );
    }
    for id in ["leaf", "wrong_edge_task"] {
        let lease = repo.claim_node(&request(id), &|_| false).await.unwrap();
        assert_eq!(lease.node_id, id);
    }

    sqlx::query("UPDATE nodes SET status = 'PRUNED' WHERE node_id IN ('child_a', 'child_b')")
        .execute(pool.pool())
        .await
        .unwrap();
    for id in parents {
        let lease = repo.claim_node(&request(id), &|_| false).await.unwrap();
        assert_eq!(lease.node_id, id);
    }

    pool.close().await;
    test_schema::drop(&dsn, &schema).await;
}

#[tokio::test]
async fn claim_node_waits_on_task_for_share_and_rejects_pause_or_archive_without_deadlock() {
    let Some((dsn, schema, pool, repo)) = setup_fixture("pm_claim_node_task_lock").await else {
        return;
    };

    sqlx::raw_sql(
        r#"INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,owner_planner)
           VALUES ('t_pause','DemoA','True','[]','lean','owner'),
                  ('t_arch','DemoB','True','[]','lean','owner'),
                  ('t_race','DemoC','True','[]','lean','owner');
           INSERT INTO nodes(task_id,node_id,status,statement,imports)
           VALUES ('t_pause','n_pause','OPEN','True','[]'),
                  ('t_arch','n_arch','OPEN','True','[]'),
                  ('t_race','n_race','OPEN','True','[]');"#,
    )
    .execute(pool.pool())
    .await
    .unwrap();

    // 1. Deterministic lock-order proof: concurrent task pause (`dispatch_enabled = 0`).
    let mut holder = pool.pool().begin().await.unwrap();
    let holder_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *holder)
        .await
        .unwrap();
    sqlx::query("SELECT task_id FROM tasks WHERE task_id = 't_pause' FOR UPDATE")
        .execute(&mut *holder)
        .await
        .unwrap();

    let claim_task = {
        let repo = repo.clone();
        tokio::spawn(async move {
            repo.claim_node(
                &claim_node_req("n_pause", "Ada", "Ada:prover-1", 1000.0, false),
                &|_| false,
            )
            .await
        })
    };
    wait_until_blocked_by(pool.pool(), holder_pid).await;
    // Canonical lock order proof: `claim_node` already holds `nodes FOR UPDATE`
    // while waiting on `tasks FOR SHARE`.
    assert_node_is_locked(pool.pool(), "n_pause").await;

    sqlx::query("UPDATE tasks SET dispatch_enabled = 0 WHERE task_id = 't_pause'")
        .execute(&mut *holder)
        .await
        .unwrap();
    holder.commit().await.unwrap();

    match claim_task.await.unwrap() {
        Err(DataError::Conflict(msg)) if msg.contains("disabled or paused") => {}
        other => panic!("expected Conflict(disabled or paused), got {other:?}"),
    }
    let (status, claimed_by, sessions): (String, Option<String>, i64) = sqlx::query_as(
        "SELECT n.status, n.claimed_by,
                (SELECT COUNT(*) FROM contribution_sessions WHERE node_id = 'n_pause')
         FROM nodes n WHERE n.node_id = 'n_pause'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(status, "OPEN");
    assert!(claimed_by.is_none());
    assert_eq!(sessions, 0);

    // 2. Deterministic proof: concurrent archive (`status = 'ARCHIVED'`) blocks even
    //    `planner_override = true`.
    let mut arch_holder = pool.pool().begin().await.unwrap();
    let arch_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *arch_holder)
        .await
        .unwrap();
    sqlx::query("SELECT task_id FROM tasks WHERE task_id = 't_arch' FOR UPDATE")
        .execute(&mut *arch_holder)
        .await
        .unwrap();

    let arch_claim = {
        let repo = repo.clone();
        tokio::spawn(async move {
            repo.claim_node(
                &claim_node_req("n_arch", "owner", "owner:planner", 1000.0, true),
                &|_| false,
            )
            .await
        })
    };
    wait_until_blocked_by(pool.pool(), arch_pid).await;
    assert_node_is_locked(pool.pool(), "n_arch").await;

    sqlx::query("UPDATE tasks SET status = 'ARCHIVED' WHERE task_id = 't_arch'")
        .execute(&mut *arch_holder)
        .await
        .unwrap();
    arch_holder.commit().await.unwrap();

    match arch_claim.await.unwrap() {
        Err(DataError::Conflict(msg)) if msg.contains("disabled or paused") => {}
        other => panic!("expected Conflict(disabled or paused) on archived task, got {other:?}"),
    }
    let arch_node_status: String =
        sqlx::query_scalar("SELECT status FROM nodes WHERE node_id = 'n_arch'")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(arch_node_status, "OPEN");

    // 3. Multi-round concurrent race: `update_task_policy(dispatch_enabled = false)`
    //    vs `claim_node` — zero deadlocks across 10 rounds.
    for round in 0..10_i32 {
        sqlx::query("UPDATE tasks SET dispatch_enabled = 1 WHERE task_id = 't_race'")
            .execute(pool.pool())
            .await
            .unwrap();
        sqlx::query(
            "UPDATE nodes
             SET status = 'OPEN', claimed_by = NULL, lease_expires_at = NULL,
                 initial_activity_deadline_at = NULL
             WHERE node_id = 'n_race'",
        )
        .execute(pool.pool())
        .await
        .unwrap();

        let barrier = Arc::new(Barrier::new(2));
        let now = 2000.0 + f64::from(round) * 10.0;
        let (pause_res, claim_res) = tokio::join!(
            {
                let repo = repo.clone();
                let b = barrier.clone();
                async move {
                    b.wait().await;
                    repo.update_task_policy(&UpdateTaskPolicyDbParams {
                        actor: owner_actor(),
                        task_id: "t_race".into(),
                        priority: None,
                        tags: None,
                        expected_tags: None,
                        co_planners: None,
                        expected_co_planners: None,
                        dispatch_enabled: Some(false),
                        owner_planner: None,
                    })
                    .await
                }
            },
            {
                let repo = repo.clone();
                let b = barrier.clone();
                async move {
                    b.wait().await;
                    repo.claim_node(
                        &claim_node_req("n_race", "Ada", "Ada:prover-1", now, false),
                        &|_| false,
                    )
                    .await
                }
            }
        );

        pause_res.unwrap_or_else(|e| panic!("round {round}: update_task_policy failed: {e:?}"));
        match claim_res {
            Ok(_) => {}
            Err(DataError::Conflict(msg)) if msg.contains("disabled or paused") => {}
            other => panic!("round {round}: unexpected claim_node outcome: {other:?}"),
        }
    }

    pool.close().await;
    test_schema::drop(&dsn, &schema).await;
}

#[tokio::test]
async fn claim_next_node_never_leases_paused_or_archived_task_and_falls_through_to_active_task() {
    let Some((dsn, schema, pool, repo)) = setup_fixture("pm_claim_next_task_lock").await else {
        return;
    };

    sqlx::raw_sql(
        r#"INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,owner_planner,tags)
           VALUES ('task_a','DemoA','True','[]','lean','owner','["algebra"]'),
                  ('task_b','DemoB','True','[]','lean','owner','["algebra"]'),
                  ('task_c','DemoC','True','[]','lean','owner','["algebra"]');
           INSERT INTO nodes(task_id,node_id,status,statement,imports)
           VALUES ('task_a','na1','OPEN','True','[]'),
                  ('task_b','nb1','OPEN','True','[]'),
                  ('task_c','nc1','OPEN','True','[]');"#,
    )
    .execute(pool.pool())
    .await
    .unwrap();

    // Case A: Single candidate task A is paused while `claim_next_node` waits on
    // `tasks FOR SHARE` -> rolls back cleanly and returns `Ok(None)` with `na1` OPEN.
    let mut holder_a = pool.pool().begin().await.unwrap();
    let holder_a_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *holder_a)
        .await
        .unwrap();
    sqlx::query("SELECT task_id FROM tasks WHERE task_id = 'task_a' FOR UPDATE")
        .execute(&mut *holder_a)
        .await
        .unwrap();

    let claim_only_a = {
        let repo = repo.clone();
        tokio::spawn(async move {
            repo.claim_next_node(&claim_next_req(
                Some(vec!["task_a"]),
                vec![],
                &["na1"],
                "Bob",
                "Bob:prover-1",
                1000.0,
            ))
            .await
        })
    };
    wait_until_blocked_by(pool.pool(), holder_a_pid).await;
    assert_node_is_locked(pool.pool(), "na1").await;

    sqlx::query("UPDATE tasks SET dispatch_enabled = 0 WHERE task_id = 'task_a'")
        .execute(&mut *holder_a)
        .await
        .unwrap();
    holder_a.commit().await.unwrap();

    let res_a = claim_only_a.await.unwrap().unwrap();
    assert!(
        res_a.is_none(),
        "expected None when sole candidate task was paused, got {res_a:?}"
    );
    let (na1_status, na1_epoch, na1_claimed, na1_sessions): (String, i32, Option<String>, i64) =
        sqlx::query_as(
            "SELECT n.status, n.lease_epoch, n.claimed_by,
                    (SELECT COUNT(*) FROM contribution_sessions WHERE node_id = 'na1')
             FROM nodes n WHERE n.node_id = 'na1'",
        )
        .fetch_one(pool.pool())
        .await
        .unwrap();
    assert_eq!(na1_status, "OPEN");
    assert_eq!(na1_epoch, 0);
    assert!(na1_claimed.is_none());
    assert_eq!(na1_sessions, 0);

    // Case B: Task A re-enabled then archived concurrently while candidates are `[na1, nb1]`.
    // `claim_next_node` must NOT lease `na1`, must roll back cleanly, exclude `task_a`,
    // and cleanly claim `nb1` from active `task_b`.
    sqlx::query("UPDATE tasks SET dispatch_enabled = 1 WHERE task_id = 'task_a'")
        .execute(pool.pool())
        .await
        .unwrap();
    let mut holder_b = pool.pool().begin().await.unwrap();
    let holder_b_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *holder_b)
        .await
        .unwrap();
    sqlx::query("SELECT task_id FROM tasks WHERE task_id = 'task_a' FOR UPDATE")
        .execute(&mut *holder_b)
        .await
        .unwrap();

    let claim_fallthrough = {
        let repo = repo.clone();
        tokio::spawn(async move {
            repo.claim_next_node(&claim_next_req(
                None,
                vec!["algebra"],
                &["na1", "nb1"],
                "Bob",
                "Bob:prover-1",
                1100.0,
            ))
            .await
        })
    };
    wait_until_blocked_by(pool.pool(), holder_b_pid).await;
    assert_node_is_locked(pool.pool(), "na1").await;

    sqlx::query("UPDATE tasks SET status = 'ARCHIVED' WHERE task_id = 'task_a'")
        .execute(&mut *holder_b)
        .await
        .unwrap();
    holder_b.commit().await.unwrap();

    let claimed = claim_fallthrough
        .await
        .unwrap()
        .unwrap()
        .expect("claim_next_node should fall through to active task_b");
    assert_eq!(claimed.node_id, "nb1");
    assert_eq!(claimed.task_id, "task_b");

    let (na1_status2, na1_epoch2, task_a_sessions): (String, i32, i64) = sqlx::query_as(
        "SELECT n.status, n.lease_epoch,
                (SELECT COUNT(*) FROM contribution_sessions WHERE task_id = 'task_a')
         FROM nodes n WHERE n.node_id = 'na1'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(na1_status2, "OPEN");
    assert_eq!(na1_epoch2, 0);
    assert_eq!(task_a_sessions, 0);

    // Case C: Concurrent required-tag removal on task_b (re-opened) falls through to task_c.
    sqlx::query(
        "UPDATE nodes
         SET status = 'OPEN', claimed_by = NULL, lease_expires_at = NULL,
             initial_activity_deadline_at = NULL
         WHERE node_id = 'nb1'",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let mut holder_c = pool.pool().begin().await.unwrap();
    let holder_c_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *holder_c)
        .await
        .unwrap();
    sqlx::query("SELECT task_id FROM tasks WHERE task_id = 'task_b' FOR UPDATE")
        .execute(&mut *holder_c)
        .await
        .unwrap();

    let claim_tag_fallthrough = {
        let repo = repo.clone();
        tokio::spawn(async move {
            repo.claim_next_node(&claim_next_req(
                None,
                vec!["algebra"],
                &["nb1", "nc1"],
                "Bob",
                "Bob:prover-2",
                1200.0,
            ))
            .await
        })
    };
    wait_until_blocked_by(pool.pool(), holder_c_pid).await;
    assert_node_is_locked(pool.pool(), "nb1").await;

    sqlx::query("UPDATE tasks SET tags = '[]' WHERE task_id = 'task_b'")
        .execute(&mut *holder_c)
        .await
        .unwrap();
    holder_c.commit().await.unwrap();

    let claimed_c = claim_tag_fallthrough
        .await
        .unwrap()
        .unwrap()
        .expect("claim_next_node should fall through to task_c after tag removal");
    assert_eq!(claimed_c.node_id, "nc1");
    assert_eq!(claimed_c.task_id, "task_c");
    let nb1_status: String = sqlx::query_scalar("SELECT status FROM nodes WHERE node_id = 'nb1'")
        .fetch_one(pool.pool())
        .await
        .unwrap();
    assert_eq!(nb1_status, "OPEN");

    // Case D: 10-round concurrent barrier stress between `update_task_policy(dispatch_enabled=false)`
    // on task_b and `claim_next_node([nb1, nc1])` — zero deadlocks.
    sqlx::query("UPDATE tasks SET tags = '[\"algebra\"]' WHERE task_id = 'task_b'")
        .execute(pool.pool())
        .await
        .unwrap();
    for round in 0..10_i32 {
        sqlx::query("UPDATE tasks SET dispatch_enabled = 1 WHERE task_id = 'task_b'")
            .execute(pool.pool())
            .await
            .unwrap();
        sqlx::query(
            "UPDATE nodes
             SET status = 'OPEN', claimed_by = NULL, lease_expires_at = NULL,
                 initial_activity_deadline_at = NULL
             WHERE node_id IN ('nb1', 'nc1')",
        )
        .execute(pool.pool())
        .await
        .unwrap();

        let barrier = Arc::new(Barrier::new(2));
        let now = 2000.0 + f64::from(round) * 10.0;
        let (pause_res, claim_res) = tokio::join!(
            {
                let repo = repo.clone();
                let b = barrier.clone();
                async move {
                    b.wait().await;
                    repo.update_task_policy(&UpdateTaskPolicyDbParams {
                        actor: owner_actor(),
                        task_id: "task_b".into(),
                        priority: None,
                        tags: None,
                        expected_tags: None,
                        co_planners: None,
                        expected_co_planners: None,
                        dispatch_enabled: Some(false),
                        owner_planner: None,
                    })
                    .await
                }
            },
            {
                let repo = repo.clone();
                let b = barrier.clone();
                async move {
                    b.wait().await;
                    repo.claim_next_node(&claim_next_req(
                        None,
                        vec!["algebra"],
                        &["nb1", "nc1"],
                        "Cara",
                        "Cara:prover-1",
                        now,
                    ))
                    .await
                }
            }
        );

        pause_res.unwrap_or_else(|e| panic!("round {round}: update_task_policy failed: {e:?}"));
        let claimed_round = claim_res
            .unwrap_or_else(|e| panic!("round {round}: claim_next_node failed: {e:?}"))
            .expect("either nb1 (before pause) or nc1 (after pause) must be claimed");
        assert!(
            matches!(claimed_round.node_id.as_str(), "nb1" | "nc1"),
            "unexpected claimed node: {:?}",
            claimed_round.node_id
        );
    }

    pool.close().await;
    test_schema::drop(&dsn, &schema).await;
}

#[tokio::test]
async fn resolve_failure_aggregate_locks_nodes_before_tasks_for_share_and_serializes_without_deadlock(
) {
    let Some((dsn, schema, pool, repo)) = setup_fixture("pm_resolve_agg_task_lock").await else {
        return;
    };

    sqlx::raw_sql(
        r#"INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,owner_planner,co_planners)
           VALUES ('t1','Demo','True','[]','lean','owner','["co1"]');
           INSERT INTO nodes(task_id,node_id,status,statement,imports,dispatch_paused,dispatch_pause_origin)
           VALUES ('t1','n_a','OPEN','True','[]',1,'AUTO_FAILURE_AGGREGATE_1'),
                  ('t1','n_b','OPEN','True','[]',1,'AUTO_FAILURE_AGGREGATE_1');
           INSERT INTO failure_aggregates(
               aggregate_id, task_id, node_version, failure_class, prerequisite,
               status, failure_count, streak_count, paused_node_ids,
               pause_threshold, created_at, updated_at
           )
           VALUES (1, 't1', 1, 'MISSING_MATHLIB_LEMMA', 'prereq',
                   'PAUSED', 2, 2, '["n_b","n_a"]', 2, 1000.0, 1000.0);"#,
    )
    .execute(pool.pool())
    .await
    .unwrap();

    // 1. Deterministic lock-order & `tasks FOR SHARE` serialization proof:
    //    Holder locks `tasks(t1) FOR UPDATE`; co-planner `co1` runs
    //    `resolve_failure_aggregate`. It MUST lock `failure_aggregates` + `n_a` & `n_b`
    //    FIRST, then block on `tasks FOR SHARE` (proving `tasks FOR SHARE` is actually
    //    acquired rather than an unlocked MVCC read), and reject with `Forbidden` once
    //    the holder commits revoking `co1` from `co_planners`, without modifying nodes
    //    or the aggregate.
    let mut holder = pool.pool().begin().await.unwrap();
    let holder_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *holder)
        .await
        .unwrap();
    sqlx::query("SELECT task_id FROM tasks WHERE task_id = 't1' FOR UPDATE")
        .execute(&mut *holder)
        .await
        .unwrap();

    let revoked_resolve = {
        let repo = repo.clone();
        tokio::spawn(async move {
            repo.resolve_failure_aggregate(
                &co_planner_actor("co1"),
                1,
                "revoked while waiting",
                1010.0,
            )
            .await
        })
    };
    wait_until_blocked_by(pool.pool(), holder_pid).await;

    // Both paused nodes must ALREADY be locked while `resolve_failure_aggregate`
    // is waiting on `tasks FOR SHARE` (canonical `nodes -> tasks` order).
    assert_node_is_locked(pool.pool(), "n_a").await;
    assert_node_is_locked(pool.pool(), "n_b").await;

    // Mutate `tasks` (revoking `co1` from `co_planners`) and commit.
    sqlx::query("UPDATE tasks SET co_planners = '[]' WHERE task_id = 't1'")
        .execute(&mut *holder)
        .await
        .unwrap();
    holder.commit().await.unwrap();

    match revoked_resolve.await.unwrap() {
        Err(DomainError::Forbidden(_)) => {}
        other => {
            panic!("expected DomainError::Forbidden for concurrently revoked co-planner, got {other:?}")
        }
    }

    // Aggregate must still be PAUSED and both nodes must still be paused.
    let (agg_status, paused_count): (String, i64) = sqlx::query_as(
        "SELECT
            (SELECT status FROM failure_aggregates WHERE aggregate_id = 1),
            (SELECT COUNT(*) FROM nodes WHERE task_id = 't1' AND dispatch_paused = 1)",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(agg_status, "PAUSED");
    assert_eq!(paused_count, 2);

    // 2. Deterministic proof for an authorized planner: restore `co1`, wait on
    //    `tasks FOR SHARE` after locking `n_a` & `n_b` in ascending order, then
    //    commit cleanly after concurrent `update_task_policy`-style `tasks FOR UPDATE`
    //    updates non-revoking fields.
    sqlx::query("UPDATE tasks SET co_planners = '[\"co1\"]' WHERE task_id = 't1'")
        .execute(pool.pool())
        .await
        .unwrap();
    let mut holder2 = pool.pool().begin().await.unwrap();
    let holder2_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *holder2)
        .await
        .unwrap();
    sqlx::query("SELECT task_id FROM tasks WHERE task_id = 't1' FOR UPDATE")
        .execute(&mut *holder2)
        .await
        .unwrap();

    let authorized_resolve = {
        let repo = repo.clone();
        tokio::spawn(async move {
            repo.resolve_failure_aggregate(
                &co_planner_actor("co1"),
                1,
                "serialized resolve",
                1020.0,
            )
            .await
        })
    };
    wait_until_blocked_by(pool.pool(), holder2_pid).await;
    assert_node_is_locked(pool.pool(), "n_a").await;
    assert_node_is_locked(pool.pool(), "n_b").await;

    sqlx::query("UPDATE tasks SET priority = 42 WHERE task_id = 't1'")
        .execute(&mut *holder2)
        .await
        .unwrap();
    holder2.commit().await.unwrap();

    let resolved_after_wait = authorized_resolve.await.unwrap().unwrap();
    assert_eq!(resolved_after_wait.status, "RESOLVED");
    assert_eq!(
        resolved_after_wait.resumed_node_ids,
        vec!["n_a".to_string(), "n_b".to_string()]
    );

    // 3. 3-way concurrency stress (10 rounds): `resolve_failure_aggregate` +
    //    `set_node_dispatch` (reverse input order) + `update_task_policy` — zero deadlocks.
    for round in 0..10_i32 {
        let now = 2000.0 + f64::from(round) * 10.0;
        sqlx::query(
            "UPDATE tasks SET co_planners = '[\"co1\"]', priority = $1 WHERE task_id = 't1'",
        )
        .bind(round + 1)
        .execute(pool.pool())
        .await
        .unwrap();
        sqlx::query(
            "UPDATE nodes
             SET dispatch_paused = 1, dispatch_pause_origin = 'AUTO_FAILURE_AGGREGATE_1'
             WHERE node_id IN ('n_a', 'n_b')",
        )
        .execute(pool.pool())
        .await
        .unwrap();
        sqlx::query(
            "UPDATE failure_aggregates
             SET status = 'PAUSED', paused_node_ids = '[\"n_b\",\"n_a\"]',
                 resolved_at = NULL, resolution_reason = '', updated_at = $1
             WHERE aggregate_id = 1",
        )
        .bind(now)
        .execute(pool.pool())
        .await
        .unwrap();

        let barrier = Arc::new(Barrier::new(3));
        let (resolve_res, dispatch_res, policy_res) = tokio::join!(
            {
                let repo = repo.clone();
                let b = barrier.clone();
                async move {
                    b.wait().await;
                    repo.resolve_failure_aggregate(
                        &co_planner_actor("co1"),
                        1,
                        "concurrent resolve",
                        now + 1.0,
                    )
                    .await
                }
            },
            {
                let repo = repo.clone();
                let b = barrier.clone();
                async move {
                    b.wait().await;
                    repo.set_node_dispatch(&SetNodeDispatchDbParams {
                        actor: owner_actor(),
                        node_ids: vec!["n_b".into(), "n_a".into()],
                        paused: true,
                        reason: "manual pause".into(),
                        category: "MANUAL".into(),
                        force_release: false,
                        expected_lease_epoch: None,
                        actor_label: "owner".into(),
                        now: now + 1.0,
                    })
                    .await
                }
            },
            {
                let repo = repo.clone();
                let b = barrier.clone();
                async move {
                    b.wait().await;
                    repo.update_task_policy(&UpdateTaskPolicyDbParams {
                        actor: owner_actor(),
                        task_id: "t1".into(),
                        priority: Some(round + 11),
                        tags: None,
                        expected_tags: None,
                        co_planners: Some(vec![]),
                        expected_co_planners: None,
                        dispatch_enabled: None,
                        owner_planner: None,
                    })
                    .await
                }
            }
        );

        dispatch_res.unwrap_or_else(|e| panic!("round {round}: set_node_dispatch failed: {e:?}"));
        policy_res.unwrap_or_else(|e| panic!("round {round}: update_task_policy failed: {e:?}"));
        match resolve_res {
            Ok(resolved_round) => assert_eq!(resolved_round.status, "RESOLVED"),
            Err(DomainError::Forbidden(_)) => {
                // `update_task_policy` revoked `co1` before `resolve_failure_aggregate`
                // acquired `tasks FOR SHARE`.
            }
            Err(other) => {
                panic!("round {round}: resolve_failure_aggregate failed unexpectedly: {other:?}")
            }
        }
    }

    // Ensure aggregate 1 is RESOLVED before step 4's already-RESOLVED checks.
    repo.resolve_failure_aggregate(&owner_actor(), 1, "ensure resolved", 5000.0)
        .await
        .unwrap();

    // 4. Already-RESOLVED aggregate still enforces `tasks FOR SHARE` and authorization:
    //    prover gets Forbidden; owner gets idempotent RESOLVED with empty resumed_node_ids.
    let prover_on_resolved = repo
        .resolve_failure_aggregate(
            &PlannerActor {
                role: "prover".into(),
                member_id: Some("co1".into()),
            },
            1,
            "late retry",
            5010.0,
        )
        .await;
    assert!(matches!(prover_on_resolved, Err(DomainError::Forbidden(_))));

    let owner_on_resolved = repo
        .resolve_failure_aggregate(&owner_actor(), 1, "idempotent retry", 5020.0)
        .await
        .unwrap();
    assert_eq!(owner_on_resolved.status, "RESOLVED");
    assert!(owner_on_resolved.resumed_node_ids.is_empty());

    pool.close().await;
    test_schema::drop(&dsn, &schema).await;
}
