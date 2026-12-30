#[tokio::test]
async fn tasks_and_dispatch_queue_coalesce_concurrent_bursts_with_zero_staleness_and_isolation() {
    let repo = ControlledLiveRepo::new(ClusterLiveRaw::default());
    let mut member_overrides = BTreeMap::new();
    member_overrides.insert("Carol".to_string(), vec![("lab-x".into(), "S".into())]);
    let tiers = TierConfig {
        tier_overrides: Vec::new(),
        member_tier_overrides: member_overrides,
        ..Default::default()
    };
    let TestHarness { service, .. } = build_service(repo.clone(), tiers, true, true);

    // 1. /api/tasks: Alice + Bob coalesce on shared list; Plan1 + Plan2 managed_only stay isolated.
    let release = repo.pause_next_loads();
    let q_all = pm_domain::TaskQuery::default();
    let q_managed = pm_domain::TaskQuery {
        managed_only: true,
        ready_only: false,
    };
    let t_alice = {
        let s = service.clone();
        tokio::spawn(async move {
            s.list_tasks(&member_auth("Alice", "prover"), NOW, q_all)
                .await
        })
    };
    let t_bob = {
        let s = service.clone();
        tokio::spawn(async move {
            s.list_tasks(&member_auth("Bob", "prover"), NOW, q_all)
                .await
        })
    };
    let t_plan1 = {
        let s = service.clone();
        tokio::spawn(async move {
            s.list_tasks(&member_auth("Plan1", "planner"), NOW, q_managed)
                .await
        })
    };
    let t_plan2 = {
        let s = service.clone();
        tokio::spawn(async move {
            s.list_tasks(&member_auth("Plan2", "planner"), NOW, q_managed)
                .await
        })
    };

    repo.wait_for_calls(3).await;
    tokio::time::sleep(Duration::from_millis(25)).await;
    assert_eq!(
        repo.call_count(),
        3,
        "Alice+Bob must coalesce while Plan1 and Plan2 stay partitioned"
    );
    assert_eq!(service.tasks_in_flight_len(), 3);
    release.notify_waiters();
    assert_eq!(t_alice.await.unwrap().unwrap()[0]["task_id"], "shared-task");
    assert_eq!(t_bob.await.unwrap().unwrap()[0]["task_id"], "shared-task");
    assert_eq!(
        t_plan1.await.unwrap().unwrap()[0]["task_id"],
        "managed-Plan1"
    );
    assert_eq!(
        t_plan2.await.unwrap().unwrap()[0]["task_id"],
        "managed-Plan2"
    );
    assert_eq!(service.tasks_in_flight_len(), 0);

    // Sequential list_tasks is zero-staleness (always hits repo fresh).
    repo.clear_gate();
    let _ = service
        .list_tasks(&member_auth("Alice", "prover"), NOW, q_all)
        .await
        .unwrap();
    assert_eq!(repo.call_count(), 4);

    // 2. /api/dispatch/queue: Alice+Bob coalesce; Carol (personal tier override) stays isolated.
    let release2 = repo.pause_next_loads();
    let dq = pm_service::dispatch::DispatchQuery::parse(
        None,
        Vec::new(),
        Some("10"),
        Some("lab-x"),
        Some("false"),
    )
    .unwrap();
    let d_alice = {
        let s = service.clone();
        let q = dq.clone();
        tokio::spawn(async move {
            s.dispatch_queue(&member_auth("Alice", "prover"), NOW, &q)
                .await
        })
    };
    let d_bob = {
        let s = service.clone();
        let q = dq.clone();
        tokio::spawn(async move {
            s.dispatch_queue(&member_auth("Bob", "prover"), NOW, &q)
                .await
        })
    };
    let d_carol = {
        let s = service.clone();
        let q = dq.clone();
        tokio::spawn(async move {
            s.dispatch_queue(&member_auth("Carol", "prover"), NOW, &q)
                .await
        })
    };
    repo.wait_for_calls(6).await;
    tokio::time::sleep(Duration::from_millis(25)).await;
    assert_eq!(
        repo.call_count(),
        6,
        "Alice+Bob must share 1 dispatch flight while Carol gets her personal flight"
    );
    assert_eq!(service.dispatch_in_flight_len(), 2);
    release2.notify_waiters();
    assert_eq!(d_alice.await.unwrap().unwrap()["caller_tier"], "U");
    assert_eq!(d_bob.await.unwrap().unwrap()["caller_tier"], "U");
    assert_eq!(d_carol.await.unwrap().unwrap()["caller_tier"], "S");
    assert_eq!(service.dispatch_in_flight_len(), 0);
}
