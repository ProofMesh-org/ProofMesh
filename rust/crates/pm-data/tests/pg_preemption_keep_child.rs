//! Issue #1418: PostgreSQL joint regression tests for `#1107` (atomic retained
//! child via `keep_child_id` / `keep_hole`) x `#1378` (two-phase lease
//! preemption and cross-node `lease_started_at` continuity).

use pm_data::{DataError, NodeWriteRepository, PgPoolConfig, PgPoolHandle, PgRepositories};
use pm_domain::{
    ChildNodeSpec, ClaimNodeRequest, CommitDecompositionRequest, CommitVerifiedProofRequest,
    RequestPreemption, SaveCheckpointRequest,
};
use std::time::Duration;

#[path = "common/test_schema.rs"]
mod test_schema;

const LOCK_WAIT_TIMEOUT: Duration = Duration::from_secs(15);

async fn setup(prefix: &str) -> Option<(String, String, PgPoolHandle, PgRepositories)> {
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
    let repo = PgRepositories::new(pool.clone()).with_lease_reclaim_cooldown(300);
    Some((dsn, schema, pool, repo))
}

async fn teardown(dsn: String, schema: String, pool: PgPoolHandle) {
    pool.close().await;
    test_schema::drop(&dsn, &schema).await;
}

/// Observe the real PostgreSQL lock queue via `pg_blocking_pids()` so concurrent
/// tests deterministically exercise both lock-acquisition orders.
async fn wait_for_blocked(holder: &mut sqlx::PgConnection, blocker: Option<i32>) -> i32 {
    tokio::time::timeout(LOCK_WAIT_TIMEOUT, async {
        loop {
            let waiting = sqlx::query_scalar(
                "SELECT pid FROM pg_locks WHERE NOT granted
                 AND COALESCE($1, pg_backend_pid()) = ANY(pg_blocking_pids(pid))",
            )
            .bind(blocker)
            .fetch_optional(&mut *holder)
            .await
            .unwrap();
            if let Some(pid) = waiting {
                return pid;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("expected a blocked PostgreSQL transaction")
}

async fn seed_task_and_nodes(pool: &PgPoolHandle, node_ids: &[&str]) {
    sqlx::query(
        "INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,owner_planner)
         VALUES ('t-joint','Demo.Joint','True','[]','lean','owner')",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    for node_id in node_ids {
        sqlx::query(
            "INSERT INTO nodes(task_id,node_id,status,statement,imports,difficulty)
             VALUES ('t-joint',$1,'OPEN','2 + 2 = 4','[]','normal')",
        )
        .bind(node_id)
        .execute(pool.pool())
        .await
        .unwrap();
    }
}

fn claim_req(node_id: &str, member: &str, agent: &str, now: f64) -> ClaimNodeRequest {
    ClaimNodeRequest {
        node_id: node_id.into(),
        agent_id: agent.into(),
        member_key: member.into(),
        model_id: "gpt-6-astra".into(),
        model_family: "openai".into(),
        harness: "codex".into(),
        harness_version: "1".into(),
        lease_ttl_seconds: 20_000.,
        initial_activity_ttl_seconds: 0.,
        now,
        allowed_tiers: vec!["C".into(), "B".into(), "A".into(), "S".into()],
        ..Default::default()
    }
}

fn challenger_req(node_id: &str, member: &str, agent: &str, now: f64) -> ClaimNodeRequest {
    ClaimNodeRequest {
        model_id: "gpt-6-luna".into(),
        model_family: "anthropic".into(),
        harness: "claude".into(),
        harness_version: "2".into(),
        allowed_tiers: vec!["C".into(), "B".into(), "A".into(), "S".into()],
        max_active_leases_per_member: Some(4),
        lease_ttl_seconds: 1800.,
        initial_activity_ttl_seconds: 600.,
        ..claim_req(node_id, member, agent, now)
    }
}

fn preempt_req(node_id: &str, member: &str, agent: &str, now: f64) -> RequestPreemption {
    RequestPreemption {
        claim: challenger_req(node_id, member, agent, now),
        hold_threshold_seconds: 3600.,
        grace_seconds: 100.,
        claim_window_seconds: 100.,
    }
}

fn child_spec(node_id: &str, statement: &str, depends_on: &[&str]) -> ChildNodeSpec {
    ChildNodeSpec {
        node_id: node_id.into(),
        hole_name: Some(format!("h_{node_id}")),
        statement: statement.into(),
        imports: vec![],
        depends_on: depends_on.iter().map(|s| (*s).into()).collect(),
        difficulty: "normal".into(),
        ..Default::default()
    }
}

struct DecompSpec<'a> {
    operation: &'a str,
    parent: &'a str,
    member: &'a str,
    agent: &'a str,
    lease_epoch: i32,
    children: Vec<ChildNodeSpec>,
    shared: Vec<String>,
    keep_child_id: Option<&'a str>,
    keep_fallback: &'a str,
    now: f64,
}

fn decomp_req(spec: DecompSpec<'_>) -> CommitDecompositionRequest {
    CommitDecompositionRequest {
        operation: spec.operation.into(),
        parent_node_id: spec.parent.into(),
        agent_id: spec.agent.into(),
        member_key: spec.member.into(),
        lease_epoch: Some(spec.lease_epoch),
        expected_version: Some(1),
        glue_proof: "by trivial".into(),
        glue_helpers: String::new(),
        parent_imports: vec![],
        children: spec.children,
        shared_child_ids: spec.shared,
        keep_child_id: spec.keep_child_id.map(str::to_string),
        keep_fallback: spec.keep_fallback.into(),
        allowed_tiers: vec!["C".into(), "B".into(), "A".into(), "S".into()],
        max_active_leases_per_member: Some(4),
        lease_ttl_seconds: 1800.,
        initial_activity_ttl_seconds: 600.,
        now: spec.now,
        ..Default::default()
    }
}

#[tokio::test]
async fn single_child_keep_inherits_hold_clock_transitively_and_keeps_session_independent() {
    let Some((dsn, schema, pool, repo)) = setup("pm_joint_inherit").await else {
        return;
    };
    seed_task_and_nodes(&pool, &["p", "p-sh-v", "sh-v", "p-sh-o", "sh-o"]).await;
    sqlx::query("UPDATE nodes SET status='VERIFIED', statement='5 + 5 = 10' WHERE node_id='sh-v'")
        .execute(pool.pool())
        .await
        .unwrap();
    sqlx::query("UPDATE nodes SET statement='6 + 6 = 12' WHERE node_id='sh-o'")
        .execute(pool.pool())
        .await
        .unwrap();

    // 1. Deterministic timeline: Ada holds `p` from t=100 (with an explicit parent
    // session_deadline_at to verify it is NOT leaked onto the child). Bob requests
    // preemption at t=3700; Ada decomposes `p -> [q]` keeping `q` at t=3720.
    let p_lease = repo
        .claim_node(&claim_req("p", "Ada", "Ada:1", 100.), &|_| false)
        .await
        .unwrap();
    sqlx::query("UPDATE nodes SET session_deadline_at = 9999.0 WHERE node_id='p'")
        .execute(pool.pool())
        .await
        .unwrap();
    repo.request_preemption(&preempt_req("p", "Bob", "Bob:1", 3700.), &|_| false)
        .await
        .unwrap();
    let d1 = repo
        .commit_decomposition(&decomp_req(DecompSpec {
            operation: "submit_skeleton",
            parent: "p",
            member: "Ada",
            agent: "Ada:1",
            lease_epoch: p_lease.lease_epoch,
            children: vec![child_spec("q", "3 + 4 = 7", &[])],
            shared: vec![],
            keep_child_id: Some("q"),
            keep_fallback: "rollback",
            now: 3720.,
        }))
        .await
        .unwrap();
    assert_eq!(d1.status, "DECOMPOSED");
    let q_lease = d1.kept_claim.expect("sole child q should be kept");
    assert_eq!(q_lease.node_id, "q");

    // Parent's old preemption request invalidates cleanly when Bob attempts execution.
    assert!(matches!(
        repo.execute_preemption(&challenger_req("p", "Bob", "Bob:1", 3800.), &|_| false).await,
        Err(DataError::Conflict(msg)) if msg.contains("DECOMPOSED")
    ));
    let old_req_status: String =
        sqlx::query_scalar("SELECT status FROM lease_preemption_requests WHERE node_id='p'")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(old_req_status, "INVALIDATED");

    // Exact timestamp & field isolation: only `lease_started_at` is inherited;
    // session start, initial activity deadline, lease expiry, cooldown, and
    // session_deadline_at remain strictly independent.
    let (
        q_started,
        q_expires,
        q_init_deadline,
        q_sess_started,
        q_cd_member,
        q_cd_started,
        q_sess_deadline,
    ): (f64, f64, f64, f64, Option<String>, Option<f64>, Option<f64>) = sqlx::query_as(
        "SELECT n.lease_started_at, n.lease_expires_at, n.initial_activity_deadline_at,
                s.started_at, n.lease_cooldown_member_key, n.lease_cooldown_started_at,
                n.session_deadline_at
         FROM nodes n JOIN contribution_sessions s USING(node_id, lease_epoch)
         WHERE n.node_id='q' AND s.outcome='ACTIVE'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(q_started, 100.0);
    assert!(q_sess_started >= 3720.0);
    assert_eq!(q_expires, q_sess_started + 600.0);
    assert_eq!(q_init_deadline, q_expires);
    assert!(q_cd_member.is_none());
    assert!(q_cd_started.is_none());
    assert!(q_sess_deadline.is_none());

    // Because `q` inherited `lease_started_at=100`, Bob can immediately request preemption on `q`.
    let q_preempt = repo
        .request_preemption(&preempt_req("q", "Bob", "Bob:1", 3801.), &|_| false)
        .await
        .unwrap();
    assert_eq!(q_preempt.node_id, "q");
    assert_eq!(q_preempt.status, "PENDING");

    // Transitive second hop: Ada decomposes `q -> [r]` keeping `r`; `r` still inherits t=100.
    let d2 = repo
        .commit_decomposition(&decomp_req(DecompSpec {
            operation: "submit_skeleton",
            parent: "q",
            member: "Ada",
            agent: "Ada:1",
            lease_epoch: q_lease.lease_epoch,
            children: vec![child_spec("r", "∀ n : Nat, n + 7 = 7 + n", &[])],
            shared: vec![],
            keep_child_id: Some("r"),
            keep_fallback: "rollback",
            now: 3820.,
        }))
        .await
        .unwrap();
    assert_eq!(d2.kept_claim.as_ref().unwrap().node_id, "r");
    let (r_started, r_sess_started): (f64, f64) = sqlx::query_as(
        "SELECT n.lease_started_at, s.started_at
         FROM nodes n JOIN contribution_sessions s USING(node_id, lease_epoch)
         WHERE n.node_id='r' AND s.outcome='ACTIVE'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(r_started, 100.0);
    assert!(r_sess_started >= 3820.0);

    // 2. Verified shared child + 1 new child => still sole unresolved obligation => inherits t=100.
    let sv_lease = repo
        .claim_node(&claim_req("p-sh-v", "Ada", "Ada:2", 100.), &|_| false)
        .await
        .unwrap();
    repo.commit_decomposition(&decomp_req(DecompSpec {
        operation: "submit_refinement",
        parent: "p-sh-v",
        member: "Ada",
        agent: "Ada:2",
        lease_epoch: sv_lease.lease_epoch,
        children: vec![child_spec("q-sh-v", "8 + 1 = 9", &[])],
        shared: vec!["sh-v".into()],
        keep_child_id: Some("q-sh-v"),
        keep_fallback: "rollback",
        now: 3720.,
    }))
    .await
    .unwrap();
    let q_sh_v_started: f64 =
        sqlx::query_scalar("SELECT lease_started_at FROM nodes WHERE node_id='q-sh-v'")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(q_sh_v_started, 100.0);

    // 3. Unresolved OPEN shared child + 1 new child => >=2 unresolved obligations => fresh clock.
    let so_lease = repo
        .claim_node(&claim_req("p-sh-o", "Ada", "Ada:3", 100.), &|_| false)
        .await
        .unwrap();
    repo.commit_decomposition(&decomp_req(DecompSpec {
        operation: "submit_refinement",
        parent: "p-sh-o",
        member: "Ada",
        agent: "Ada:3",
        lease_epoch: so_lease.lease_epoch,
        children: vec![child_spec("q-sh-o", "9 + 1 = 10", &[])],
        shared: vec!["sh-o".into()],
        keep_child_id: Some("q-sh-o"),
        keep_fallback: "rollback",
        now: 3720.,
    }))
    .await
    .unwrap();
    let (q_sh_o_started, q_sh_o_sess_started): (f64, f64) = sqlx::query_as(
        "SELECT n.lease_started_at, s.started_at
         FROM nodes n JOIN contribution_sessions s USING(node_id, lease_epoch)
         WHERE n.node_id='q-sh-o' AND s.outcome='ACTIVE'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(q_sh_o_started, q_sh_o_sess_started);
    assert!(q_sh_o_started >= 3720.0);

    teardown(dsn, schema, pool).await;
}

#[tokio::test]
async fn concurrent_preemption_request_and_keep_decomposition_serialize_both_orders() {
    let Some((dsn, schema, pool, repo)) = setup("pm_joint_req_race").await else {
        return;
    };
    seed_task_and_nodes(&pool, &["p-req-first", "p-dec-first"]).await;

    // Order A: `request_preemption` locks `p-req-first` first and waits on `tasks FOR SHARE`;
    // `commit_decomposition` queues behind it on `p-req-first` (observed via `pg_blocking_pids`).
    let lease_a = repo
        .claim_node(&claim_req("p-req-first", "Ada", "Ada:1", 100.), &|_| false)
        .await
        .unwrap();
    let mut holder = pool.begin_read_write().await.unwrap();
    sqlx::query("SELECT 1 FROM tasks WHERE task_id='t-joint' FOR UPDATE")
        .execute(&mut *holder)
        .await
        .unwrap();
    let req_a_arg = preempt_req("p-req-first", "Bob", "Bob:1", 3700.);
    let dec_a_arg = decomp_req(DecompSpec {
        operation: "submit_skeleton",
        parent: "p-req-first",
        member: "Ada",
        agent: "Ada:1",
        lease_epoch: lease_a.lease_epoch,
        children: vec![child_spec("q-req-first", "10 + 1 = 11", &[])],
        shared: vec![],
        keep_child_id: Some("q-req-first"),
        keep_fallback: "rollback",
        now: 3705.,
    });
    let req_first = repo.request_preemption(&req_a_arg, &|_| false);
    let dec_second = async {
        let req_pid = wait_for_blocked(&mut holder, None).await;
        let release = async {
            wait_for_blocked(&mut holder, Some(req_pid)).await;
            holder.commit().await.unwrap();
        };
        let (dec_res, ()) = tokio::join!(repo.commit_decomposition(&dec_a_arg), release);
        dec_res
    };
    let (preempt_res, decomp_res) = tokio::time::timeout(LOCK_WAIT_TIMEOUT, async {
        tokio::join!(req_first, dec_second)
    })
    .await
    .expect("order A request_preemption x commit_decomposition must not deadlock");
    assert_eq!(preempt_res.unwrap().status, "PENDING");
    assert_eq!(
        decomp_res.unwrap().kept_claim.as_ref().unwrap().node_id,
        "q-req-first"
    );
    // Monotonic timeline: Bob executes on parent at 3800 -> INVALIDATED, then requests on child at 3801.
    assert!(matches!(
        repo.execute_preemption(&challenger_req("p-req-first", "Bob", "Bob:1", 3800.), &|_| false)
            .await,
        Err(DataError::Conflict(msg)) if msg.contains("DECOMPOSED")
    ));
    let st_a: String = sqlx::query_scalar(
        "SELECT status FROM lease_preemption_requests WHERE node_id='p-req-first'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(st_a, "INVALIDATED");
    let q_a_started: f64 =
        sqlx::query_scalar("SELECT lease_started_at FROM nodes WHERE node_id='q-req-first'")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(q_a_started, 100.0);
    repo.request_preemption(&preempt_req("q-req-first", "Bob", "Bob:1", 3801.), &|_| {
        false
    })
    .await
    .unwrap();

    // Order B: `commit_decomposition` locks `p-dec-first` first and waits on `tasks FOR UPDATE`;
    // `request_preemption` queues behind it on `p-dec-first` and observes DECOMPOSED after commit.
    let lease_b = repo
        .claim_node(&claim_req("p-dec-first", "Ada", "Ada:2", 100.), &|_| false)
        .await
        .unwrap();
    let mut holder = pool.begin_read_write().await.unwrap();
    sqlx::query("SELECT 1 FROM tasks WHERE task_id='t-joint' FOR UPDATE")
        .execute(&mut *holder)
        .await
        .unwrap();
    let dec_b_arg = decomp_req(DecompSpec {
        operation: "submit_skeleton",
        parent: "p-dec-first",
        member: "Ada",
        agent: "Ada:2",
        lease_epoch: lease_b.lease_epoch,
        children: vec![child_spec("q-dec-first", "11 + 1 = 12", &[])],
        shared: vec![],
        keep_child_id: Some("q-dec-first"),
        keep_fallback: "rollback",
        now: 3705.,
    });
    let req_b_arg = preempt_req("p-dec-first", "Bob", "Bob:2", 3705.);
    let dec_first = repo.commit_decomposition(&dec_b_arg);
    let req_second = async {
        let dec_pid = wait_for_blocked(&mut holder, None).await;
        let release = async {
            wait_for_blocked(&mut holder, Some(dec_pid)).await;
            holder.commit().await.unwrap();
        };
        let (req_res, ()) = tokio::join!(repo.request_preemption(&req_b_arg, &|_| false), release);
        req_res
    };
    let (decomp_b, preempt_b) = tokio::time::timeout(LOCK_WAIT_TIMEOUT, async {
        tokio::join!(dec_first, req_second)
    })
    .await
    .expect("order B commit_decomposition x request_preemption must not deadlock");
    assert_eq!(
        decomp_b.unwrap().kept_claim.as_ref().unwrap().node_id,
        "q-dec-first"
    );
    assert!(matches!(
        preempt_b,
        Err(DataError::Conflict(msg)) if msg.contains("DECOMPOSED")
    ));
    let q_b_started: f64 =
        sqlx::query_scalar("SELECT lease_started_at FROM nodes WHERE node_id='q-dec-first'")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(q_b_started, 100.0);
    repo.request_preemption(&preempt_req("q-dec-first", "Bob", "Bob:2", 3710.), &|_| {
        false
    })
    .await
    .unwrap();

    teardown(dsn, schema, pool).await;
}

#[tokio::test]
async fn concurrent_preemption_execution_and_decomposition_enforce_both_single_winner_orders() {
    let Some((dsn, schema, pool, repo)) = setup("pm_joint_exec_race").await else {
        return;
    };
    seed_task_and_nodes(&pool, &["p-exec-wins", "p-dec-wins"]).await;

    // Order A: `execute_preemption` locks `p-exec-wins` first and blocks on `tasks`;
    // `commit_decomposition` queues behind it on `p-exec-wins` and must fail with stale lease.
    let lease_a = repo
        .claim_node(&claim_req("p-exec-wins", "Ada", "Ada:1", 100.), &|_| false)
        .await
        .unwrap();
    repo.request_preemption(&preempt_req("p-exec-wins", "Bob", "Bob:1", 3700.), &|_| {
        false
    })
    .await
    .unwrap();
    let mut holder = pool.begin_read_write().await.unwrap();
    sqlx::query("SELECT 1 FROM tasks WHERE task_id='t-joint' FOR UPDATE")
        .execute(&mut *holder)
        .await
        .unwrap();
    let exec_a_arg = challenger_req("p-exec-wins", "Bob", "Bob:1", 3800.);
    let dec_a_arg = decomp_req(DecompSpec {
        operation: "submit_skeleton",
        parent: "p-exec-wins",
        member: "Ada",
        agent: "Ada:1",
        lease_epoch: lease_a.lease_epoch,
        children: vec![child_spec("q-exec-wins", "12 + 1 = 13", &[])],
        shared: vec![],
        keep_child_id: Some("q-exec-wins"),
        keep_fallback: "rollback",
        now: 3800.,
    });
    let exec_first = repo.execute_preemption(&exec_a_arg, &|_| false);
    let dec_second = async {
        let exec_pid = wait_for_blocked(&mut holder, None).await;
        let release = async {
            wait_for_blocked(&mut holder, Some(exec_pid)).await;
            holder.commit().await.unwrap();
        };
        let (dec_res, ()) = tokio::join!(repo.commit_decomposition(&dec_a_arg), release);
        dec_res
    };
    let (exec_res, dec_res) = tokio::time::timeout(LOCK_WAIT_TIMEOUT, async {
        tokio::join!(exec_first, dec_second)
    })
    .await
    .expect("order A execute_preemption x commit_decomposition must not deadlock");
    let moved = exec_res.expect("execute_preemption must win when holding node lock first");
    assert_eq!(moved.status, "EXECUTED");
    assert_eq!(moved.new_lease_epoch, Some(2));
    assert!(matches!(
        dec_res,
        Err(DataError::Conflict(msg)) if msg.contains("stale, expired, or mismatched lease")
    ));
    let (p_status, p_holder, p_epoch, q_exists, ada_sess, bob_sess): (
        String,
        Option<String>,
        i32,
        bool,
        String,
        String,
    ) = sqlx::query_as(
        "SELECT n.status, n.claimed_by, n.lease_epoch,
                EXISTS(SELECT 1 FROM nodes WHERE node_id='q-exec-wins'),
                (SELECT outcome FROM contribution_sessions WHERE node_id='p-exec-wins' AND lease_epoch=1),
                (SELECT outcome FROM contribution_sessions WHERE node_id='p-exec-wins' AND lease_epoch=2)
         FROM nodes n WHERE n.node_id='p-exec-wins'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(p_status, "LEASED");
    assert_eq!(p_holder.as_deref(), Some("Bob:1"));
    assert_eq!(p_epoch, 2);
    assert!(!q_exists);
    assert_eq!(ada_sess, "PREEMPTED");
    assert_eq!(bob_sess, "ACTIVE");

    // Order B: `commit_decomposition` locks `p-dec-wins` first and blocks on `tasks`;
    // `execute_preemption` queues behind it on `p-dec-wins` and must observe DECOMPOSED -> INVALIDATED.
    let lease_b = repo
        .claim_node(&claim_req("p-dec-wins", "Ada", "Ada:2", 100.), &|_| false)
        .await
        .unwrap();
    repo.request_preemption(&preempt_req("p-dec-wins", "Bob", "Bob:2", 3700.), &|_| {
        false
    })
    .await
    .unwrap();
    let mut holder = pool.begin_read_write().await.unwrap();
    sqlx::query("SELECT 1 FROM tasks WHERE task_id='t-joint' FOR UPDATE")
        .execute(&mut *holder)
        .await
        .unwrap();
    let dec_b_arg = decomp_req(DecompSpec {
        operation: "submit_skeleton",
        parent: "p-dec-wins",
        member: "Ada",
        agent: "Ada:2",
        lease_epoch: lease_b.lease_epoch,
        children: vec![child_spec("q-dec-wins", "13 + 1 = 14", &[])],
        shared: vec![],
        keep_child_id: Some("q-dec-wins"),
        keep_fallback: "rollback",
        now: 3800.,
    });
    let exec_b_arg = challenger_req("p-dec-wins", "Bob", "Bob:2", 3800.);
    let dec_first = repo.commit_decomposition(&dec_b_arg);
    let exec_second = async {
        let dec_pid = wait_for_blocked(&mut holder, None).await;
        let release = async {
            wait_for_blocked(&mut holder, Some(dec_pid)).await;
            holder.commit().await.unwrap();
        };
        let (exec_res, ()) =
            tokio::join!(repo.execute_preemption(&exec_b_arg, &|_| false), release);
        exec_res
    };
    let (dec_b, exec_b) = tokio::time::timeout(LOCK_WAIT_TIMEOUT, async {
        tokio::join!(dec_first, exec_second)
    })
    .await
    .expect("order B commit_decomposition x execute_preemption must not deadlock");
    assert_eq!(
        dec_b.unwrap().kept_claim.as_ref().unwrap().node_id,
        "q-dec-wins"
    );
    assert!(matches!(
        exec_b,
        Err(DataError::Conflict(msg)) if msg.contains("DECOMPOSED")
    ));
    let (p_b_status, req_b_status, q_b_started, q_b_sess_started, p_b_sess): (
        String,
        String,
        f64,
        f64,
        String,
    ) = sqlx::query_as(
        "SELECT p.status,
                (SELECT status FROM lease_preemption_requests WHERE node_id='p-dec-wins'),
                q.lease_started_at,
                qs.started_at,
                ps.outcome
         FROM nodes p
         JOIN nodes q ON q.node_id='q-dec-wins'
         JOIN contribution_sessions qs ON qs.node_id='q-dec-wins' AND qs.outcome='ACTIVE'
         JOIN contribution_sessions ps ON ps.node_id='p-dec-wins' AND ps.lease_epoch=1
         WHERE p.node_id='p-dec-wins'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(p_b_status, "DECOMPOSED");
    assert_eq!(req_b_status, "INVALIDATED");
    assert_eq!(q_b_started, 100.0);
    assert!(q_b_sess_started >= 3800.0);
    assert_eq!(p_b_sess, "DECOMPOSED");

    teardown(dsn, schema, pool).await;
}

#[tokio::test]
async fn multi_child_keep_starts_fresh_hold_clock_and_protects_solved_child_submission() {
    let Some((dsn, schema, pool, repo)) = setup("pm_joint_multi").await else {
        return;
    };
    seed_task_and_nodes(&pool, &["p-multi"]).await;
    let p_lease = repo
        .claim_node(&claim_req("p-multi", "Ada", "Ada:1", 100.), &|_| false)
        .await
        .unwrap();
    repo.request_preemption(&preempt_req("p-multi", "Bob", "Bob:1", 3700.), &|_| false)
        .await
        .unwrap();

    // Ada decomposes into two unresolved new children and retains `c-solved` (#869 workflow).
    let out = repo
        .commit_decomposition(&decomp_req(DecompSpec {
            operation: "submit_refinement",
            parent: "p-multi",
            member: "Ada",
            agent: "Ada:1",
            lease_epoch: p_lease.lease_epoch,
            children: vec![
                child_spec("c-solved", "∀ x : Nat, x + 0 = x", &[]),
                child_spec("c-open", "∀ x : Nat, 0 + x = x", &[]),
            ],
            shared: vec![],
            keep_child_id: Some("c-solved"),
            keep_fallback: "rollback",
            now: 3720.,
        }))
        .await
        .unwrap();
    let kept = out.kept_claim.expect("c-solved should be kept");
    assert_eq!(kept.node_id, "c-solved");
    let (started, sess_started): (f64, f64) = sqlx::query_as(
        "SELECT n.lease_started_at, s.started_at
         FROM nodes n JOIN contribution_sessions s USING(node_id, lease_epoch)
         WHERE n.node_id='c-solved' AND s.outcome='ACTIVE'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(started, sess_started);
    assert!(
        started >= 3720.0,
        "multi-child keep must get fresh hold clock, got {started}"
    );
    assert!(matches!(
        repo.request_preemption(&preempt_req("c-solved", "Bob", "Bob:1", 3721.), &|_| false)
            .await,
        Err(DataError::Conflict(msg)) if msg.contains("threshold")
    ));

    // Ada immediately commits her locally completed proof for `c-solved`.
    let verified = repo
        .commit_verified_proof(&CommitVerifiedProofRequest {
            node_id: "c-solved".into(),
            agent_id: "Ada:1".into(),
            member_key: "Ada".into(),
            lease_epoch: kept.lease_epoch,
            expected_version: 1,
            proof_body: "by trivial".into(),
            helpers: String::new(),
            imports: vec![],
            now: 3722.,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(verified.status, "VERIFIED");

    teardown(dsn, schema, pool).await;
}

#[tokio::test]
async fn unready_dependency_preserves_rollback_and_skeleton_open_fallback_under_preemption() {
    let Some((dsn, schema, pool, repo)) = setup("pm_joint_deps").await else {
        return;
    };
    seed_task_and_nodes(&pool, &["dep-open", "p-rb", "p-open"]).await;
    sqlx::query("UPDATE nodes SET depends_on='[\"dep-open\"]' WHERE node_id IN ('p-rb','p-open')")
        .execute(pool.pool())
        .await
        .unwrap();
    sqlx::query(
        "UPDATE nodes SET status='VERIFIED', statement='14 + 1 = 15' WHERE node_id='dep-open'",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let rb_lease = repo
        .claim_node(&claim_req("p-rb", "Ada", "Ada:1", 100.), &|_| false)
        .await
        .unwrap();
    let open_lease = repo
        .claim_node(&claim_req("p-open", "Ada", "Ada:2", 100.), &|_| false)
        .await
        .unwrap();
    repo.request_preemption(&preempt_req("p-rb", "Bob", "Bob:1", 3700.), &|_| false)
        .await
        .unwrap();
    repo.request_preemption(&preempt_req("p-open", "Bob", "Bob:2", 3700.), &|_| false)
        .await
        .unwrap();

    sqlx::query("UPDATE nodes SET status='OPEN' WHERE node_id='dep-open'")
        .execute(pool.pool())
        .await
        .unwrap();

    // 1. Refinement with keep_fallback="rollback" rolls back; parent keeps lease_started_at=100
    // and Bob's PENDING preemption remains intact.
    let err = repo
        .commit_decomposition(&decomp_req(DecompSpec {
            operation: "submit_refinement",
            parent: "p-rb",
            member: "Ada",
            agent: "Ada:1",
            lease_epoch: rb_lease.lease_epoch,
            children: vec![child_spec("q-rb", "15 + 1 = 16", &["dep-open"])],
            shared: vec![],
            keep_child_id: Some("q-rb"),
            keep_fallback: "rollback",
            now: 3720.,
        }))
        .await
        .unwrap_err();
    assert!(
        matches!(&err, DataError::Conflict(msg) if msg.contains("DEPENDENCIES_NOT_READY")),
        "{err:?}"
    );
    let (rb_status, rb_started): (String, f64) =
        sqlx::query_as("SELECT status, lease_started_at FROM nodes WHERE node_id='p-rb'")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(rb_status, "LEASED");
    assert_eq!(rb_started, 100.0);

    // 2. Skeleton with keep_fallback="open" commits DECOMPOSED, leaves child OPEN with NULL hold clock.
    let open_out = repo
        .commit_decomposition(&decomp_req(DecompSpec {
            operation: "submit_skeleton",
            parent: "p-open",
            member: "Ada",
            agent: "Ada:2",
            lease_epoch: open_lease.lease_epoch,
            children: vec![child_spec("q-open", "16 + 1 = 17", &["dep-open"])],
            shared: vec![],
            keep_child_id: Some("q-open"),
            keep_fallback: "open",
            now: 3720.,
        }))
        .await
        .unwrap();
    assert_eq!(open_out.status, "DECOMPOSED");
    assert!(open_out.kept_claim.is_none());
    assert_eq!(open_out.keep_status.as_deref(), Some("OPEN"));
    assert_eq!(
        open_out.keep_reason.as_deref(),
        Some("DEPENDENCIES_NOT_READY")
    );
    let (q_status, q_started): (String, Option<f64>) =
        sqlx::query_as("SELECT status, lease_started_at FROM nodes WHERE node_id='q-open'")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(q_status, "OPEN");
    assert!(q_started.is_none());

    // Once dep-open becomes VERIFIED again, Bob's untouched preemption on p-rb succeeds cleanly,
    // while Bob's preemption on p-open invalidates because p-open is DECOMPOSED.
    sqlx::query("UPDATE nodes SET status='VERIFIED' WHERE node_id='dep-open'")
        .execute(pool.pool())
        .await
        .unwrap();
    let moved = repo
        .execute_preemption(&challenger_req("p-rb", "Bob", "Bob:1", 3800.), &|_| false)
        .await
        .unwrap();
    assert_eq!(moved.status, "EXECUTED");
    assert!(matches!(
        repo.execute_preemption(&challenger_req("p-open", "Bob", "Bob:2", 3800.), &|_| false).await,
        Err(DataError::Conflict(msg)) if msg.contains("DECOMPOSED")
    ));

    teardown(dsn, schema, pool).await;
}

#[tokio::test]
async fn expired_preemption_and_active_window_epoch_changes_isolate_hold_clocks() {
    let Some((dsn, schema, pool, repo)) = setup("pm_joint_epoch").await else {
        return;
    };
    seed_task_and_nodes(&pool, &["p-exp", "p-ep", "p-same"]).await;

    // 1. Expired preemption window prefers EXPIRED even after parent decomposed.
    let p_exp = repo
        .claim_node(&claim_req("p-exp", "Ada", "Ada:1", 100.), &|_| false)
        .await
        .unwrap();
    repo.request_preemption(&preempt_req("p-exp", "Bob", "Bob:1", 3700.), &|_| false)
        .await
        .unwrap();
    repo.commit_decomposition(&decomp_req(DecompSpec {
        operation: "submit_skeleton",
        parent: "p-exp",
        member: "Ada",
        agent: "Ada:1",
        lease_epoch: p_exp.lease_epoch,
        children: vec![child_spec("q-exp", "17 + 1 = 18", &[])],
        shared: vec![],
        keep_child_id: Some("q-exp"),
        keep_fallback: "rollback",
        now: 3720.,
    }))
    .await
    .unwrap();
    assert!(matches!(
        repo.execute_preemption(&challenger_req("p-exp", "Bob", "Bob:1", 3901.), &|_| false).await,
        Err(DataError::Conflict(msg)) if msg.contains("expired")
    ));
    let exp_status: String =
        sqlx::query_scalar("SELECT status FROM lease_preemption_requests WHERE node_id='p-exp'")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(exp_status, "EXPIRED");

    // 2. Active-window cross-member epoch change: Ada holds p-ep from t=100, Bob requests at
    // t=3700 (grace=3800, claim_until=3900), Ada releases at t=3710, Cara claims epoch 2 at
    // t=3750 (still inside Bob's active window!). Bob's execution at t=3800 must INVALIDATE
    // (not EXPIRE) without touching Cara's epoch-2 lease or session; Cara's subsequent keep
    // at t=3810 inherits 3750 (not Ada's stale 100).
    let ada_lease = repo
        .claim_node(&claim_req("p-ep", "Ada", "Ada:2", 100.), &|_| false)
        .await
        .unwrap();
    repo.request_preemption(&preempt_req("p-ep", "Bob", "Bob:2", 3700.), &|_| false)
        .await
        .unwrap();
    repo.save_checkpoint(&SaveCheckpointRequest {
        node_id: "p-ep".into(),
        agent_id: "Ada:2".into(),
        member_key: "Ada".into(),
        lease_epoch: Some(ada_lease.lease_epoch),
        release: true,
        now: 3710.,
        ..Default::default()
    })
    .await
    .unwrap();
    let cara_lease = repo
        .claim_node(&claim_req("p-ep", "Cara", "Cara:1", 3750.), &|_| false)
        .await
        .unwrap();
    assert_eq!(cara_lease.lease_epoch, 2);

    assert!(matches!(
        repo.execute_preemption(&challenger_req("p-ep", "Bob", "Bob:2", 3800.), &|_| false).await,
        Err(DataError::Conflict(msg)) if msg.contains("original lease changed or ended")
    ));
    let (ep_req_status, ep_holder, ep_epoch, ep_sess): (String, String, i32, String) =
        sqlx::query_as(
            "SELECT r.status, n.claimed_by, n.lease_epoch, s.outcome
             FROM lease_preemption_requests r
             JOIN nodes n ON n.node_id = r.node_id
             JOIN contribution_sessions s ON s.node_id = n.node_id AND s.lease_epoch = n.lease_epoch
             WHERE r.node_id='p-ep'",
        )
        .fetch_one(pool.pool())
        .await
        .unwrap();
    assert_eq!(ep_req_status, "INVALIDATED");
    assert_eq!(ep_holder, "Cara:1");
    assert_eq!(ep_epoch, 2);
    assert_eq!(ep_sess, "ACTIVE");

    let cara_decomp = repo
        .commit_decomposition(&decomp_req(DecompSpec {
            operation: "submit_skeleton",
            parent: "p-ep",
            member: "Cara",
            agent: "Cara:1",
            lease_epoch: cara_lease.lease_epoch,
            children: vec![child_spec("q-ep", "18 + 1 = 19", &[])],
            shared: vec![],
            keep_child_id: Some("q-ep"),
            keep_fallback: "rollback",
            now: 3810.,
        }))
        .await
        .unwrap();
    assert_eq!(cara_decomp.kept_claim.as_ref().unwrap().node_id, "q-ep");
    let q_ep_started: f64 =
        sqlx::query_scalar("SELECT lease_started_at FROM nodes WHERE node_id='q-ep'")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(q_ep_started, 3750.0);
    assert!(matches!(
        repo.request_preemption(&preempt_req("q-ep", "Bob", "Bob:2", 3820.), &|_| false).await,
        Err(DataError::Conflict(msg)) if msg.contains("threshold")
    ));

    // 3. Pure epoch-change check with the SAME member & SAME agent: Ada releases after Bob's
    // request (extended confirmation window covers 300s cooldown), Ada:3 reclaims epoch 2 at
    // t=4020, and Bob executes at t=4030 (inside [3800, 4400]) -> must INVALIDATE solely via
    // `lease_epoch` mismatch, and Ada:3's kept child inherits epoch-2's 4020 (not epoch-1's 100).
    let same_e1 = repo
        .claim_node(&claim_req("p-same", "Ada", "Ada:3", 100.), &|_| false)
        .await
        .unwrap();
    repo.request_preemption(
        &RequestPreemption {
            claim_window_seconds: 600.,
            ..preempt_req("p-same", "Bob", "Bob:3", 3700.)
        },
        &|_| false,
    )
    .await
    .unwrap();
    repo.save_checkpoint(&SaveCheckpointRequest {
        node_id: "p-same".into(),
        agent_id: "Ada:3".into(),
        member_key: "Ada".into(),
        lease_epoch: Some(same_e1.lease_epoch),
        release: true,
        now: 3710.,
        ..Default::default()
    })
    .await
    .unwrap();
    let same_e2 = repo
        .claim_node(&claim_req("p-same", "Ada", "Ada:3", 4020.), &|_| false)
        .await
        .unwrap();
    assert_eq!(same_e2.lease_epoch, 2);
    assert!(matches!(
        repo.execute_preemption(&challenger_req("p-same", "Bob", "Bob:3", 4030.), &|_| false)
            .await,
        Err(DataError::Conflict(msg)) if msg.contains("original lease changed or ended")
    ));
    let same_req_status: String =
        sqlx::query_scalar("SELECT status FROM lease_preemption_requests WHERE node_id='p-same'")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(same_req_status, "INVALIDATED");
    let same_decomp = repo
        .commit_decomposition(&decomp_req(DecompSpec {
            operation: "submit_skeleton",
            parent: "p-same",
            member: "Ada",
            agent: "Ada:3",
            lease_epoch: same_e2.lease_epoch,
            children: vec![child_spec("q-same", "19 + 1 = 20", &[])],
            shared: vec![],
            keep_child_id: Some("q-same"),
            keep_fallback: "rollback",
            now: 4040.,
        }))
        .await
        .unwrap();
    assert_eq!(same_decomp.kept_claim.as_ref().unwrap().node_id, "q-same");
    let q_same_started: f64 =
        sqlx::query_scalar("SELECT lease_started_at FROM nodes WHERE node_id='q-same'")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(q_same_started, 4020.0);

    teardown(dsn, schema, pool).await;
}

#[tokio::test]
async fn submission_id_replay_is_idempotent_and_preserves_inherited_hold_clock() {
    let Some((dsn, schema, pool, repo)) = setup("pm_joint_replay").await else {
        return;
    };
    seed_task_and_nodes(&pool, &["p-rep"]).await;
    let p_lease = repo
        .claim_node(&claim_req("p-rep", "Ada", "Ada:1", 100.), &|_| false)
        .await
        .unwrap();

    let mut req = decomp_req(DecompSpec {
        operation: "submit_skeleton",
        parent: "p-rep",
        member: "Ada",
        agent: "Ada:1",
        lease_epoch: p_lease.lease_epoch,
        children: vec![child_spec("q-rep", "20 + 1 = 21", &[])],
        shared: vec![],
        keep_child_id: Some("q-rep"),
        keep_fallback: "rollback",
        now: 3720.,
    });
    req.submission_id = Some("sub-keep-1418".into());
    req.request_digest = Some("digest-keep-1418".into());

    let first = repo.commit_decomposition(&req).await.unwrap();
    assert!(!first.replayed);
    assert_eq!(first.kept_claim.as_ref().unwrap().node_id, "q-rep");

    let mut retry = req.clone();
    retry.now = 3850.;
    let second = repo.commit_decomposition(&retry).await.unwrap();
    assert!(second.replayed);
    assert_eq!(second.kept_claim, first.kept_claim);

    let (q_epoch, q_started, sessions): (i32, f64, i64) = sqlx::query_as(
        "SELECT n.lease_epoch, n.lease_started_at,
                (SELECT count(*) FROM contribution_sessions s WHERE s.node_id='q-rep')
         FROM nodes n WHERE n.node_id='q-rep'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(q_epoch, 1);
    assert_eq!(q_started, 100.0);
    assert_eq!(sessions, 1);

    teardown(dsn, schema, pool).await;
}
