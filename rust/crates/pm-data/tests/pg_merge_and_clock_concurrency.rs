//! READ COMMITTED merge fencing and cross-replica lease admission on real PostgreSQL.
use pm_data::{
    DataError, ExternalVerifierRepository, NodeWriteRepository, PgPoolConfig, PgPoolHandle,
    PgRepositories,
};
use pm_domain::{
    ClaimCandidate, ClaimNextNodeRequest, ClaimNodeRequest, CreateExternalVerificationJobRequest,
    RenewLeaseRequest, SaveCheckpointRequest,
};
use std::time::Duration;

#[path = "common/test_schema.rs"]
mod test_schema;

async fn fixture() -> Option<(String, String, PgPoolHandle, PgRepositories)> {
    let Ok(dsn) = std::env::var("PROOFMESH_DATABASE_URL") else {
        assert_ne!(
            std::env::var("PROOFMESH_REQUIRE_PG_TEST").as_deref(),
            Ok("1")
        );
        return None;
    };
    let schema = test_schema::create_and_migrate(&dsn, "pm_merge_clock").await;
    let pool = PgPoolHandle::connect(&PgPoolConfig {
        max_connections: 2,
        ..PgPoolConfig::new(&dsn).with_schema(&schema)
    })
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,merge_version)
         VALUES ('t','Demo','True','[]','lean',1)",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let repo = PgRepositories::new(pool.clone());
    Some((dsn, schema, pool, repo))
}

fn claim(node: &str, now: f64) -> ClaimNodeRequest {
    ClaimNodeRequest {
        node_id: node.into(),
        member_key: "Ada".into(),
        agent_id: "Ada:1".into(),
        max_active_leases_per_member: Some(1),
        lease_ttl_seconds: 600.,
        now,
        ..Default::default()
    }
}

async fn db_now(pool: &PgPoolHandle) -> f64 {
    sqlx::query_scalar("SELECT extract(epoch FROM clock_timestamp())::float8")
        .fetch_one(pool.pool())
        .await
        .unwrap()
}

#[tokio::test]
async fn promotion_waits_for_recovery_before_checking_terminal_nodes() {
    let Some((dsn, schema, pool, repo)) = fixture().await else {
        return;
    };
    sqlx::query(
        "INSERT INTO nodes(task_id,node_id,statement,imports,status)
         VALUES ('t','root','True','[]','VERIFIED')",
    )
    .execute(pool.pool())
    .await
    .unwrap();

    // Hold the planner's graph replacement and reopen_task writes uncommitted.
    // A nonterminal leaf leaves merge_version unchanged until its completion.
    let mut planner = pool.begin_read_write().await.unwrap();
    sqlx::raw_sql(
        "UPDATE nodes SET status='DECOMPOSED' WHERE node_id='root';
         SELECT task_id FROM tasks WHERE task_id='t' FOR UPDATE;
         INSERT INTO nodes(task_id,node_id,parent_node_id,statement,imports)
         VALUES ('t','child','root','True','[]');
         UPDATE tasks SET status='ACTIVE', single_file_recovery=true WHERE task_id='t'",
    )
    .execute(&mut *planner)
    .await
    .unwrap();
    let commit_when_blocked = async {
        loop {
            let blocked: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT FROM pg_locks WHERE NOT granted
                 AND pg_backend_pid() = ANY(pg_blocking_pids(pid)))",
            )
            .fetch_one(&mut *planner)
            .await
            .unwrap();
            if blocked {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        planner.commit().await.unwrap();
    };
    let (promotion, ()) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(repo.promote_task_to_multi_file("t", 1), commit_when_blocked)
    })
    .await
    .expect("promotion did not wait for the planner");
    assert!(!promotion.unwrap());
    let state: (String, bool, String, i32, String) = sqlx::query_as(
        "SELECT t.status,single_file_recovery,merge_mode,merge_version,n.status
         FROM tasks t JOIN nodes n USING(task_id) WHERE node_id='child'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(
        state,
        (
            "ACTIVE".into(),
            true,
            "single_file".into(),
            1,
            "OPEN".into()
        )
    );
    let lease = repo
        .claim_node(&claim("child", db_now(&pool).await), &|_| false)
        .await
        .unwrap();
    assert_eq!(lease.node_id, "child");
    pool.close().await;
    test_schema::drop(&dsn, &schema).await;
}

