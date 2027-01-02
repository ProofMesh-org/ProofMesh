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
        ..Default::default()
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

#[tokio::test]
async fn live_task_pages_share_one_scoped_snapshot_and_keep_pre_filter_counts() {
    use super::{call, request};
    use pm_router::{build_router, AppState, RouteGroup};
    use serde_json::json;

    let tasks = [
        "L-erdos-a",
        "L-erdos-b",
        "L-erdos-c",
        "L-collatz-a",
        "child",
        "history",
    ]
    .map(|id| TaskSummaryRecord {
        task_id: id.into(),
        module_name: format!("题名-{id}"),
        status: if id == "L-erdos-b" {
            "MERGED"
        } else {
            "ACTIVE"
        }
        .into(),
        tags: vec!["internal-label".into()],
        owner_planner: Some("Private".into()),
        catalogue_archived: id == "history",
        parent_task_id: (id == "child").then(|| "L-erdos-a".into()),
        ..Default::default()
    });
    let repo = ControlledLiveRepo::new(ClusterLiveRaw {
        tasks: tasks.to_vec(),
        ..Default::default()
    });
    let router = |public_dashboard| {
        let h = build_service(repo.clone(), TierConfig::default(), public_dashboard, false);
        build_router(AppState::new(h.service).with_routes([RouteGroup::ClusterLive].into()))
    };
    let app = router(true);
    let uri = "/api/cluster/live?public=1&view=task_page";
    let get = async |suffix: &str| {
        let (status, _, bytes) = call(app.clone(), request(&format!("{uri}{suffix}"))).await;
        assert_eq!(status, 200, "{suffix}");
        serde_json::from_slice::<Value>(&bytes).unwrap()
    };
    let page = get("&status=ACTIVE&limit=1&page=2").await;
    assert_eq!(page["outcomes"]["tasks_total"], 6);
    assert_eq!(
        page["tasks_page"],
        json!({
            "page": 2, "limit": 1, "total": 3,
            "status_counts": {"ALL": 4, "ACTIVE": 3, "MERGED": 1}
        })
    );
    assert_eq!(page["tasks_summary"].as_array().unwrap().len(), 1);
    let row = &page["tasks_summary"][0];
    assert_eq!(row["task_id"], "L-erdos-c");
    assert_eq!(row["module_name"], "题名-L-erdos-c");
    assert_eq!(row["tags"], json!([]));
    assert!(row.get("owner_planner").is_none());
    let last = get("&status=ACTIVE&page=2&limit=2").await;
    assert_eq!(last["tasks_summary"].as_array().unwrap().len(), 1);
    assert_eq!(last["tasks_summary"][0]["task_id"], "L-collatz-a");
    let empty = get("&status=ACTIVE&page=4294967295&limit=100").await;
    assert_eq!(empty["tasks_summary"], json!([]));
    assert_eq!(empty["tasks_page"]["total"], 3);
    let all = get("").await;
    assert_eq!(all["tasks_page"]["limit"], 50);
    assert_eq!(all["tasks_summary"].as_array().unwrap().len(), 4);
    let (_, _, full) = call(
        app.clone(),
        request("/api/cluster/live?public=1&omit=leaderboards"),
    )
    .await;
    let full: Value = serde_json::from_slice(&full).unwrap();
    assert_eq!(full["tasks_summary"].as_array().unwrap().len(), 4);
    assert!(full.get("tasks_page").is_none());
    assert_eq!(repo.call_count(), 1);
    let scoped = get("&topic=erdos&status=ACTIVE").await;
    assert_eq!(scoped["tasks_page"]["total"], 2);
    assert_eq!(scoped["tasks_page"]["status_counts"]["ALL"], 3);
    assert_eq!(scoped["outcomes"]["tasks_total"], 6);
    assert_eq!(
        get("&include_internal=true&include_archived=true").await["tasks_page"]["total"],
        6
    );
    assert_eq!(get("").await, all);
    assert_eq!(call(router(false), request(uri)).await.0, 401);
}

