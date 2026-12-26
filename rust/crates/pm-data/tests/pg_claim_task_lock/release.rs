//! Real claim/release serialization, including a stale confirmation waiting on a new owner.
use super::*;
use pm_data::TaskRepository;
use pm_domain::RenewLeaseRequest;

#[tokio::test]
async fn release_checks_the_confirmed_epoch_after_the_claim_lock() {
    let Some((dsn, schema, pool, repo)) = setup_fixture("pm_release_epoch").await else {
        return;
    };
    let db = pool.pool();
    sqlx::raw_sql(
        "INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,owner_planner)
         VALUES ('t','Demo','True','[]','lean','owner');
         INSERT INTO nodes(task_id,node_id,status,statement,imports)
         VALUES ('t','n','OPEN','True','[]');",
    )
    .execute(db)
    .await
    .unwrap();

    let owner = owner_actor();
    let first = repo
        .claim_node(&claim_node_req("n", "Ada", "Ada:1", 100.0, false), &|_| {
            false
        })
        .await
        .unwrap();
    let shown = repo
        .list_task_nodes("t", 101.0)
        .await
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(shown.lease_epoch, first.lease_epoch);
    assert_eq!(shown.claimed_by.as_deref(), Some("Ada:1"));
    let expired = first.lease_expires_at;
    let stale = DomainError::Conflict("stale_lease".into());
    assert_eq!(
        repo.force_release_node(&owner, "n", "", Some(shown.lease_epoch), expired)
            .await
            .unwrap_err(),
        stale
    );

    // The epoch can stay unchanged while the last few milliseconds of a
    // lease elapse behind a row lock. Neither write may end that session.
    for pause in [false, true] {
        let mut blocker = db.begin().await.unwrap();
        let pid: i32 =
            sqlx::query_scalar("SELECT pg_backend_pid() FROM nodes WHERE node_id='n' FOR UPDATE")
                .fetch_one(&mut *blocker)
                .await
                .unwrap();
        let blocked = repo.clone();
        let epoch = Some(shown.lease_epoch);
        let release = tokio::spawn(async move {
            let now = expired - 0.02;
            if pause {
                blocked
                    .set_node_dispatch(&SetNodeDispatchDbParams {
                        actor: owner_actor(),
                        node_ids: vec!["n".into()],
                        paused: true,
                        reason: "review".into(),
                        category: "MANUAL".into(),
                        force_release: true,
                        expected_lease_epoch: epoch,
                        actor_label: "owner".into(),
                        now,
                    })
                    .await
                    .unwrap_err()
            } else {
                blocked
                    .force_release_node(&owner_actor(), "n", "", epoch, now)
                    .await
                    .unwrap_err()
            }
        });
        wait_until_blocked_by(db, pid).await;
        tokio::time::sleep(Duration::from_millis(35)).await;
        blocker.commit().await.unwrap();
        assert_eq!(release.await.unwrap(), stale);
    }

    // Block the claimant on tasks FOR SHARE while it holds nodes FOR UPDATE.
    // Then queue the old confirmation behind that claimant, before its commit.
    let mut blocker = db.begin().await.unwrap();
    let pid: i32 =
        sqlx::query_scalar("SELECT pg_backend_pid() FROM tasks WHERE task_id='t' FOR UPDATE")
            .fetch_one(&mut *blocker)
            .await
            .unwrap();
    let claim = {
        let repo = repo.clone();
        tokio::spawn(async move {
            repo.claim_node(
                &claim_node_req("n", "Bob", "Bob:1", expired + 1.0, false),
                &|_| false,
            )
            .await
        })
    };
    wait_until_blocked_by(db, pid).await;
    let claim_pid: i32 = sqlx::query_scalar(
        "SELECT pid FROM pg_stat_activity WHERE $1 = ANY(pg_blocking_pids(pid))",
    )
    .bind(pid)
    .fetch_one(db)
    .await
    .unwrap();
    let release = {
        let repo = repo.clone();
        tokio::spawn(async move {
            repo.force_release_node(
                &owner_actor(),
                "n",
                "",
                Some(shown.lease_epoch),
                expired + 2.0,
            )
            .await
        })
    };
    wait_until_blocked_by(db, claim_pid).await;
    blocker.commit().await.unwrap();
    let second = claim.await.unwrap().unwrap();
    assert_eq!(first.version, second.version);
    assert_eq!(second.lease_epoch, first.lease_epoch + 1);
    assert_eq!(release.await.unwrap().unwrap_err(), stale);

    let pause = SetNodeDispatchDbParams {
        actor: owner.clone(),
        node_ids: vec!["n".into()],
        paused: true,
        reason: "review".into(),
        category: "MANUAL".into(),
        force_release: true,
        expected_lease_epoch: Some(first.lease_epoch),
        actor_label: "owner".into(),
        now: expired + 3.0,
    };
    assert_eq!(repo.set_node_dispatch(&pause).await.unwrap_err(), stale);
    let sessions: Vec<String> = sqlx::query_scalar(
        "SELECT outcome FROM contribution_sessions WHERE node_id='n' ORDER BY lease_epoch",
    )
    .fetch_all(db)
    .await
    .unwrap();
    assert_eq!(sessions, ["EXPIRED", "ACTIVE"]);
    let current = repo
        .list_task_nodes("t", pause.now)
        .await
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(current.status, "LEASED");
    assert_eq!(current.claimed_by.as_deref(), Some("Bob:1"));
    assert!(!current.dispatch_paused);
    let ambiguous = SetNodeDispatchDbParams {
        node_ids: vec!["n".into(), "other".into()],
        ..pause.clone()
    };
    assert!(matches!(
        repo.set_node_dispatch(&ambiguous).await,
        Err(DomainError::BadRequest(_))
    ));
    let events: i64 = sqlx::query_scalar("SELECT count(*) FROM dispatch_events WHERE node_id='n'")
        .fetch_one(db)
        .await
        .unwrap();
    assert_eq!(events, 0);

    // The same holder can re-claim under a new epoch without changing node.version.
    let now = second.lease_expires_at + 1.0;
    let third = repo
        .claim_node(&claim_node_req("n", "Bob", "Bob:1", now, false), &|_| false)
        .await
        .unwrap();
    assert_eq!(second.version, third.version);
    assert_eq!(second.claimed_by, third.claimed_by);
    assert_eq!(
        repo.force_release_node(&owner, "n", "", Some(second.lease_epoch), now + 1.0)
            .await
            .unwrap_err(),
        stale
    );
    assert!(matches!(
        repo.force_release_node(
            &co_planner_actor("other"),
            "n",
            "",
            Some(first.lease_epoch),
            now + 1.0
        )
        .await,
        Err(DomainError::Forbidden(_))
    ));
    let expected = Some(third.lease_epoch);
    let renewed = repo
        .renew_lease(&RenewLeaseRequest {
            node_id: "n".into(),
            agent_id: "Bob:1".into(),
            lease_epoch: expected,
            lease_ttl_seconds: 1800.0,
            now: now + 2.0,
            planner_override: true,
        })
        .await
        .unwrap();
    assert_eq!(renewed.lease_epoch, third.lease_epoch);
    assert!(
        repo.force_release_node(&owner, "n", "review", expected, now + 3.0)
            .await
            .unwrap()
            .released
    );
    assert_eq!(
        repo.force_release_node(&owner, "n", "", expected, now + 4.0)
            .await
            .unwrap_err(),
        stale
    );
    let fourth = repo
        .claim_node(
            &claim_node_req("n", "Ada", "Ada:1", now + 5.0, false),
            &|_| false,
        )
        .await
        .unwrap();
    let pause = SetNodeDispatchDbParams {
        expected_lease_epoch: Some(fourth.lease_epoch),
        now: now + 6.0,
        ..pause
    };
    assert!(repo.set_node_dispatch(&pause).await.unwrap().force_released);
    assert_eq!(repo.set_node_dispatch(&pause).await.unwrap_err(), stale);
    let sessions: Vec<String> = sqlx::query_scalar(
        "SELECT outcome FROM contribution_sessions WHERE node_id='n' ORDER BY lease_epoch",
    )
    .fetch_all(db)
    .await
    .unwrap();
    assert_eq!(
        sessions,
        ["EXPIRED", "EXPIRED", "FORCE_RELEASED", "FORCE_RELEASED"]
    );

    pool.close().await;
    test_schema::drop(&dsn, &schema).await;
}
