use super::*;
use pm_data::LeaseReclaimer;
use pm_domain::{CommitVerifiedProofRequest, SaveCheckpointRequest};

async fn seed(pool: &PgPoolHandle) {
    sqlx::raw_sql(
        "INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,owner_planner)
         VALUES ('t','Demo','True','[]','lean','owner');
         INSERT INTO nodes(task_id,node_id,status,statement,imports)
         VALUES ('t','n','OPEN','True','[]'), ('t','other','OPEN','True','[]');",
    )
    .execute(pool.pool())
    .await
    .unwrap();
}

fn checkpoint(epoch: i32, now: f64) -> SaveCheckpointRequest {
    SaveCheckpointRequest {
        node_id: "n".into(),
        member_key: "Ada".into(),
        agent_id: "Ada:1".into(),
        lease_epoch: Some(epoch),
        release: true,
        submission_id: Some("release".into()),
        request_digest: Some("digest".into()),
        now,
        ..Default::default()
    }
}

#[tokio::test]
async fn checkpoint_cools_only_last_member_and_old_epoch_cannot_submit() {
    let Some((dsn, schema, pool, repo)) = setup_fixture("pm_cooldown").await else {
        return;
    };
    seed(&pool).await;
    let repo = repo.with_lease_reclaim_cooldown(300);
    let first = repo
        .claim_node(&claim_node_req("n", "Ada", "Ada:1", 100., false), &|_| {
            false
        })
        .await
        .unwrap();
    let saved = repo
        .save_checkpoint(&checkpoint(first.lease_epoch, 110.))
        .await
        .unwrap();
    let retry = claim_node_req("n", "Ada", "Ada:2", saved.saved_at + 0.25, false);
    assert_eq!(
        repo.claim_node(&retry, &|_| false).await.unwrap_err(),
        DataError::ReclaimCooldown(300)
    );
    let mut auto = claim_next_req(None, vec![], &["n"], "Ada", "Ada:2", saved.saved_at + 1.25);
    assert_eq!(
        repo.claim_next_node(&auto).await.unwrap_err(),
        DataError::ReclaimCooldown(299)
    );
    auto.candidates.push(ClaimCandidate {
        node_id: "other".into(),
        version: 1,
    });
    assert_eq!(
        repo.claim_next_node(&auto).await.unwrap().unwrap().node_id,
        "other"
    );

    let second = repo
        .claim_next_node(&claim_next_req(
            None,
            vec![],
            &["n"],
            "Adam",
            "Adam:1",
            112.,
        ))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(second.lease_epoch, first.lease_epoch + 1);
    assert!(
        repo.save_checkpoint(&checkpoint(first.lease_epoch, 113.))
            .await
            .unwrap()
            .replayed
    );
    let proof = CommitVerifiedProofRequest {
        node_id: "n".into(),
        member_key: "Ada".into(),
        agent_id: "Ada:1".into(),
        lease_epoch: first.lease_epoch,
        expected_version: 1,
        proof_body: "by trivial".into(),
        submission_id: Some("proof".into()),
        request_digest: Some("proof-digest".into()),
        now: 114.,
        ..Default::default()
    };
    assert!(matches!(
        repo.commit_verified_proof(&proof).await,
        Err(DataError::Conflict(_))
    ));
    repo.force_release_node(&owner_actor(), "n", "", Some(second.lease_epoch), 115.)
        .await
        .unwrap();
    let adam = claim_node_req("n", "Adam", "Adam:2", 115.5, false);
    assert_eq!(
        repo.claim_node(&adam, &|_| false).await.unwrap_err(),
        DataError::ReclaimCooldown(300)
    );
    let third = repo
        .claim_node(&claim_node_req("n", "Ada", "Ada:1", 116., false), &|_| {
            false
        })
        .await
        .unwrap();
    assert_eq!(third.lease_epoch, second.lease_epoch + 1);
    // Even the same agent cannot submit under its old epoch.
    assert!(matches!(
        repo.commit_verified_proof(&CommitVerifiedProofRequest {
            now: 117.,
            ..proof.clone()
        })
        .await,
        Err(DataError::Conflict(_))
    ));
    let proof = CommitVerifiedProofRequest {
        lease_epoch: third.lease_epoch,
        now: 118.,
        ..proof
    };
    assert_eq!(
        repo.commit_verified_proof(&proof).await.unwrap().status,
        "VERIFIED"
    );
    assert!(repo.commit_verified_proof(&proof).await.unwrap().replayed);
    let verified = claim_node_req("n", "Ada", "Ada:1", 119., false);
    assert!(matches!(
        repo.claim_node(&verified, &|_| false).await,
        Err(DataError::Conflict(msg)) if msg.contains("VERIFIED")
    ));
    pool.close().await;
    test_schema::drop(&dsn, &schema).await;
}

