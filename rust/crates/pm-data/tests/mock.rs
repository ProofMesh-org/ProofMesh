mod common;
use pm_data::{
    mock::{MockContributionSession, MockFailure},
    DataError, MockRepo, PgPoolConfig, SystemRepository, TaskRepository,
};
use pm_domain::*;

fn runtime() -> RuntimeInfo {
    RuntimeInfo {
        service: SERVICE_NAME.into(),
        version: HOST_VERSION.into(),
        api_mode: "headless".into(),
        database_backend: "postgresql".into(),
        backend: "lean".into(),
        verifier_mode: "remote".into(),
        public_dashboard: true,
        auth_required: true,
        github_login: true,
        endpoints: Default::default(),
    }
}
#[test]
fn error_mapping() {
    use DataError::*;
    let msg = || "detail".to_string();
    for (err, expected) in [
        (NotFound(msg()), DomainError::NotFound(msg())),
        (Conflict(msg()), DomainError::Conflict(msg())),
        (PoolTimeout(msg()), DomainError::ServiceUnavailable(msg())),
        (Unavailable(msg()), DomainError::ServiceUnavailable(msg())),
        (Query(msg()), DomainError::Internal(msg())),
        (Decode(msg()), DomainError::Internal(msg())),
    ] {
        assert_eq!(err.into_domain(), expected)
    }
}
#[test]
fn schema_names() {
    for name in ["pm_test_1", "_private", "CaseSensitive"] {
        assert!(PgPoolConfig::default().with_schema(name).validate().is_ok())
    }
    for name in [
        "",
        "a b",
        "a\"b",
        "x; DROP TABLE tasks",
        "0schema",
        "a.b",
        &"s".repeat(64),
    ] {
        assert!(PgPoolConfig::default()
            .with_schema(name)
            .validate()
            .is_err())
    }
}
#[tokio::test]
async fn faults_are_shared_and_consumed_once() {
    let repo = MockRepo::new(runtime());
    assert!(repo.is_wired());
    for err in [
        DataError::PoolTimeout("busy".into()),
        DataError::Conflict("duplicate".into()),
    ] {
        repo.clone().fail_next(err.clone());
        assert_eq!(repo.get_task("missing").await, Err(err));
        assert_eq!(repo.runtime_info().unwrap(), runtime());
    }
}
#[tokio::test]
async fn mock_read_contract() {
    let repo = MockRepo::new(runtime());
    repo.seed(|s| {
        s.tasks.push(TaskRecord {
            task_id: "t".into(),
            module_name: "Demo".into(),
            status: "ACTIVE".into(),
            backend: "lean".into(),
            owner_planner: Some("owner".into()),
            co_planners: vec!["co".into()],
            priority: 10,
            tags: vec!["demo".into()],
            dispatch_enabled: true,
            imports: vec!["Mathlib".into()],
            frozen_statement: "True".into(),
            merged_source: Some("merged".into()),
            ..Default::default()
        });
        s.pending_replan_proposals.insert("t".into(), 1);
        for (seq, (id, status)) in [
            ("root", "VERIFIED"),
            ("expired", "LEASED"),
            ("live", "LEASED"),
            ("done", "VERIFIED"),
            ("paused", "NEEDS_REPLAN"),
            ("pruned", "PRUNED"),
        ]
        .into_iter()
        .enumerate()
        {
            s.nodes.push(NodeSummaryRecord {
                task_id: "t".into(),
                node_id: id.into(),
                status: status.into(),
                seq: seq as i64,
                version: 1,
                parent_node_id: (seq > 0).then(|| "root".into()),
                lease_expires_at: match id {
                    "expired" => Some(100.),
                    "live" => Some(101.),
                    _ => None,
                },
                depends_on: vec!["root".into()],
                lease_epoch: 2,
                model_id: "model".into(),
                harness: Some("cli".into()),
                claimed_by: Some("Ada:1".into()),
                dispatch_paused: id == "paused",
                ..Default::default()
            })
        }
        for (id, node_id, version, failure_class) in [
            (1, "expired", 1, "LOCAL_STUCK"),
            (2, "expired", 1, "MISSING_LEMMA"),
            (3, "expired", 1, "LOCAL_STUCK"),
            (4, "expired", 0, "STALE"),
            (5, "done", 1, "CLOSED"),
            (6, "live", 1, "BUSY"),
        ] {
            s.failure_history.push(MockFailure {
                id,
                node_id: node_id.into(),
                version,
                failure_class: failure_class.into(),
            });
        }
        s.maintenance = MaintenanceState {
            enabled: true,
            updated_at: 65.,
        };
        for (id, name, time) in [(1, "Ada", 90.), (2, "old", 89.)] {
            s.presence.push(MemberPresenceRecord {
                member_key: name.into(),
                role: "prover".into(),
                roles: vec!["prover".into()],
                harness: "cli".into(),
                model_id: "model".into(),
                last_seen_at: time,
                last_action: if id == 1 { "heartbeat" } else { "old" }.into(),
            });
        }
        s.capacity.workers.insert(
            "worker".into(),
            WorkerDispatchRecord {
                advanced: true,
                cooldown_reason: Some("MANUAL".into()),
                cooldown_note: Some("note".into()),
                selfcheck_due_at: Some(120.),
                selfcheck_at: Some(90.),
                selfcheck_result: Some("{}".into()),
                selfcheck_challenge: Some("{}".into()),
                ..Default::default()
            },
        );
        s.verifiers.push(VerifierWorkerRecord {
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
            manual_cooldown_until: None,
        });
        s.verifications.push(RecentVerificationRecord {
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
            verifiable_fact: "verified".into(),
        });
        for (node, outcome, end, last, active, tokens) in [
            ("done", "VERIFIED", Some(88.), 88., 6., 1500),
            ("live", "ACTIVE", None, 92., 3., 0),
        ] {
            s.sessions.push(MockContributionSession {
                lease_epoch: 2,
                last_activity_at: last,
                record: RecentCompletionRecord {
                    node_id: node.into(),
                    task_id: "t".into(),
                    member_key: "Ada".into(),
                    outcome: outcome.into(),
                    model_id: "model".into(),
                    harness: "cli".into(),
                    ended_at: end,
                    active_seconds: active,
                    reported_total_tokens: tokens,
                },
            })
        }
        let notice = SiteNoticeRecord {
            id: 1,
            publisher: "host".into(),
            request_key: "one".into(),
            audience: "human".into(),
            body: "hello".into(),
            level: "info".into(),
            public: true,
            action: "inform".into(),
            created_at: 80.,
            starts_at: 90.,
            ..Default::default()
        };
        for id in 1..=5 {
            s.notices.push((
                SiteNoticeRecord {
                    id,
                    public: id != 2,
                    starts_at: if id == 5 { 101. } else { 90. },
                    expires_at: (id == 3).then_some(100.),
                    ..notice.clone()
                },
                (id == 4).then_some(95.),
            ))
        }
        s.notices.push((
            SiteNoticeRecord {
                id: 7,
                audience: "agent".into(),
                action: "focus".into(),
                body: "focus".into(),
                task_id: Some("t".into()),
                starts_at: 95.,
                deadline: Some(105.),
                expires_at: Some(110.),
                ..notice.clone()
            },
            None,
        ));
        s.notices.push((
            SiteNoticeRecord {
                id: 8,
                audience: "agent".into(),
                action: "pause".into(),
                body: "planned".into(),
                task_id: None,
                starts_at: 115.,
                deadline: Some(120.),
                expires_at: Some(130.),
                ..notice
            },
            None,
        ));
        s.acknowledged_notices.insert((1, "Ada".into()));
        let token = MemberTokenRecord {
            token_id: "id".into(),
            member_id: "Ada".into(),
            role: "prover".into(),
            roles: vec!["prover".into()],
            created_at: 50.,
            last_used_at: Some(60.),
        };
        s.tokens.insert("token".into(), (token.clone(), None));
        s.tokens.insert("revoked".into(), (token, Some(90.)));
        s.github_policy = GitHubPolicyRecord {
            enforced: true,
            legacy_deadline: Some(200.),
        };
        s.github_members.push(GitHubMemberRecord {
            github_id: 42,
            login: "ada-gh".into(),
            member_id: "Ada".into(),
            roles: vec!["prover".into()],
            joined_at: 40.,
            legacy_blocked: true,
        });
        s.github_sessions.insert(
            "session".into(),
            GitHubSessionRecord {
                github_id: 42,
                login: "session-login".into(),
                expires_at: 101.,
                member: None,
            },
        );
        s.github_devices.insert(
            "device".into(),
            GitHubDeviceRecord {
                id: 1,
                github_id: 42,
                name: "laptop".into(),
                role: "prover".into(),
                member: None,
            },
        );
        s.prover_instances.insert(
            "instance".into(),
            ProverInstanceRecord {
                member_id: "Ada".into(),
                slot: 1,
                agent_id: "Ada:1".into(),
                enabled: true,
                issuer_hash: Some("device".into()),
                last_seen_at: Some(90.),
            },
        );
        s.prover_instances.insert(
            "disabled".into(),
            ProverInstanceRecord {
                member_id: "Ada".into(),
                slot: 2,
                agent_id: "Ada:2".into(),
                enabled: false,
                issuer_hash: Some("device".into()),
                last_seen_at: Some(89.),
            },
        );
    });
    common::check(&repo).await;
}

#[tokio::test]
async fn pg_system_metadata_is_available_before_the_first_connection() {
    let pool = pm_data::PgPoolHandle::connect_lazy(&PgPoolConfig::default()).unwrap();
    let repo = pm_data::PgSystemRepository::new(pool, runtime());
    assert!(repo.is_wired());
    assert_eq!(repo.runtime_info().unwrap(), runtime());
}
