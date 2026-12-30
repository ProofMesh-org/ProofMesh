//! PostgreSQL 16 coverage for the two-phase long-held lease preemption protocol.

use pm_data::{
    DataError, McpProverRepository, NodeWriteRepository, PgPoolConfig, PgPoolHandle, PgRepositories,
};
use pm_domain::{ClaimNodeRequest, NoticeFeedQuery, RequestPreemption, SaveCheckpointRequest};
use std::sync::Arc;

#[path = "common/test_schema.rs"]
mod test_schema;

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

async fn seed(pool: &PgPoolHandle, node_ids: &[&str]) {
    sqlx::query(
        "INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,owner_planner)
         VALUES ('t-preempt','Demo.Preempt','True','[]','lean','owner')",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    for node_id in node_ids {
        sqlx::query(
            "INSERT INTO nodes(task_id,node_id,status,statement,imports)
             VALUES ('t-preempt',$1,'OPEN','True','[]')",
        )
        .bind(node_id)
        .execute(pool.pool())
        .await
        .unwrap();
    }
}

fn claim(node_id: &str, member: &str, agent: &str, now: f64) -> ClaimNodeRequest {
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

fn challenger(node_id: &str, member: &str, agent: &str, now: f64) -> ClaimNodeRequest {
    ClaimNodeRequest {
        model_id: "gpt-6-luna".into(),
        model_family: "new-family".into(),
        harness: "new-harness".into(),
        harness_version: "2".into(),
        allowed_tiers: vec!["C".into(), "B".into()],
        max_active_leases_per_member: Some(1),
        lease_ttl_seconds: 1800.,
        initial_activity_ttl_seconds: 600.,
        ..claim(node_id, member, agent, now)
    }
}

fn request(node_id: &str, member: &str, agent: &str, now: f64) -> RequestPreemption {
    RequestPreemption {
        claim: ClaimNodeRequest {
            max_active_leases_per_member: Some(4),
            ..challenger(node_id, member, agent, now)
        },
        hold_threshold_seconds: 3600.,
        grace_seconds: 100.,
        claim_window_seconds: 100.,
    }
}

async fn teardown(dsn: String, schema: String, pool: PgPoolHandle) {
    pool.close().await;
    test_schema::drop(&dsn, &schema).await;
}

#[tokio::test]
async fn preemption_enforces_boundaries_notice_and_atomic_transfer() {
    let Some((dsn, schema, pool, repo)) = setup("pm_preemption").await else {
        return;
    };
    seed(&pool, &["n-release", "n-transfer"]).await;
    repo.claim_node(&claim("n-release", "Ada", "Ada:1", 100.), &|_| false)
        .await
        .unwrap();
    assert!(matches!(
        repo.request_preemption(&request("n-release", "Bob", "Bob:1", 3699.), &|_| false)
            .await,
        Err(DataError::Conflict(message)) if message.contains("threshold")
    ));
    assert!(matches!(
        repo.request_preemption(&request("n-release", "Ada", "Ada:1", 4000.), &|_| false)
            .await,
        Err(DataError::Conflict(message)) if message.contains("own lease")
    ));
    repo.request_preemption(&request("n-release", "Bob", "Bob:1", 3700.), &|_| false)
        .await
        .unwrap();
    repo.save_checkpoint(&SaveCheckpointRequest {
        node_id: "n-release".into(),
        agent_id: "Ada:1".into(),
        member_key: "Ada".into(),
        lease_epoch: Some(1),
        release: true,
        now: 3701.,
        ..Default::default()
    })
    .await
    .unwrap();
    assert!(matches!(
        repo.execute_preemption(&challenger("n-release", "Bob", "Bob:1", 3800.), &|_| false)
        .await,
        Err(DataError::Conflict(message)) if message.contains("invalid")
    ));
    let invalidated: String = sqlx::query_scalar(
        "SELECT status FROM lease_preemption_requests WHERE node_id='n-release'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(invalidated, "INVALIDATED");
    sqlx::query("UPDATE nodes SET status='VERIFIED' WHERE node_id='n-release'")
        .execute(pool.pool())
        .await
        .unwrap();
    assert!(matches!(
        repo.request_preemption(&request("n-release", "Bob", "Bob:1", 4001.), &|_| false)
            .await,
        Err(DataError::Conflict(message)) if message.contains("LEASED")
    ));

    let second = repo
        .claim_node(&claim("n-transfer", "Ada", "Ada:1", 100.), &|_| false)
        .await
        .unwrap();
    let pending = repo
        .request_preemption(&request("n-transfer", "Bob", "Bob:1", 3700.), &|_| false)
        .await
        .unwrap();
    assert_eq!(pending.grace_until, 3800.);
    let notice = repo
        .list_agent_notices(
            &NoticeFeedQuery {
                audience: "agent".into(),
                member: Some("Ada:1".into()),
                latest: false,
                record_delivery: true,
                ..Default::default()
            },
            3701.,
        )
        .await
        .unwrap()
        .0;
    assert!(notice.iter().any(|n| n.body.contains("n-transfer")));
    let other_notice = repo
        .list_agent_notices(
            &NoticeFeedQuery {
                audience: "agent".into(),
                member: Some("Cara:1".into()),
                latest: false,
                record_delivery: true,
                ..Default::default()
            },
            3701.,
        )
        .await
        .unwrap()
        .0;
    assert!(!other_notice.iter().any(|n| n.body.contains("n-transfer")));
    assert!(matches!(
        repo.request_preemption(&request("n-transfer", "Cara", "Cara:1", 3702.), &|_| false)
            .await,
        Err(DataError::Conflict(message)) if message.contains("already active")
    ));
    assert!(matches!(
        repo.execute_preemption(&challenger("n-transfer", "Bob", "Bob:1", 3799.), &|_| false)
        .await,
        Err(DataError::Conflict(message)) if message.contains("grace")
    ));
    let moved = repo
        .execute_preemption(&challenger("n-transfer", "Bob", "Bob:1", 3800.), &|_| false)
        .await
        .unwrap();
    assert_eq!(moved.status, "EXECUTED");
    assert_eq!(moved.new_lease_epoch, Some(second.lease_epoch + 1));
    let metadata: (String, String, String, String) = sqlx::query_as(
        "SELECT n.model_id,n.model_family,n.harness,n.harness_version
         FROM nodes n WHERE n.node_id='n-transfer'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(
        metadata,
        (
            "gpt-6-luna".into(),
            "new-family".into(),
            "new-harness".into(),
            "2".into()
        )
    );
    let session_metadata: (String, String, String, String) = sqlx::query_as(
        "SELECT model_id,model_family,harness,harness_version FROM contribution_sessions
         WHERE node_id='n-transfer' AND lease_epoch=$1",
    )
    .bind(moved.new_lease_epoch)
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(session_metadata, metadata);
    let stale = repo
        .save_checkpoint(&SaveCheckpointRequest {
            node_id: "n-transfer".into(),
            agent_id: "Ada:1".into(),
            member_key: "Ada".into(),
            lease_epoch: Some(second.lease_epoch),
            release: false,
            now: 3801.,
            ..Default::default()
        })
        .await;
    assert!(matches!(stale, Err(DataError::Conflict(_))));

    // Releasing the new lease still preserves the old holder's mechanism-1
    // cooldown that started when preemption transferred the node.
    repo.save_checkpoint(&SaveCheckpointRequest {
        node_id: "n-transfer".into(),
        agent_id: "Bob:1".into(),
        member_key: "Bob".into(),
        lease_epoch: moved.new_lease_epoch,
        release: true,
        now: 3801.,
        ..Default::default()
    })
    .await
    .unwrap();
    assert_eq!(
        repo.claim_node(&claim("n-transfer", "Ada", "Ada:2", 3801.), &|_| false)
            .await
            .unwrap_err(),
        DataError::ReclaimCooldown(299)
    );

    teardown(dsn, schema, pool).await;
}

#[tokio::test]
async fn concurrent_requests_allow_one_pending_request_and_expire_cleanly() {
    let Some((dsn, schema, pool, repo)) = setup("pm_preemption_race").await else {
        return;
    };
    seed(&pool, &["n-race"]).await;
    repo.claim_node(&claim("n-race", "Ada", "Ada:1", 100.), &|_| false)
        .await
        .unwrap();
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let left = repo.clone();
    let right = repo.clone();
    let b1 = barrier.clone();
    let b2 = barrier;
    let a = tokio::spawn(async move {
        b1.wait().await;
        left.request_preemption(&request("n-race", "Bob", "Bob:1", 3700.), &|_| false)
            .await
    });
    let c = tokio::spawn(async move {
        b2.wait().await;
        right
            .request_preemption(&request("n-race", "Cara", "Cara:1", 3700.), &|_| false)
            .await
    });
    let results = [a.await.unwrap(), c.await.unwrap()];
    assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
    assert_eq!(results.iter().filter(|result| result.is_err()).count(), 1);

    let (winner_member, winner_agent): (String, String) = sqlx::query_as(
        "SELECT requester_member_key, requester_agent_id
         FROM lease_preemption_requests WHERE node_id='n-race' AND status='PENDING'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert!(matches!(
        repo.request_preemption(&request("n-race", "Dan", "Dan:1", 3900.), &|_| false).await,
        Err(DataError::Conflict(message)) if message.contains("already active")
    ));
    let expired = repo
        .execute_preemption(
            &challenger("n-race", &winner_member, &winner_agent, 3901.),
            &|_| false,
        )
        .await;
    assert!(matches!(expired, Err(DataError::Conflict(message)) if message.contains("expired")));
    let status: String =
        sqlx::query_scalar("SELECT status FROM lease_preemption_requests WHERE node_id='n-race'")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(status, "EXPIRED");
    let holder: String = sqlx::query_scalar("SELECT claimed_by FROM nodes WHERE node_id='n-race'")
        .fetch_one(pool.pool())
        .await
        .unwrap();
    assert_eq!(holder, "Ada:1");
    repo.request_preemption(&request("n-race", "Dan", "Dan:1", 3902.), &|_| false)
        .await
        .unwrap();
    repo.execute_preemption(&challenger("n-race", "Dan", "Dan:1", 4102.), &|_| false)
        .await
        .unwrap();
    teardown(dsn, schema, pool).await;
}

#[tokio::test]
async fn both_phases_enforce_tier_and_recheck_dispatch_during_grace() {
    let Some((dsn, schema, pool, repo)) = setup("pm_preempt_gates").await else {
        return;
    };
    seed(&pool, &["n-paused", "dep"]).await;
    // A low-tier requester cannot preempt a high-tier node, and a pause added
    // during the grace period is rechecked at execution time.
    repo.claim_node(&claim("n-paused", "Ada", "Ada:1", 100.), &|_| false)
        .await
        .unwrap();
    sqlx::query("UPDATE nodes SET min_tier='S' WHERE node_id='n-paused'")
        .execute(pool.pool())
        .await
        .unwrap();
    let low_tier_request = request("n-paused", "Bob", "Bob:1", 3700.);
    assert!(matches!(
        repo.request_preemption(&low_tier_request, &|_| false).await,
        Err(DataError::Conflict(message)) if message.contains("minimum tier")
    ));
    let mut qualified = low_tier_request.clone();
    qualified.claim = claim("n-paused", "Bob", "Bob:1", 3700.);
    repo.request_preemption(&qualified, &|_| false)
        .await
        .unwrap();
    assert!(matches!(
        repo.execute_preemption(&challenger("n-paused", "Bob", "Bob:1", 3800.), &|_| false).await,
        Err(DataError::Conflict(message)) if message.contains("minimum tier")
    ));
    let execute = claim("n-paused", "Bob", "Bob:1", 3800.);
    sqlx::query("UPDATE tasks SET dispatch_enabled=0 WHERE task_id='t-preempt'")
        .execute(pool.pool())
        .await
        .unwrap();
    assert!(matches!(
        repo.execute_preemption(&execute, &|_| false).await,
        Err(DataError::Conflict(message)) if message.contains("task dispatch")
    ));
    sqlx::query("UPDATE tasks SET dispatch_enabled=1 WHERE task_id='t-preempt'")
        .execute(pool.pool())
        .await
        .unwrap();
    sqlx::query("UPDATE nodes SET dispatch_paused=1 WHERE node_id='n-paused'")
        .execute(pool.pool())
        .await
        .unwrap();
    assert!(matches!(
        repo.execute_preemption(&execute, &|_| false).await,
        Err(DataError::Conflict(message)) if message.contains("node dispatch")
    ));

    for (change, expected) in [
        (r#"UPDATE nodes SET dispatch_paused=0, depends_on='["dep"]' WHERE node_id='n-paused'"#, "dependencies"),
        ("UPDATE nodes SET depends_on='[]' WHERE node_id='n-paused';
          UPDATE nodes SET parent_node_id='n-paused' WHERE node_id='dep'", "active children"),
        ("UPDATE nodes SET parent_node_id=NULL WHERE node_id='dep';
          INSERT INTO global_notices(publisher,request_key,audience,body,level,public,action,created_at,starts_at)
          VALUES ('owner','stop','agent','pause','warning',0,'pause',3750,3750)", "schedule mode"),
    ] {
        sqlx::raw_sql(change).execute(pool.pool()).await.unwrap();
        let err = repo.execute_preemption(&execute, &|_| false).await.unwrap_err();
        assert!(matches!(&err, DataError::Conflict(message) if message.contains(expected)), "{err:?}");
    }
    let unchanged: (String, i32, String, String) = sqlx::query_as(
        "SELECT n.claimed_by, n.lease_epoch, s.outcome, r.status FROM nodes n
         JOIN contribution_sessions s USING(node_id, lease_epoch)
         JOIN lease_preemption_requests r USING(node_id, lease_epoch) WHERE node_id='n-paused'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(
        unchanged,
        ("Ada:1".into(), 1, "ACTIVE".into(), "PENDING".into())
    );
    teardown(dsn, schema, pool).await;
}

#[tokio::test]
async fn verifying_preserves_final_job_and_proof_quota_against_both_phases() {
    let Some((dsn, schema, pool, repo)) = setup("pm_preempt_verify").await else {
        return;
    };
    seed(&pool, &["n-verifying"]).await;
    // VERIFYING is outside the lease takeover state machine, even when an
    // otherwise valid request was created before the verifier lock appeared.
    repo.claim_node(&claim("n-verifying", "Ada", "Ada:1", 100.), &|_| false)
        .await
        .unwrap();
    repo.request_preemption(&request("n-verifying", "Bob", "Bob:1", 3700.), &|_| false)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO external_verification_jobs(
             job_id,operation,node_id,task_id,node_version,lease_epoch,agent_id,
             member_id,submission_id,request_digest,payload_json,verifier_target,
             verifier_request_id,verifier_request_json,created_at,updated_at)
         VALUES ('vj_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa','submit_proof','n-verifying',
                 't-preempt',1,1,'Ada:1','Ada','verify','digest','{}','trusted',
                 'accepted-verify','{}',3701,3701)",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    sqlx::query(
        "UPDATE nodes SET status='VERIFYING', verifying_job_id='vj_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa'
         WHERE node_id='n-verifying'",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    assert!(matches!(
        repo.request_preemption(&request("n-verifying", "Cara", "Cara:1", 3702.), &|_| false)
            .await,
        Err(DataError::Conflict(message)) if message.contains("VERIFYING")
    ));
    assert!(matches!(
        repo.execute_preemption(&challenger("n-verifying", "Bob", "Bob:1", 3800.), &|_| false).await,
        Err(DataError::Conflict(message)) if message.contains("VERIFYING")
    ));

    let locked: (String, String, bool, bool) = sqlx::query_as(
        "SELECT q.claimed_by, r.status, q.released, q.quota_until = 'Infinity'::float8
         FROM proof_quota q JOIN nodes n USING (node_id)
         JOIN lease_preemption_requests r USING (node_id)
         WHERE q.node_id='n-verifying' AND n.status='VERIFYING' AND q.job_id=n.verifying_job_id
           AND q.job_id='vj_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa' AND n.lease_epoch=1",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(locked, ("Ada:1".into(), "INVALIDATED".into(), false, true));

    teardown(dsn, schema, pool).await;
}

#[tokio::test]
async fn preemption_and_normal_claim_compete_for_one_member_or_instance_slot() {
    for same_instance in [false, true] {
        let Some((dsn, schema, pool, repo)) = setup("pm_preempt_capacity").await else {
            return;
        };
        seed(&pool, &["held", "open"]).await;
        if same_instance {
            sqlx::query(
                "INSERT INTO prover_instances(member_id,slot,agent_id) VALUES ('Bob',1,'Bob:1')",
            )
            .execute(pool.pool())
            .await
            .unwrap();
        }
        repo.claim_node(&claim("held", "Ada", "Ada:1", 100.), &|_| false)
            .await
            .unwrap();
        repo.request_preemption(&request("held", "Bob", "Bob:1", 3700.), &|_| false)
            .await
            .unwrap();
        let contender = challenger("held", "Bob", "Bob:1", 3800.);
        let normal = challenger(
            "open",
            "Bob",
            if same_instance { "Bob:1" } else { "Bob:2" },
            3800.,
        );
        let (moved, claimed) = tokio::time::timeout(std::time::Duration::from_secs(8), async {
            tokio::join!(
                repo.execute_preemption(&contender, &|_| false),
                repo.claim_node(&normal, &|_| false)
            )
        })
        .await
        .expect("claim and preemption should serialize without deadlocking");
        assert_ne!(moved.is_ok(), claimed.is_ok(), "{moved:?} {claimed:?}");
        let error = moved.err().or_else(|| claimed.err()).unwrap();
        let expected = if same_instance {
            "INSTANCE_BUSY"
        } else {
            "LEASE_LIMIT_REACHED"
        };
        assert!(
            matches!(&error,DataError::Conflict(msg) if msg.starts_with(expected)),
            "{error:?}"
        );
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM proof_quota WHERE claimed_by IN ('Bob:1','Bob:2') AND NOT released")
            .fetch_one(pool.pool()).await.unwrap();
        assert_eq!(count, 1);
        teardown(dsn, schema, pool).await;
    }
}

#[tokio::test]
async fn preemption_windows_follow_the_primary_across_fast_and_slow_replicas() {
    let Some((dsn, schema, pool, repo)) = setup("pm_preempt_clock").await else {
        return;
    };
    seed(&pool, &["held"]).await;
    let now: f64 = sqlx::query_scalar("SELECT extract(epoch FROM clock_timestamp())::float8")
        .fetch_one(pool.pool())
        .await
        .unwrap();
    repo.claim_node(&claim("held", "Ada", "Ada:1", now), &|_| false)
        .await
        .unwrap();
    let fast = now + 4000.;
    let slow = now - 4000.;
    let bob = |at| request("held", "Bob", "Bob:1", at);
    assert!(
        matches!(repo.request_preemption(&bob(fast), &|_| false).await,
        Err(DataError::Conflict(msg)) if msg.contains("hold threshold"))
    );
    sqlx::query("UPDATE nodes SET lease_started_at=$1 WHERE node_id='held'")
        .bind(now - 4000.)
        .execute(pool.pool())
        .await
        .unwrap();
    let pending = repo
        .request_preemption(&bob(slow), &|_| false)
        .await
        .unwrap();
    assert!(pending.requested_at >= now && pending.requested_at < now + 100.);
    assert_eq!(pending.grace_until, pending.requested_at + 100.);
    assert_eq!(pending.claim_until, pending.grace_until + 100.);
    assert!(
        matches!(repo.request_preemption(&request("held", "Cara", "Cara:1", fast), &|_| false).await,
        Err(DataError::Conflict(msg)) if msg.contains("already active"))
    );
    for at in [now + 150., fast] {
        assert!(
            matches!(repo.execute_preemption(&bob(at).claim, &|_| false).await,
            Err(DataError::Conflict(msg)) if msg.contains("grace period"))
        );
    }
    sqlx::query(
        "UPDATE lease_preemption_requests SET requested_at=$1, grace_until=$2, claim_until=$3",
    )
    .bind(now - 200.)
    .bind(now - 100.)
    .bind(now - 1.)
    .execute(pool.pool())
    .await
    .unwrap();
    assert!(
        matches!(repo.execute_preemption(&bob(slow).claim, &|_| false).await,
        Err(DataError::Conflict(msg)) if msg.contains("window has expired"))
    );
    teardown(dsn, schema, pool).await;
}

#[tokio::test]
async fn slow_host_targeted_claim_starts_a_fresh_hold_window() {
    check_slow_claim(false).await;
}

#[tokio::test]
async fn slow_host_queued_claim_starts_a_fresh_hold_window() {
    check_slow_claim(true).await;
}

async fn check_slow_claim(queued: bool) {
    use pm_domain::{ClaimCandidate, ClaimNextNodeRequest};

    let Some((dsn, schema, pool, repo)) = setup("pm_claim_clock").await else {
        return;
    };
    seed(&pool, &["held"]).await;
    let clock = "SELECT extract(epoch FROM clock_timestamp())::float8";
    let before: f64 = sqlx::query_scalar(clock)
        .fetch_one(pool.pool())
        .await
        .unwrap();
    let slow = before - 120.;
    let lease = if queued {
        repo.claim_next_node(&ClaimNextNodeRequest {
            candidates: vec![ClaimCandidate {
                node_id: "held".into(),
                version: 1,
            }],
            member_key: "Ada".into(),
            agent_id: "Ada:1".into(),
            lease_ttl_seconds: 1800.,
            initial_activity_ttl_seconds: 600.,
            now: slow,
            ..Default::default()
        })
        .await
        .unwrap()
        .unwrap()
    } else {
        let mut direct = claim("held", "Ada", "Ada:1", slow);
        direct.initial_activity_ttl_seconds = 600.;
        repo.claim_node(&direct, &|_| false).await.unwrap()
    };
    let after: f64 = sqlx::query_scalar(clock)
        .fetch_one(pool.pool())
        .await
        .unwrap();
    let mut bob = request("held", "Bob", "Bob:1", after);
    bob.hold_threshold_seconds = 60.;
    assert!(matches!(repo.request_preemption(&bob, &|_| false).await,
        Err(DataError::Conflict(msg)) if msg.contains("hold threshold")));

    let (start, session, activity): (f64, f64, f64) = sqlx::query_as(
        "SELECT lease_started_at, started_at, last_activity_at FROM nodes
         JOIN contribution_sessions USING(node_id,lease_epoch) WHERE node_id='held'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert!((before..=after).contains(&start));
    assert_eq!((session, activity), (start, start));
    assert_eq!(lease.lease_expires_at, start + 600.);
    assert_eq!(lease.initial_activity_deadline_at, Some(start + 600.));
    teardown(dsn, schema, pool).await;
}