#[tokio::test]
async fn expiry_uses_the_same_clock_before_and_after_delayed_sweep() {
    let Some((dsn, schema, pool, repo)) = setup_fixture("pm_cooldown_expiry").await else {
        return;
    };
    seed(&pool).await;
    let repo = repo.with_lease_reclaim_cooldown(300);
    let first = repo
        .claim_node(&claim_node_req("n", "Ada", "Ada:1", 100., false), &|_| {
            false
        })
        .await
        .unwrap();
    let expiry = first.lease_expires_at;
    let direct = |now| claim_node_req("n", "Ada", "Ada:2", now, false);
    let auto = |now| claim_next_req(None, vec![], &["n"], "Ada", "Ada:2", now);
    assert_eq!(
        repo.claim_node(&direct(expiry), &|_| false)
            .await
            .unwrap_err(),
        DataError::ReclaimCooldown(300)
    );
    assert_eq!(
        repo.claim_next_node(&auto(expiry + 20.)).await.unwrap_err(),
        DataError::ReclaimCooldown(280)
    );
    assert_eq!(
        repo.reclaim_if_leader(expiry + 40.)
            .await
            .unwrap()
            .expired_nodes,
        1
    );
    assert_eq!(
        repo.claim_node(&direct(expiry + 40.), &|_| false)
            .await
            .unwrap_err(),
        DataError::ReclaimCooldown(260)
    );
    assert_eq!(
        repo.claim_next_node(&auto(expiry + 299.99))
            .await
            .unwrap_err(),
        DataError::ReclaimCooldown(1)
    );
    let second = repo
        .claim_next_node(&auto(expiry + 300.))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(second.lease_epoch, first.lease_epoch + 1);
    let disabled = repo.with_lease_reclaim_cooldown(0);
    let third = disabled
        .claim_node(&direct(second.lease_expires_at), &|_| false)
        .await
        .unwrap();
    assert_eq!(third.lease_epoch, second.lease_epoch + 1);
    assert!(disabled
        .claim_next_node(&auto(third.lease_expires_at))
        .await
        .unwrap()
        .is_some());
    pool.close().await;
    test_schema::drop(&dsn, &schema).await;
}

