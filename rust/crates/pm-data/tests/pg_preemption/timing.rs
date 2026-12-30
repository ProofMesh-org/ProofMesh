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
