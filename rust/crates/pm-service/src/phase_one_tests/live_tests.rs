use super::*;

#[tokio::test]
async fn live_task_solvability_requires_only_the_cluster_snapshot() {
    // Erase TaskRepository from the service's type so per-task reads cannot compile.
    fn cluster_only(db: MockRepo) -> impl pm_data::ClusterRepository {
        db
    }
    let db = repo();
    db.seed(|s| {
        s.tasks.push(task("demo", "ACTIVE"));
        let leaf = node("demo", "leaf", "OPEN");
        s.failure_history.push(pm_data::mock::MockFailure {
            id: 17,
            node_id: leaf.node_id.clone(),
            version: leaf.version,
            failure_class: "MISSING_HYPOTHESIS".into(),
        });
        s.nodes.push(leaf);
    });
    let svc = LiveService::new(cluster_only(db.clone()), db, &config(), Default::default());
    for public in [true, false] {
        let live = svc
            .cluster_live(&member("planner", "Bo"), 100., public, None, 10.)
            .await
            .unwrap();
        let solvability = &live.payload["tasks_summary"][0]["solvability"];
        assert_eq!(solvability["ready_open_nodes"], 1);
        if public {
            assert!(solvability.get("failure_history").is_none());
        } else {
            assert_eq!(solvability["failure_history"]["latest_failure_id"], 17);
        }
    }
}