#[tokio::test]
async fn batch_boundaries_preserve_priority_filters_and_earliest_retry() {
    let Some((dsn, schema, pool, repo)) = setup_fixture("pm_cooldown_batches").await else {
        return;
    };
    seed(&pool).await;
    let repo = repo.with_lease_reclaim_cooldown(300);
    sqlx::raw_sql(
        "INSERT INTO nodes(task_id,node_id,status,statement,imports,lease_member_key,lease_released_at)
         SELECT 't','c'||i,'OPEN','True','[]','Ada',CASE WHEN i=129 THEN 110 ELSE 130 END
         FROM generate_series(1,129) i;
         UPDATE nodes SET lease_member_key='Ada',lease_released_at=100,dispatch_paused=1
         WHERE node_id='n'"
    ).execute(pool.pool()).await.unwrap();
    let mut req = claim_next_req(None, vec![], &[], "Ada", "Ada:1", 150.);
    req.candidates = (1..=129)
        .map(|i| ClaimCandidate {
            node_id: format!("c{i}"),
            version: 1,
        })
        .collect();
    req.candidates.push(ClaimCandidate {
        node_id: "n".into(),
        version: 1,
    });
    assert_eq!(
        repo.claim_next_node(&req).await.unwrap_err(),
        DataError::ReclaimCooldown(260)
    );
    req.required_tags.push("missing".into());
    assert!(repo.claim_next_node(&req).await.unwrap().is_none());
    req.required_tags.clear();
    req.candidates.push(ClaimCandidate {
        node_id: "other".into(),
        version: 1,
    });
    // A sibling waiting on the task lock must not hold the cooled prefix.
    let mut blocker = pool.pool().begin().await.unwrap();
    let pid: i32 =
        sqlx::query_scalar("SELECT pg_backend_pid() FROM tasks WHERE task_id='t' FOR UPDATE")
            .fetch_one(&mut *blocker)
            .await
            .unwrap();
    let other = repo.clone();
    let claim = tokio::spawn(async move { other.claim_next_node(&req).await.unwrap().unwrap() });
    wait_until_blocked_by(pool.pool(), pid).await;
    assert_node_is_locked(pool.pool(), "other").await;
    sqlx::query("SELECT 1 FROM nodes WHERE node_id IN ('c1','c129') FOR UPDATE NOWAIT")
        .fetch_all(&mut *blocker)
        .await
        .unwrap();
    blocker.commit().await.unwrap();
    assert_eq!(claim.await.unwrap().node_id, "other");
    pool.close().await;
    test_schema::drop(&dsn, &schema).await;
}

#[tokio::test]
async fn waiting_claim_observes_release_committed_behind_the_node_lock() {
    let Some((dsn, schema, pool, repo)) = setup_fixture("pm_cooldown_race").await else {
        return;
    };
    seed(&pool).await;
    let repo = repo.with_lease_reclaim_cooldown(60);
    let request = claim_node_req("n", "Ada", "Ada:1", 100., false);
    let lease = repo.claim_node(&request, &|_| false).await.unwrap();

    // Hold the session so the real checkpoint transaction pauses after its
    // node UPDATE. The second claimant starts with a pre-release snapshot.
    let mut blocker = pool.pool().begin().await.unwrap();
    let pid: i32 = sqlx::query_scalar(
        "SELECT pg_backend_pid() FROM contribution_sessions WHERE node_id='n' FOR UPDATE",
    )
    .fetch_one(&mut *blocker)
    .await
    .unwrap();
    let writer = repo.clone();
    let release = tokio::spawn(async move {
        writer
            .save_checkpoint(&checkpoint(lease.lease_epoch, 110.))
            .await
            .unwrap()
    });
    wait_until_blocked_by(pool.pool(), pid).await;
    let writer_pid: i32 = sqlx::query_scalar(
        "SELECT pid FROM pg_stat_activity WHERE $1 = ANY(pg_blocking_pids(pid))",
    )
    .bind(pid)
    .fetch_one(pool.pool())
    .await
    .unwrap();
    let reader = repo.clone();
    let claim = tokio::spawn(async move {
        let retry = claim_node_req("n", "Ada", "Ada:2", 111., false);
        reader.claim_node(&retry, &|_| false).await
    });
    wait_until_blocked_by(pool.pool(), writer_pid).await;
    blocker.commit().await.unwrap();
    let saved = release.await.unwrap();
    assert!(saved.released);
    assert_eq!(
        claim.await.unwrap().unwrap_err(),
        DataError::ReclaimCooldown((saved.saved_at + 60. - 111.).ceil() as u64)
    );

    let planner = claim_node_req("n", "Ada", "Ada:2", 112., true);
    let next = repo.claim_node(&planner, &|_| false).await.unwrap();
    assert_eq!(next.lease_epoch, lease.lease_epoch + 1);
    pool.close().await;
    test_schema::drop(&dsn, &schema).await;
}