#[tokio::test]
async fn live_task_pages_group_legacy_statuses_without_rewriting_rows() {
    use super::{call, request};
    use pm_router::{build_router, AppState, RouteGroup};
    use serde_json::json;

    let tasks = [
        ("a", "GOLDBACH_PROVED"),
        ("b", "ACTIVE"),
        ("c", "GOLDBACH_STANDBY"),
        ("d", "FUTURE_STATUS"),
    ]
    .map(|(id, status)| TaskSummaryRecord {
        task_id: id.into(),
        status: status.into(),
        owner_planner: Some("Private".into()),
        catalogue_archived: id == "d",
        ..Default::default()
    });
    let repo = ControlledLiveRepo::new(ClusterLiveRaw {
        tasks: tasks.to_vec(),
        ..Default::default()
    });
    let h = build_service(repo.clone(), TierConfig::default(), true, false);
    let app = build_router(AppState::new(h.service).with_routes([RouteGroup::ClusterLive].into()));
    let get = async |query: &str| {
        let uri = format!("/api/cluster/live?public=1&view=task_page&{query}");
        let (status, _, bytes) = call(app.clone(), request(&uri)).await;
        assert_eq!(status, 200);
        serde_json::from_slice::<Value>(&bytes).unwrap()
    };

    let all = get("status=ALL").await;
    let counts = json!({"ALL":3, "ACTIVE":1, "OTHER":2});
    assert_eq!(all["tasks_page"]["status_counts"], counts);
    assert_eq!(all["tasks_summary"].as_array().unwrap().len(), 3);
    for (page, status) in [(1, "GOLDBACH_PROVED"), (2, "GOLDBACH_STANDBY")] {
        let other = get(&format!("status=OTHER&limit=1&page={page}")).await;
        assert_eq!(other["tasks_page"]["status_counts"], counts);
        assert_eq!(other["tasks_page"]["total"], 2);
        assert_eq!(other["outcomes"]["tasks_total"], 4);
        assert_eq!(other["tasks_summary"][0]["status"], status);
        assert!(other["tasks_summary"][0].get("owner_planner").is_none());
    }
    assert_eq!(repo.call_count(), 1);
    let expanded = get("status=OTHER&include_archived=true").await;
    assert_eq!(expanded["tasks_page"]["total"], 3);
    assert_eq!(expanded["tasks_summary"][2]["status"], "FUTURE_STATUS");
}

#[tokio::test]
async fn catalogue_views_partition_the_cache_without_altering_cluster_totals() {
    let tasks =
        ["L-erdos-p411", "L-odd-perfect-one", "child", "history"].map(|id| TaskSummaryRecord {
            task_id: id.into(),
            status: "ACTIVE".into(),
            tags: vec!["goldbach".to_string()],
            catalogue_archived: id == "history",
            parent_task_id: (id == "child").then(|| "L-erdos-p411".to_string()),
            ..Default::default()
        });
    let repo = ControlledLiveRepo::new(ClusterLiveRaw {
        tasks: tasks.to_vec(),
        ..Default::default()
    });
    let h = build_service(repo, TierConfig::default(), true, false);
    for (auth, public) in [
        (AuthContext::default(), true),
        (member_auth("Alice", "prover"), false),
    ] {
        for (topic, internal, archived, count) in [
            (None, false, false, 2),
            (Some(pm_domain::TaskTopic::Erdos), false, false, 1),
            (Some(pm_domain::TaskTopic::Collatz), false, false, 0),
            (None, true, false, 3),
            (None, true, true, 4),
            (None, false, false, 2),
        ] {
            let sections = LiveSections::Dashboard {
                tasks_summary: true,
                leaderboards: true,
                catalogue: pm_domain::CatalogueScope {
                    topic,
                    include_internal: internal,
                    include_archived: archived,
                },
            };
            let value: Value = serde_json::from_slice(
                &fetch_live(&h.service, &auth, public, sections)
                    .await
                    .unwrap()
                    .json_bytes()
                    .unwrap(),
            )
            .unwrap();
            assert_eq!(value["outcomes"]["tasks_total"], 4);
            assert_eq!(value["tasks_summary_filtered"], true);
            assert_eq!(value["tasks_summary"].as_array().unwrap().len(), count);
            if count == 0 {
                continue;
            }
            assert_eq!(value["tasks_summary"][0]["topic"], "erdos");
            if public {
                assert_eq!(value["tasks_summary"][0]["tags"], serde_json::json!([]));
            }
        }
    }
}
