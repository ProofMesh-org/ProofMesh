//! Shared expectations for equivalent mock and canonical PostgreSQL fixtures.
use pm_data::{AuthRepository, ClusterRepository, TaskRepository};
use pm_domain::*;

pub async fn check(repo: &(impl AuthRepository + ClusterRepository + TaskRepository)) {
    repo.health_check().await.unwrap();
    let summary = TaskSummaryRecord {
        task_id: "t".into(),
        module_name: "Demo".into(),
        status: "ACTIVE".into(),
        backend: "lean".into(),
        owner_planner: Some("owner".into()),
        co_planners: vec!["co".into()],
        priority: 10,
        tags: vec!["demo".into()],
        dispatch_enabled: true,
        open_nodes: 1,
        leased_nodes: 1,
        verified_leaves: 1,
        total_leaves: 4,
        needs_replan_nodes: 1,
        paused_count: 1,
        pending_replan_proposals: 1,
        recent_activity_at: Some(92.),
    };
    for member in [None, Some("owner"), Some("co")] {
        assert_eq!(
            repo.task_summaries(
                100.,
                &TaskListFilter {
                    managed_member: member.map(String::from)
                }
            )
            .await
            .unwrap(),
            vec![summary.clone()]
        );
    }
    assert!(repo
        .task_summaries(
            100.,
            &TaskListFilter {
                managed_member: Some("other".into())
            }
        )
        .await
        .unwrap()
        .is_empty());
    let task = repo.get_task("t").await.unwrap().unwrap();
    assert_eq!(task.imports, ["Mathlib"]);
    assert_eq!(task.frozen_statement, "True");
    assert!(repo.get_task("missing").await.unwrap().is_none());
    let nodes = repo.list_task_nodes("t", 100.).await.unwrap();
    assert_eq!(nodes.len(), 6);
    assert_eq!(nodes[1].status, "OPEN");
    assert_eq!(nodes[1].depends_on, ["root"]);
    assert_eq!(
        repo.list_task_nodes("t", 99.).await.unwrap()[1].status,
        "LEASED"
    );
    assert!(repo
        .task_failure_history("t", 99.)
        .await
        .unwrap()
        .is_empty());
    assert!(repo
        .task_failure_history("other", 100.)
        .await
        .unwrap()
        .is_empty());
    assert_eq!(
        repo.task_failure_history("t", 100.).await.unwrap(),
        vec![
            TaskFailureClassRecord {
                node_id: "expired".into(),
                failure_class: "LOCAL_STUCK".into(),
                count: 2,
                latest_id: 3
            },
            TaskFailureClassRecord {
                node_id: "expired".into(),
                failure_class: "MISSING_LEMMA".into(),
                count: 1,
                latest_id: 2
            },
        ]
    );
    let snapshot = repo.cluster_live_snapshot(100., 10.).await.unwrap();
    let public = repo.live_projection(100., 10., false).await.unwrap();
    let private = repo.live_projection(100., 10., true).await.unwrap();
    let board = repo.leaderboard_projection(100., 10.).await.unwrap();
    assert_eq!(board.presence, public.presence);
    assert_eq!(board.active_leases, public.active_leases);
    assert_eq!(board.researchers, public.researchers);
    assert_eq!(board.tasks, public.tasks);
    assert_eq!(board.totals, public.totals);
    assert_eq!(board.contributions, public.contributions);
    let online = repo.online_projection(100., 10.).await.unwrap();
    assert_eq!(online.presence, public.presence);
    assert_eq!(online.active_leases, public.active_leases);
    assert_eq!(online.researchers, public.researchers);
    assert_eq!(online.verifiers, public.verifiers);
    assert_eq!(online.capacity.host, public.capacity.host);
    let slim = repo
        .live_projection_with_details(100., 10., true, false)
        .await
        .unwrap();
    assert!(slim.task_nodes.is_empty() && slim.task_failures.is_empty());
    assert_eq!(slim.tasks, private.tasks);
    assert!(public.task_failures.is_empty());
    assert_eq!(
        private.task_failures["t"],
        repo.task_failure_history("t", 100.).await.unwrap()
    );
    assert_eq!(public.task_nodes, private.task_nodes);
    assert_eq!(
        private.task_nodes["t"],
        repo.list_task_nodes("t", 100.).await.unwrap()
    );
    let worker = &private.capacity.workers["worker"];
    assert!(worker.advanced);
    assert_eq!(worker.cooldown_reason.as_deref(), Some("MANUAL"));
    assert_eq!(worker.cooldown_note.as_deref(), Some("note"));
    assert_eq!(worker.selfcheck_due_at, Some(120.));
    assert_eq!(worker.selfcheck_at, Some(90.));
    assert_eq!(worker.selfcheck_result.as_deref(), Some("{}"));
    assert_eq!(worker.selfcheck_challenge.as_deref(), Some("{}"));
    assert_eq!(
        public.capacity.workers["worker"],
        WorkerDispatchRecord {
            cooldown_reason: None,
            cooldown_note: None,
            selfcheck_due_at: None,
            selfcheck_at: None,
            selfcheck_result: None,
            selfcheck_challenge: None,
            ..worker.clone()
        }
    );
    assert!(snapshot.capacity.workers.is_empty());
    assert!(snapshot.task_nodes.is_empty() && snapshot.task_failures.is_empty());
    assert_eq!(snapshot.tasks, vec![summary]);
    assert_eq!(
        snapshot.totals,
        ClusterTotalsRecord {
            tasks_merged: 1,
            verification_runs: 1,
            verification_runs_passed: 1,
            verification_ms_total: 41.,
            active_seconds_total: 9.
        }
    );
    assert_eq!(
        snapshot.maintenance,
        MaintenanceState {
            enabled: true,
            updated_at: 65.
        }
    );
    assert_eq!(snapshot.maintenance, repo.maintenance().await.unwrap());
    assert_eq!(
        snapshot.schedule,
        SchedulePolicyRecord {
            generation: 7,
            mode: "focus".into(),
            task_id: Some("t".into()),
            deadline: Some(105.),
            body: Some("focus".into()),
            starts_at: Some(95.),
            expires_at: Some(110.)
        }
    );
    let expired = repo.schedule_policy(110.).await.unwrap();
    assert_eq!(
        (expired.generation, expired.mode.as_str(), expired.task_id),
        (7, "normal", None)
    );
    assert_eq!(
        snapshot.presence,
        vec![MemberPresenceRecord {
            member_key: "Ada".into(),
            role: "prover".into(),
            roles: vec!["prover".into()],
            harness: "cli".into(),
            model_id: "model".into(),
            last_seen_at: 90.,
            last_action: "heartbeat".into()
        }]
    );
    assert_eq!(
        snapshot.active_leases,
        vec![ActiveLeaseRecord {
            node_id: "live".into(),
            task_id: "t".into(),
            claimed_by: Some("Ada:1".into()),
            model_id: "model".into(),
            harness: Some("cli".into()),
            lease_expires_at: 101.,
            lease_epoch: 2,
            member_key: Some("Ada".into()),
            last_seen_at: Some(90.),
            last_action: "heartbeat".into(),
            model_family: None
        }]
    );
    assert_eq!(
        snapshot.verifiers,
        vec![VerifierWorkerRecord {
            worker_id: "worker".into(),
            trusted: true,
            member_id: Some("Ada".into()),
            backend: "lean".into(),
            worker_version: "v1".into(),
            max_concurrency: 2,
            active_jobs: 1,
            capabilities_json: "{}".into(),
            live_inventory: None,
            last_heartbeat_at: 92.,
            memory_tier: "16g".into(),
            available_memory_bytes: Some(5000000000),
            hardware: None,
            hardware_at: None,
            jobs_completed: 5,
            jobs_failed: 1,
            jobs_failed_env: 2,
            jobs_failed_resource: 1,
            jobs_failed_transport: 0,
            total_compile_ms: 1234,
            cooldown_until: Some(88.),
            manual_cooldown_until: None
        }]
    );
    assert_eq!(
        snapshot.recent_verifications,
        vec![RecentVerificationRecord {
            run_id: 1,
            node_id: "done".into(),
            task_id: "t".into(),
            tier: "L1".into(),
            backend: "lean".into(),
            ok: true,
            guard_ok: true,
            duration_ms: 41,
            peak_rss_mb: Some(128.5),
            lean_error_digest: "ok".into(),
            verifiable_fact: "verified".into()
        }]
    );
    assert_eq!(
        snapshot.recent_completions,
        vec![RecentCompletionRecord {
            node_id: "done".into(),
            task_id: "t".into(),
            member_key: "Ada".into(),
            outcome: "VERIFIED".into(),
            model_id: "model".into(),
            harness: "cli".into(),
            ended_at: Some(88.),
            active_seconds: 6.,
            reported_total_tokens: 1500
        }]
    );
    let notices = repo
        .notice_feed(
            100.,
            &NoticeFeedQuery {
                public_only: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(
        notices,
        vec![SiteNoticeRecord {
            id: 1,
            publisher: "host".into(),
            request_key: "one".into(),
            audience: "human".into(),
            body: "hello".into(),
            level: "info".into(),
            public: true,
            action: "inform".into(),
            task_id: None,
            created_at: 80.,
            starts_at: 90.,
            expires_at: None,
            deadline: None
        }]
    );
    let all_human: Vec<i64> = repo
        .notice_feed(100., &NoticeFeedQuery::default())
        .await
        .unwrap()
        .into_iter()
        .map(|n| n.id)
        .collect();
    assert_eq!(all_human, vec![2, 1]);
    let after_one: Vec<i64> = repo
        .notice_feed(
            100.,
            &NoticeFeedQuery {
                after_id: 1,
                latest: false,
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .into_iter()
        .map(|n| n.id)
        .collect();
    assert_eq!(after_one, vec![2]);
    let unread_ada: Vec<i64> = repo
        .notice_feed(
            100.,
            &NoticeFeedQuery {
                unread_only: true,
                member: Some("Ada".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .into_iter()
        .map(|n| n.id)
        .collect();
    assert_eq!(unread_ada, vec![2]);
    let agent_feed: Vec<i64> = repo
        .notice_feed(
            100.,
            &NoticeFeedQuery {
                audience: "agent".into(),
                latest: false,
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .into_iter()
        .map(|n| n.id)
        .collect();
    assert_eq!(agent_feed, vec![7, 8]);
    assert_eq!(
        repo.member_token("token").await.unwrap(),
        Some(MemberTokenRecord {
            token_id: "id".into(),
            member_id: "Ada".into(),
            role: "prover".into(),
            roles: vec!["prover".into()],
            created_at: 50.,
            last_used_at: Some(60.)
        })
    );
    assert!(repo.member_token("revoked").await.unwrap().is_none());
    assert_eq!(
        repo.github_policy().await.unwrap(),
        GitHubPolicyRecord {
            enforced: true,
            legacy_deadline: Some(200.)
        }
    );
    let member = GitHubMemberRecord {
        github_id: 42,
        login: "ada-gh".into(),
        member_id: "Ada".into(),
        roles: vec!["prover".into()],
        joined_at: 40.,
        legacy_blocked: true,
    };
    assert_eq!(
        repo.github_member("aDA").await.unwrap(),
        Some(member.clone())
    );
    assert_eq!(
        repo.github_session("session", 100.).await.unwrap(),
        Some(GitHubSessionRecord {
            github_id: 42,
            login: "session-login".into(),
            expires_at: 101.,
            member: Some(member.clone())
        })
    );
    assert!(repo
        .github_session("session", 101.)
        .await
        .unwrap()
        .is_none());
    assert_eq!(
        repo.github_device("device").await.unwrap(),
        Some(GitHubDeviceRecord {
            id: 1,
            github_id: 42,
            name: "laptop".into(),
            role: "prover".into(),
            member: Some(member)
        })
    );
    assert_eq!(
        repo.prover_instance("instance").await.unwrap(),
        Some(ProverInstanceRecord {
            member_id: "Ada".into(),
            slot: 1,
            agent_id: "Ada:1".into(),
            enabled: true,
            issuer_hash: Some("device".into()),
            last_seen_at: Some(90.)
        })
    );
    assert_eq!(
        repo.prover_instance("disabled").await.unwrap(),
        Some(ProverInstanceRecord {
            member_id: "Ada".into(),
            slot: 2,
            agent_id: "Ada:2".into(),
            enabled: false,
            issuer_hash: Some("device".into()),
            last_seen_at: Some(89.)
        })
    );
    assert!(repo.prover_instance("missing").await.unwrap().is_none());
}