fn job(operation: &str, now: f64) -> CreateExternalVerificationJobRequest {
    let draft = operation == "verify_draft";
    CreateExternalVerificationJobRequest {
        operation: operation.into(),
        job_id: format!("vj_{:032x}", if draft { 1 } else { 2 }),
        node_id: "a".into(),
        task_id: "t".into(),
        node_version: 1,
        lease_epoch: 1,
        agent_id: "Ada:1".into(),
        member_id: "Ada".into(),
        authenticated_member: Some("Ada".into()),
        instance_session: None,
        submission_id: operation.into(),
        explicit_submission: true,
        request_digest: "a".repeat(64),
        payload_json: "{}".into(),
        verifier_target: if draft { "draft" } else { "trusted" }.into(),
        verifier_request_id: format!("pending-{operation}"),
        verifier_request_json: "{}".into(),
        lease_ttl_seconds: 1200.,
        now,
    }
}

#[tokio::test]
async fn fast_claim_and_slow_extensions_observe_the_same_quota_clock() {
    let Some((dsn, schema, pool, repo)) = fixture().await else {
        return;
    };
    sqlx::raw_sql(
        "INSERT INTO nodes(task_id,node_id,statement,imports)
         VALUES ('t','a','True','[]'), ('t','b','True','[]');
         INSERT INTO prover_instances(member_id,slot,agent_id) VALUES ('Ada',1,'Ada:1')",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let now = db_now(&pool).await;
    repo.claim_node(&claim("a", now), &|_| false).await.unwrap();
    let draft = job("verify_draft", now + 1.);
    repo.reserve_external_job(&draft).await.unwrap();

    // The fast replica cannot free either gate early, even on another instance.
    let fast = now + 60.;
    sqlx::query("UPDATE nodes SET lease_expires_at=$1 WHERE node_id='a'")
        .bind(now + 30.)
        .execute(pool.pool())
        .await
        .unwrap();
    assert!(
        matches!(repo.claim_node(&claim("b", fast), &|_| false).await,
        Err(DataError::Conflict(msg)) if msg.contains("INSTANCE_BUSY"))
    );
    let next = ClaimNextNodeRequest {
        candidates: vec![ClaimCandidate {
            node_id: "b".into(),
            version: 1,
        }],
        agent_id: "Ada:2".into(),
        member_key: "Ada".into(),
        max_active_leases_per_member: Some(1),
        lease_ttl_seconds: 600.,
        now: fast,
        ..Default::default()
    };
    assert!(matches!(repo.claim_next_node(&next).await,
        Err(DataError::Conflict(msg)) if msg.contains("LEASE_LIMIT_REACHED")));

    // Move only the deadline, leaving A's holder, epoch and pending job intact.
    let expired = now - 1.;
    sqlx::query("UPDATE nodes SET lease_expires_at=$1 WHERE node_id='a'")
        .bind(expired)
        .execute(pool.pool())
        .await
        .unwrap();
    repo.claim_node(&claim("b", fast), &|_| false)
        .await
        .unwrap();
    let slow = now - 30.;
    // The remote acceptance must persist, without crediting or reviving A.
    repo.attach_external_job_request(&draft.job_id, "accepted", "{}", slow)
        .await
        .unwrap()
        .unwrap();
    let (expiry, started, activity): (f64, f64, f64) = sqlx::query_as(
        "SELECT lease_expires_at,started_at,last_activity_at FROM nodes
         JOIN contribution_sessions USING(node_id,lease_epoch) WHERE node_id='a'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!((expiry, activity), (expired, started));
    let renew = RenewLeaseRequest {
        node_id: "a".into(),
        agent_id: "Ada:1".into(),
        lease_epoch: Some(1),
        lease_ttl_seconds: 1200.,
        now: slow,
        ..Default::default()
    };
    assert!(matches!(
        repo.renew_lease(&renew).await,
        Err(DataError::Conflict(_))
    ));
    let save = SaveCheckpointRequest {
        node_id: "a".into(),
        agent_id: "Ada:1".into(),
        member_key: "Ada".into(),
        lease_epoch: Some(1),
        checkpoint_code: "by trivial".into(),
        now: slow,
        ..Default::default()
    };
    assert!(matches!(
        repo.save_checkpoint(&save).await,
        Err(DataError::Conflict(_))
    ));
    assert!(
        matches!(repo.reserve_external_job(&job("submit_proof", slow)).await,
        Err(DataError::Conflict(msg)) if msg.contains("stale or inactive lease"))
    );

    // On B's live lease a fast renewal must not add time, and a slow
    // KEEP_LEASE checkpoint must not lose time from its requested TTL.
    let before = db_now(&pool).await;
    let renewed = repo
        .renew_lease(&RenewLeaseRequest {
            node_id: "b".into(),
            now: fast,
            ..renew
        })
        .await
        .unwrap();
    let between = db_now(&pool).await;
    repo.save_checkpoint(&SaveCheckpointRequest {
        node_id: "b".into(),
        lease_ttl_seconds: Some(1800.),
        ..save
    })
    .await
    .unwrap();
    let after = db_now(&pool).await;
    let saved_expiry: f64 =
        sqlx::query_scalar("SELECT lease_expires_at FROM nodes WHERE node_id='b'")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    let renewed_expiry = renewed.lease_expires_at.unwrap();
    assert!((between + 1800.0..=after + 1800.0).contains(&saved_expiry));
    assert!((before + 1200.0..=between + 1200.0).contains(&renewed_expiry));

    let occupied: Vec<String> = sqlx::query_scalar(
        "SELECT node_id FROM proof_quota WHERE NOT released
         AND quota_until > extract(epoch FROM clock_timestamp())::float8",
    )
    .fetch_all(pool.pool())
    .await
    .unwrap();
    assert_eq!(occupied, ["b"]);
    pool.close().await;
    test_schema::drop(&dsn, &schema).await;
}

#[tokio::test]
async fn fast_sweep_and_draining_pulse_keep_a_live_lease() {
    use pm_data::{AccountAdminRepository, LeaseReclaimer};
    let Some((dsn, schema, pool, repo)) = fixture().await else {
        return;
    };
    sqlx::query(
        "INSERT INTO nodes(task_id,node_id,statement,imports) VALUES ('t','a','True','[]')",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let now = db_now(&pool).await;
    repo.claim_node(&claim("a", now), &|_| false).await.unwrap();
    let fast = now + 1200.;
    sqlx::query(
        "INSERT INTO prover_instances(member_id,slot,agent_id,enabled,session_hash,last_seen_at)
                 VALUES ('Ada',1,'Ada:1',0,'draining',$1)",
    )
    .bind(fast - 1.)
    .execute(pool.pool())
    .await
    .unwrap();
    assert_eq!(repo.reclaim_if_leader(fast).await.unwrap().expired_nodes, 0);
    let pulse = repo.prover_pulse("draining", false, fast).await.unwrap();
    assert!(!pulse.enabled && !pulse.stop);
    assert_eq!(pulse.node_id.as_deref(), Some("a"));

    sqlx::query("UPDATE nodes SET lease_expires_at=$1 WHERE node_id='a'")
        .bind(now - 1.)
        .execute(pool.pool())
        .await
        .unwrap();
    assert_eq!(
        repo.reclaim_if_leader(now - 120.)
            .await
            .unwrap()
            .expired_nodes,
        1
    );
    let ended: f64 =
        sqlx::query_scalar("SELECT ended_at FROM contribution_sessions WHERE node_id='a'")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert!((now..=db_now(&pool).await).contains(&ended));
    pool.close().await;
    test_schema::drop(&dsn, &schema).await;
}

#[tokio::test]
async fn slow_replica_cannot_report_or_force_release_an_expired_epoch() {
    use pm_data::PlannerWriteRepository;
    use pm_domain::{DomainError, PlannerActor, ReportFailureRequest, SetNodeDispatchDbParams};
    let Some((dsn, schema, pool, repo)) = fixture().await else {
        return;
    };
    sqlx::raw_sql(
        "UPDATE tasks SET owner_planner='owner' WHERE task_id='t';
         INSERT INTO nodes(task_id,node_id,statement,imports) VALUES ('t','a','True','[]')",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let now = db_now(&pool).await;
    let lease = repo.claim_node(&claim("a", now), &|_| false).await.unwrap();
    sqlx::query("UPDATE nodes SET lease_expires_at=$1 WHERE node_id='a'")
        .bind(now - 1.)
        .execute(pool.pool())
        .await
        .unwrap();
    let slow = now - 120.;
    let failure = ReportFailureRequest {
        node_id: "a".into(),
        member_key: "Ada".into(),
        agent_id: "Ada:1".into(),
        lease_epoch: Some(lease.lease_epoch),
        failure_class: "STATEMENT_FALSE".into(),
        release: true,
        now: slow,
        ..Default::default()
    };
    assert!(
        matches!(repo.report_failure(&failure).await, Err(DataError::Conflict(msg)) if msg.contains("expired"))
    );
    let pause = SetNodeDispatchDbParams {
        actor: PlannerActor {
            role: "planner".into(),
            member_id: Some("owner".into()),
        },
        actor_label: "owner".into(),
        node_ids: vec!["a".into()],
        paused: true,
        reason: "review".into(),
        category: "MANUAL".into(),
        force_release: true,
        expected_lease_epoch: Some(lease.lease_epoch),
        now: slow,
    };
    let stale = DomainError::Conflict("stale_lease".into());
    assert_eq!(repo.set_node_dispatch(&pause).await.unwrap_err(), stale);
    assert_eq!(
        repo.force_release_node(
            &pause.actor,
            "a",
            "review",
            pause.expected_lease_epoch,
            slow
        )
        .await
        .unwrap_err(),
        stale
    );
    pool.close().await;
    test_schema::drop(&dsn, &schema).await;
}

#[tokio::test]
async fn slow_host_draining_pulse_keeps_the_expired_lease_cooldown() {
    use pm_data::AccountAdminRepository;
    let Some((dsn, schema, pool, repo)) = fixture().await else {
        return;
    };
    let repo = repo.with_lease_reclaim_cooldown(300);
    sqlx::query(
        "INSERT INTO nodes(task_id,node_id,statement,imports) VALUES ('t','a','True','[]')",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let now = db_now(&pool).await;
    repo.claim_node(&claim("a", now), &|_| false).await.unwrap();
    // The lease expired on the primary but has not been swept yet.
    let expired = now - 1.;
    sqlx::query("UPDATE nodes SET lease_expires_at=$1 WHERE node_id='a'")
        .bind(expired)
        .execute(pool.pool())
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO prover_instances(member_id,slot,agent_id,enabled,session_hash,last_seen_at)
         VALUES ('Ada',1,'Ada:1',0,'draining',$1)",
    )
    .bind(now - 2.)
    .execute(pool.pool())
    .await
    .unwrap();

    let pulse = repo
        .prover_pulse("draining", false, now - 400.)
        .await
        .unwrap();
    assert!(pulse.stop && !pulse.enabled);
    let mut retry = claim("a", db_now(&pool).await);
    retry.agent_id = "Ada:2".into();
    let err = repo.claim_node(&retry, &|_| false).await.unwrap_err();
    let DataError::ReclaimCooldown(seconds) = err else {
        panic!("expected cooldown, got {err:?}");
    };
    // Bound the remaining interval with primary samples around the claim.
    let remaining = |at: f64| (expired + 300. - at).ceil() as u64;
    assert!((remaining(db_now(&pool).await)..=remaining(retry.now)).contains(&seconds));
    let released: f64 = sqlx::query_scalar(
        "SELECT lease_released_at FROM nodes WHERE node_id='a' AND status='OPEN'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(released, expired);
    pool.close().await;
    test_schema::drop(&dsn, &schema).await;
}