#[tokio::test]
async fn live_snapshot_projects_presence_leases_outcomes_and_redacts_metadata() {
    let db = repo();
    db.seed(|s| {
        s.telemetry
            .groups
            .by_member
            .insert("member-key".into(), Default::default());
        let mut t = task("demo", "ACTIVE");
        t.tags = vec!["private tag".into()];
        t.module_name = "host-key + member-key".into();
        s.tasks.push(t);
        for (id, end) in [("expired", 100.), ("held", 200.)] {
            let mut n = node("demo", id, "LEASED");
            n.claimed_by = Some("Ada:private-slot".into());
            n.lease_expires_at = Some(end);
            s.nodes.push(n);
        }
        s.nodes.push(node("demo", "finished", "VERIFIED"));
        s.contributions.nodes.push(ContributionNode {
            node_id: "finished".into(),
            contributor: Some("Ada".into()),
            status: "VERIFIED".into(),
            difficulty: "normal".into(),
            model_id: "unknown".into(),
            ..Default::default()
        });
        for (id, roles, time) in [
            ("Ada", vec!["planner", "prover"], 98.),
            ("Bo", vec!["prover"], 90.),
            ("offline", vec!["planner"], 89.),
        ] {
            s.presence.push(MemberPresenceRecord {
                member_key: id.into(),
                roles: roles.into_iter().map(str::to_owned).collect(),
                last_seen_at: time,
                ..Default::default()
            });
        }
        for (id, seen) in [("online", 99.), ("stale", 9.)] {
            s.verifiers.push(VerifierWorkerRecord {
                worker_id: id.into(),
                last_heartbeat_at: seen,
                max_concurrency: 3,
                active_jobs: 2,
                capabilities_json: r#"{"only_own":true,"secret":"capability data"}"#.into(),
                member_id: (id == "online").then(|| "Ada".to_string()),
                hardware: (id == "online").then(|| {
                    json!({"collected_at":99.,"cpu":{"model":"EPYC","arch":"x86_64","logical_cores":32,"physical_cores":16,"mhz":2800.0},"memory":{"total_bytes":64000000000u64,"available_bytes":32000000000u64},"container":null,"cpu_throttle":null,"disk":{"total_bytes":1000000000000u64,"free_bytes":500000000000u64},"system":{"kernel":"6.8.0","os":"Linux"}})
                }),
                hardware_at: (id == "online").then_some(99.),
                ..Default::default()
            });
        }
        s.verifications.push(RecentVerificationRecord {
            run_id: 1,
            node_id: "finished".into(),
            task_id: "demo".into(),
            ok: true,
            duration_ms: 500,
            ..Default::default()
        });
        s.sessions.push(MockContributionSession {
            record: RecentCompletionRecord {
                member_key: "private-member-key".into(),
                task_id: "demo".into(),
                node_id: "finished".into(),
                outcome: "VERIFIED".into(),
                active_seconds: 120.,
                ..Default::default()
            },
            lease_epoch: 1,
            last_activity_at: 98.,
        });
        s.maintenance.enabled = true;
        s.notices.push((
            SiteNoticeRecord {
                id: 7,
                action: "focus".into(),
                audience: "agent".into(),
                body: "private schedule".into(),
                ..Default::default()
            },
            None,
        ));
    });
    let svc = LiveService::new(db.clone(), db.clone(), &config(), Default::default());
    let snapshot = svc
        .cluster_live(&AuthContext::default(), 100., true, Some(80.), 10.)
        .await
        .unwrap();
    let board = svc.leaderboard(100., 10.).await.unwrap();
    assert_eq!(board["tasks_total"], 1);
    assert_eq!(
        board["members"],
        snapshot.payload["leaderboards"]["members"]
    );
    assert_eq!(
        board["scoring_formula"],
        snapshot.payload["leaderboards"]["scoring_formula"]
    );
    assert!(board["leaderboard_markdown"]
        .as_str()
        .unwrap()
        .contains("Ada | 6.00 pts"));
    for field in ["hardware", "verifiers", "recent_notes", "private-slot"] {
        assert!(!board.to_string().contains(field));
    }
    let badge = svc
        .cluster_live_sections(
            &AuthContext::default(),
            100.,
            true,
            Some(80.),
            10.,
            crate::live::LiveSections::Online,
        )
        .await
        .unwrap();
    assert_eq!(
        badge.payload,
        json!({"online":{"window_seconds":10.0,"total_nodes":snapshot.payload["online"]["total_nodes"]}})
    );
    for tasks_summary in [true, false] {
        for leaderboards in [true, false] {
            let sections = crate::live::LiveSections::Dashboard {
                tasks_summary,
                leaderboards,
            };
            let slim = svc
                .cluster_live_sections(
                    &AuthContext::default(),
                    100.,
                    true,
                    Some(80.),
                    10.,
                    sections,
                )
                .await
                .unwrap();
            let mut expected = snapshot.payload.clone();
            let fields = expected.as_object_mut().unwrap();
            if !tasks_summary {
                fields.remove("tasks_summary");
            }
            if !leaderboards {
                fields.remove("leaderboards");
            }
            assert_eq!(slim.payload, expected);
            assert_eq!(slim.etag == snapshot.etag, tasks_summary && leaderboards);
        }
    }
    let p = &snapshot.payload;
    assert_eq!(p["maintenance"], true);
    assert_eq!(p["schedule"]["mode"], "focus");
    assert_eq!(
        p["online"]["role_counts"],
        json!({"planner":1,"prover":1,"verifier":1,"researcher":0})
    );
    assert_eq!(p["online"]["total_nodes"], 3);
    assert_eq!(p["online"]["provers"]["active_leased_nodes"], 1);
    assert_eq!(p["online"]["verifiers"]["busy_slots"], 2);
    assert_eq!(p["online"]["verifiers"]["total_slots"], 3);
    for (field, value) in [
        ("open_nodes", 1),
        ("leased_nodes", 1),
        ("verified_leaves", 1),
        ("tasks_active", 1),
    ] {
        assert_eq!(p["outcomes"][field], value);
    }
    assert_eq!(p["runtime"]["total_active_minutes"], 2.);
    assert_eq!(p["runtime"]["verify_pass_rate_pct"], 100.);
    assert_eq!(
        p["recent_activity"]["recent_verifications"][0].get("created_at"),
        None
    );
    assert!(p["recent_activity"]["recent_verifications"][0]
        .get("lean_error_digest")
        .is_none());
    assert_eq!(
        p["recent_activity"]["recent_completions"][0]["node_id"],
        "finished"
    );
    assert_eq!(
        p["tasks_summary"][0]["module_name"],
        "[redacted] + [redacted]"
    );
    for private in [
        "host-key",
        "member-key",
        "private tag",
        "private-slot",
        "private schedule",
        "capability data",
        "EPYC",
        "\"hardware\"",
        "\"hardware_at\"",
        "member_key",
        "claimed_by",
    ] {
        assert!(
            !p.to_string().contains(private),
            "public snapshot contained {private}"
        );
    }
    let public_worker = p["leaderboards"]["verifiers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["member_id"] == "Ada")
        .unwrap();
    assert!(public_worker.get("hardware").is_none());
    assert!(public_worker.get("hardware_at").is_none());
    // 公开榜单行不得携带原始 worker_id（#482 脱敏契约）。
    assert!(public_worker.get("worker_id").is_none());
    let private = svc
        .cluster_live(&member("planner", "Bo"), 100., false, Some(80.), 10.)
        .await
        .unwrap();
    assert_ne!(private.etag, snapshot.etag);
    assert_eq!(
        private.payload["tasks_summary"][0]["tags"],
        json!(["private tag"])
    );
    let private_worker = private.payload["leaderboards"]["verifiers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["worker_id"] == "online")
        .unwrap();
    assert!(private_worker.get("hardware").is_none());
    let unbound = AuthContext {
        member_id: None,
        ..member("prover", "unused")
    };
    let unbound_snapshot = svc
        .cluster_live(&unbound, 100., false, Some(80.), 10.)
        .await
        .unwrap();
    let unowned_worker = unbound_snapshot.payload["leaderboards"]["verifiers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["worker_id"] == "stale")
        .unwrap();
    assert!(unowned_worker.get("hardware").is_none());
    assert!(unowned_worker.get("hardware_at").is_none());
    let named_all = svc
        .cluster_live(&member("prover", "all"), 100., false, Some(80.), 10.)
        .await
        .unwrap();
    for worker in named_all.payload["leaderboards"]["verifiers"]
        .as_array()
        .unwrap()
    {
        assert!(worker.get("hardware").is_none());
        assert!(worker.get("hardware_at").is_none());
    }
    let admin = svc
        .cluster_live(&member("admin", "ops"), 100., false, Some(80.), 10.)
        .await
        .unwrap();
    let admin_worker = admin.payload["leaderboards"]["verifiers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["worker_id"] == "online")
        .unwrap();
    assert_eq!(admin_worker["hardware"]["cpu"]["model"], "EPYC");
    assert_eq!(admin_worker["hardware_at"], 99.);
    let host_operator = AuthContext {
        primary_role: Some("planner".into()),
        roles: ["planner".into()].into(),
        ..Default::default()
    };
    let operator = svc
        .cluster_live(&host_operator, 100., false, Some(80.), 10.)
        .await
        .unwrap();
    let operator_worker = operator.payload["leaderboards"]["verifiers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["worker_id"] == "online")
        .unwrap();
    assert_eq!(operator_worker["hardware"]["cpu"]["model"], "EPYC");
    let ada = svc
        .cluster_live(&member("prover", "Ada"), 100., false, Some(80.), 10.)
        .await
        .unwrap();
    let ada_worker = ada.payload["leaderboards"]["verifiers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["worker_id"] == "online")
        .unwrap();
    assert_eq!(ada_worker["hardware"]["cpu"]["logical_cores"], 32);
    let verifier = svc
        .cluster_live(
            &member("trusted_verifier", "V"),
            100.,
            false,
            Some(80.),
            10.,
        )
        .await
        .unwrap();
    assert_eq!(verifier.etag, snapshot.etag);
    db.seed(|s| {
        s.presence[0].last_seen_at = 99.;
        s.verifiers[0].last_heartbeat_at = 100.;
    });
    let stable = svc
        .cluster_live(&AuthContext::default(), 100.5, true, Some(80.), 11.)
        .await
        .unwrap();
    // Compare using the same online window (which is itself part of the payload).
    let baseline = svc
        .cluster_live(&AuthContext::default(), 100., true, Some(80.), 11.)
        .await
        .unwrap();
    assert_ne!(baseline.etag, stable.etag); // offline planner crosses the presence cutoff
    let same = svc
        .cluster_live(&AuthContext::default(), 100.1, true, Some(80.), 11.)
        .await
        .unwrap();
    assert_eq!(same.etag, stable.etag);
    db.seed(|s| s.tasks.push(task("another", "ACTIVE")));
    assert_ne!(
        svc.cluster_live(&AuthContext::default(), 100.5, true, Some(80.), 11.)
            .await
            .unwrap()
            .etag,
        stable.etag
    );
}
#[tokio::test]
async fn public_live_alerts_aggregate_operator_identifiers() {
    let db = repo();
    db.seed(|s| {
        s.verifiers.push(VerifierWorkerRecord {
            worker_id: "w-482-outdated".into(),
            worker_version: "2.0.0".into(),
            capabilities_json: "{}".into(),
            last_heartbeat_at: 99.,
            max_concurrency: 1,
            active_jobs: 0,
            ..Default::default()
        });
        // #482 review: telemetry groups carry raw worker_ids as JSON keys
        // (verification_attempts.worker_id); seed the real leak path so the
        // whole-payload assertion below covers queue_metrics.by_worker.
        s.telemetry.groups.by_worker.insert(
            "w-482-outdated".into(),
            AttemptGroup {
                samples: 1,
                ..Default::default()
            },
        );
        let mut n = node("demo", "n-482-lease", "LEASED");
        n.lease_expires_at = Some(110.);
        s.nodes.push(n);
    });
    let svc = LiveService::new(db.clone(), db.clone(), &config(), Default::default());
    let public = svc
        .cluster_live(&AuthContext::default(), 100., true, Some(80.), 10.)
        .await
        .unwrap();
    let alerts = public.payload["alerts"].as_array().unwrap();
    let outdated = alerts
        .iter()
        .find(|a| a["code"] == "WORKER_OUTDATED")
        .expect("outdated worker alert");
    let message = outdated["message"].as_str().unwrap();
    assert!(
        !message.contains("w-482-outdated"),
        "public alert must not carry the worker host key"
    );
    assert!(
        message.contains("1 个节点"),
        "public alert keeps the aggregate count"
    );
    let expiring = alerts
        .iter()
        .find(|a| a["code"] == "EXPIRING_LEASES")
        .expect("expiring lease alert");
    assert!(
        !expiring["message"]
            .as_str()
            .unwrap()
            .contains("n-482-lease"),
        "public alert must not carry internal node ids"
    );
    // #482：完整公开 payload 不得残留成员 worker 标识——leaderboards.verifiers
    // 曾无条件把原始 worker_id 写入公开榜单（本 fixture 的 w-482-outdated）。
    assert!(
        !public.payload.to_string().contains("w-482-outdated"),
        "public payload must not carry the worker id anywhere"
    );
    let public_board = public.payload["leaderboards"]["verifiers"]
        .as_array()
        .unwrap();
    assert!(
        !public_board.is_empty(),
        "public verifier board stays available"
    );
    assert!(
        public_board.iter().all(|w| w.get("worker_id").is_none()),
        "public verifier rows must not carry raw worker_id"
    );
    assert!(
        public_board.iter().all(|w| w.get("status").is_some()),
        "public verifier rows keep operational status"
    );
    // queue_metrics.by_worker keys are raw worker_ids: the public projection
    // drops the dimension entirely.
    assert!(
        public.payload["online"]["verifiers"]["queue_metrics"]["by_worker"]
            .as_object()
            .unwrap()
            .is_empty(),
        "public queue_metrics must not carry the by_worker dimension"
    );
    let private = svc
        .cluster_live(&member("planner", "Bo"), 100., false, Some(80.), 10.)
        .await
        .unwrap();
    let private_alerts = private.payload["alerts"].as_array().unwrap();
    let private_outdated = private_alerts
        .iter()
        .find(|a| a["code"] == "WORKER_OUTDATED")
        .unwrap();
    assert!(
        private_outdated["message"]
            .as_str()
            .unwrap()
            .contains("w-482-outdated"),
        "private view keeps the operator action list"
    );
    // The private view keeps the full by_worker telemetry.
    assert_eq!(
        private.payload["online"]["verifiers"]["queue_metrics"]["by_worker"]
            .as_object()
            .unwrap()
            .get("w-482-outdated")
            .unwrap()["samples"],
        1,
        "private view keeps the full by_worker telemetry"
    );
}

#[test]
fn etag_matches_python_and_ignores_only_poll_fields() {
    let mut p = json!({"runtime":{"server_time":10.,"uptime_seconds":2},"online":{
        "planners":{"members":[{"last_seen_at":10,"last_action":"view"}]},
        "provers":{"members":[{"last_seen_at":10,"last_action":"claim"}]},
        "verifiers":{"workers":[{"last_heartbeat_at":10}],"queued":{"count":1,"age":5}}},"name":"算","fraction":0.00001});
    let etag = live::snapshot_etag(&p, true);
    assert_eq!(
        etag,
        "W/\"53087f805e7c5ac76cdb0b87314a08bee9665d8cf8e6ece5fdfc86380382aa9c\""
    );
    p["runtime"]["server_time"] = json!(11);
    p["runtime"]["uptime_seconds"] = json!(3);
    p["online"]["planners"]["members"][0] = json!({"last_seen_at":11,"last_action":"another"});
    p["online"]["provers"]["members"][0]["last_seen_at"] = json!(11);
    p["online"]["verifiers"]["workers"][0]["last_heartbeat_at"] = json!(11);
    p["online"]["verifiers"]["queued"]["age"] = json!(8);
    assert_eq!(live::snapshot_etag(&p, true), etag);
    assert_ne!(live::snapshot_etag(&p, false), etag);
    p["online"]["provers"]["members"][0]["last_action"] = json!("submit");
    assert_ne!(live::snapshot_etag(&p, true), etag);
}
#[tokio::test]
async fn storage_errors_preserve_domain_categories() {
    let db = repo();
    let registry = ServiceRegistry::new(db.clone(), db.clone(), config(), Default::default());
    db.fail_next(DataError::PoolTimeout("busy".into()));
    assert!(matches!(
        registry
            .live
            .cluster_live(&AuthContext::default(), 100., true, None, 30.)
            .await,
        Err(DomainError::ServiceUnavailable(_))
    ));
    db.fail_next(DataError::Conflict("conflict".into()));
    assert!(matches!(
        registry
            .workbench
            .list_tasks(&member("admin", "Ada"), 100., Default::default())
            .await,
        Err(DomainError::Conflict(_))
    ));
    db.fail_next(DataError::Decode("corrupt".into()));
    assert!(matches!(
        resolve(&registry.auth, "member-key").await,
        Err(DomainError::Internal(_))
    ));
}

#[tokio::test]
async fn public_route_fallback_does_not_authorize_private_requests() {
    let svc = AuthService::new(repo(), config());
    let public = svc
        .authorize(Credentials::Bearer("unknown"), ReadRoute::ModelTiers, 100.)
        .await
        .unwrap();
    assert!(!public.authenticated());
    assert!(matches!(
        svc.authorize(Credentials::Bearer("unknown"), ReadRoute::PrivateLive, 100.)
            .await,
        Err(DomainError::Unauthorized(_))
    ));
    assert!(matches!(
        svc.authorize(
            Credentials::Bearer("pmx_example"),
            ReadRoute::ModelTiers,
            100.
        )
        .await,
        Err(DomainError::Forbidden(_))
    ));
}

#[tokio::test]
async fn projects_read_allows_anonymous_and_unbound_web_only() {
    let db = repo();
    db.seed(|s| {
        s.github_members.push(GitHubMemberRecord {
            github_id: 1,
            member_id: "Ada".into(),
            roles: vec!["prover".into()],
            ..Default::default()
        });
        s.github_members.push(GitHubMemberRecord {
            github_id: 2,
            member_id: "Vera".into(),
            roles: vec!["verifier".into()],
            ..Default::default()
        });
        s.github_members.push(GitHubMemberRecord {
            github_id: 3,
            member_id: "Removed".into(),
            roles: vec![],
            ..Default::default()
        });
        for (key, github_id, expires_at) in [
            ("pm_web_unbound", 99, 200.),
            ("pm_web_bound", 1, 200.),
            ("pm_web_verifier", 2, 200.),
            ("pm_web_removed", 3, 200.),
            ("pm_web_expired", 99, 50.),
        ] {
            s.github_sessions.insert(
                hash(key),
                GitHubSessionRecord {
                    github_id,
                    expires_at,
                    ..Default::default()
                },
            );
        }
        s.prover_instances.insert(
            hash("pm_inst_live"),
            ProverInstanceRecord {
                member_id: "Ada".into(),
                agent_id: "Ada:1".into(),
                enabled: true,
                issuer_hash: Some(hash("member-key")),
                last_seen_at: Some(90.),
                ..Default::default()
            },
        );
    });
    let mut cfg = config();
    cfg.members.insert(
        "verifier-key".into(),
        StaticMember {
            member_id: "Vera".into(),
            roles: vec!["verifier".into()],
        },
    );
    let svc = AuthService::new(db.clone(), cfg);

    let anon = svc
        .authorize(Credentials::Anonymous, ReadRoute::ProjectsRead, 100.)
        .await
        .unwrap();
    assert!(!anon.authenticated() && anon.member_id.is_none());

    // Anonymous browsing on ProjectsRead works even when public_dashboard is false.
    let closed = AuthService::new(db, StaticTokenConfig::default());
    let anon_closed = closed
        .authorize(Credentials::Anonymous, ReadRoute::ProjectsRead, 100.)
        .await
        .unwrap();
    assert!(!anon_closed.authenticated() && anon_closed.member_id.is_none());

    let unbound = svc
        .authorize(
            Credentials::Bearer("pm_web_unbound"),
            ReadRoute::ProjectsRead,
            100.,
        )
        .await
        .unwrap();
    assert!(!unbound.authenticated() && unbound.member_id.is_none());
    let denied = svc
        .authorize(
            Credentials::Bearer("pm_web_unbound"),
            ReadRoute::Tasks,
            100.,
        )
        .await;
    assert!(matches!(denied, Err(DomainError::Unauthorized(_))));

    let bound = svc
        .authorize(
            Credentials::Bearer("pm_web_bound"),
            ReadRoute::ProjectsRead,
            100.,
        )
        .await
        .unwrap();
    assert_eq!(bound.member_id.as_deref(), Some("Ada"));

    let static_member = svc
        .authorize(
            Credentials::Bearer("member-key"),
            ReadRoute::ProjectsRead,
            100.,
        )
        .await
        .unwrap();
    assert_eq!(static_member.member_id.as_deref(), Some("Ada"));

    for bad in [
        "unknown",
        "pm_dev_missing",
        "pm_web_removed",
        "pm_web_expired",
        "pm_web_missing",
    ] {
        let res = svc
            .authorize(Credentials::Bearer(bad), ReadRoute::ProjectsRead, 100.)
            .await;
        assert!(
            matches!(res, Err(DomainError::Unauthorized(_))),
            "expected 401 for {bad}"
        );
    }

    for key in [
        "host-key",
        "pmx_example",
        "pm_inst_live",
        "verifier-key",
        "pm_web_verifier",
    ] {
        let res = svc
            .authorize(Credentials::Bearer(key), ReadRoute::ProjectsRead, 100.)
            .await;
        assert!(
            matches!(res, Err(DomainError::Forbidden(_))),
            "expected 403 for {key}"
        );
    }
}

#[tokio::test]
async fn dependency_and_pause_state_limit_ready_open_nodes() {
    let db = repo();
    db.seed(|s| {
        s.tasks.push(task("dependencies", "ACTIVE"));
        let mut waiting = node("dependencies", "waiting", "OPEN");
        waiting.depends_on.push("dependency".into());
        let mut paused = node("dependencies", "paused", "OPEN");
        paused.dispatch_paused = true;
        s.nodes.extend([
            waiting,
            node("dependencies", "dependency", "NEEDS_REPLAN"),
            paused,
        ]);
    });
    let svc = WorkbenchService::new(db.clone(), TierConfig::default());
    let ctx = member("prover", "Ada");
    let before = svc
        .list_tasks(&ctx, 100., Default::default())
        .await
        .unwrap();
    assert_eq!(before[0]["open_nodes"], 1);
    assert_eq!(before[0]["needs_replan_nodes"], 1);
    assert_eq!(before[0]["paused_count"], 1);
    let overview = svc
        .get_task_overview(&ctx, 100., "dependencies")
        .await
        .unwrap();
    let paused = overview["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|node| node["node_id"] == "paused")
        .unwrap();
    assert_eq!(paused["status"], "OPEN");
    assert_eq!(paused["dispatch_paused"], true);
    assert_eq!(before[0]["solvability"]["ready_open_nodes"], 0);
    db.seed(|s| s.nodes[1].status = "DECOMPOSED".into());
    let after = svc
        .list_tasks(
            &ctx,
            100.,
            TaskQuery {
                ready_only: true,
                managed_only: false,
            },
        )
        .await
        .unwrap();
    assert_eq!(after[0]["solvability"]["ready_open_nodes"], 1);
}

#[tokio::test]
async fn health_and_notice_query_contract() {
    let db = repo();
    let svc = LiveService::new(db.clone(), db.clone(), &config(), Default::default());
    let anonymous = AuthContext::default();
    let reader = member("prover", "Ada");
    assert!(matches!(
        svc.health_for(&anonymous).await,
        Err(DomainError::Unauthorized(_))
    ));
    let health = svc.health_for(&reader).await.unwrap();
    assert_eq!(health["api_mode"], "headless");
    assert_eq!(health["database_backend"], "postgresql");
    db.fail_next(DataError::PoolTimeout("busy".into()));
    assert!(matches!(
        svc.health_for(&reader).await,
        Err(DomainError::ServiceUnavailable(_))
    ));
    for (after, unread) in [(Some("-1"), None), (None, Some("invalid"))] {
        assert!(matches!(
            svc.notice_page(&anonymous, 100., true, after, unread).await,
            Err(DomainError::BadRequest(_))
        ));
    }
    let page = svc
        .notice_page(&reader, 100., true, Some("42"), Some("1"))
        .await
        .unwrap();
    assert_eq!(page, json!({"notices":[],"next_cursor":42}));
}

#[tokio::test]
async fn compact_inventory_preserves_the_dashboard_and_ignores_client_counts() {
    for (modules, l2) in [(0, 0), (2, 0), (0, 3), (1, 2)] {
        let mut caps = json!({
            "toolchain":"lean", "kinds":["L1","L2","AXIOMS"], "protocol_version":1,
            "modules":vec!["Mathlib";modules], "l2_modules":vec!["Std";l2],
            "module_builds":{"Mathlib":"v1"}, "cached_overlays":(0..11).collect::<Vec<_>>(),
            "module_count":999, "l2_module_count":999,"cached_overlay_count":999
        });
        let worker = VerifierWorkerRecord {
            worker_id: "demo".into(),
            backend: "lean".into(),
            trusted: true,
            last_heartbeat_at: 98.,
            max_concurrency: 3,
            capabilities_json: caps.to_string(),
            ..Default::default()
        };
        let seed = |w| {
            let db = repo();
            db.seed(|s| s.verifiers.push(w));
            LiveService::new(db.clone(), db, &config(), Default::default())
        };
        let baseline = seed(worker.clone());
        let counts = LiveInventoryCounts::from_capabilities(&caps);
        for key in ["modules", "l2_modules", "module_builds"] {
            caps.as_object_mut().unwrap().remove(key);
        }
        caps["cached_overlays"].as_array_mut().unwrap().truncate(8);
        let projected = seed(VerifierWorkerRecord {
            capabilities_json: caps.to_string(),
            live_inventory: Some(counts),
            ..worker
        });
        for public in [true, false] {
            let who = member("planner", "Bo");
            let raw = baseline
                .cluster_live(&who, 100., public, None, 10.)
                .await
                .unwrap();
            let reduced = projected
                .cluster_live(&who, 100., public, None, 10.)
                .await
                .unwrap();
            assert_eq!(raw.etag, reduced.etag);
            assert_eq!(
                serde_json::to_vec(&raw.payload).unwrap(),
                serde_json::to_vec(&reduced.payload).unwrap()
            );
            let row = &reduced.payload["leaderboards"]["verifiers"][0];
            if public {
                assert!(row.get("cached_overlays").is_none());
            } else {
                assert_eq!(row["module_count"], modules);
                assert_eq!(row["l2_module_count"], l2);
                assert_eq!(row["cached_overlay_count"], 11);
                assert_eq!(row["cached_overlays"], json!([0, 1, 2, 3, 4, 5, 6, 7]));
            }
        }
    }
}
