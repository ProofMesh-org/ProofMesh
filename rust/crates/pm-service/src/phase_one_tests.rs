use super::*;
use auth::{AuthContext, Credentials, ReadRoute, StaticMember, StaticTokenConfig};
use live::tiers::{classify_model, TierConfig};
use pm_data::{mock::MockContributionSession, DataError, MockRepo};
use pm_domain::*;
use serde_json::json;
use sha2::{Digest, Sha256};
use workbench::TaskQuery;

fn repo() -> MockRepo {
    MockRepo::new(RuntimeInfo {
        service: "ProofMesh".into(),
        version: HOST_VERSION.into(),
        api_mode: "headless".into(),
        database_backend: "postgresql".into(),
        backend: "lean".into(),
        verifier_mode: "remote".into(),
        public_dashboard: true,
        auth_required: true,
        github_login: true,
        endpoints: Default::default(),
    })
}
fn config() -> StaticTokenConfig {
    StaticTokenConfig {
        public_dashboard: true,
        github_login: true,
        host_token: Some("host-key".into()),
        members: [(
            "member-key".into(),
            StaticMember {
                member_id: "Ada".into(),
                roles: vec!["prover".into()],
            },
        )]
        .into(),
        ..Default::default()
    }
}
fn hash(key: &str) -> String {
    hex::encode(Sha256::digest(key.as_bytes()))
}
fn member(role: &str, id: &str) -> AuthContext {
    AuthContext {
        primary_role: Some(role.into()),
        roles: [role.into()].into(),
        member_id: Some(id.into()),
        ..Default::default()
    }
}
async fn resolve(svc: &AuthService<MockRepo>, key: &str) -> Result<AuthContext, DomainError> {
    svc.resolve_identity(Credentials::Bearer(key), 100.).await
}
#[tokio::test]
async fn dashboard_and_legacy_policy() {
    let db = repo();
    let svc = AuthService::new(db.clone(), config());
    assert!(!svc
        .resolve_identity(Credentials::Anonymous, 100.)
        .await
        .unwrap()
        .authenticated());
    let closed = AuthService::new(db.clone(), StaticTokenConfig::default());
    assert!(matches!(
        closed.resolve_identity(Credentials::Anonymous, 100.).await,
        Err(DomainError::Unauthorized(_))
    ));
    let host = resolve(&svc, "host-key").await.unwrap();
    assert!(host.trusted_verifier && host.planner() && host.member_id.is_none());
    db.seed(|s| {
        s.github_policy = GitHubPolicyRecord {
            enforced: true,
            legacy_deadline: Some(101.),
        }
    });
    assert_eq!(
        resolve(&svc, "member-key")
            .await
            .unwrap()
            .member_id
            .as_deref(),
        Some("Ada")
    );
    db.seed(|s| {
        s.github_members.push(GitHubMemberRecord {
            member_id: "ada".into(),
            legacy_blocked: true,
            ..Default::default()
        })
    });
    assert!(matches!(
        resolve(&svc, "member-key").await,
        Err(DomainError::Unauthorized(_))
    ));
    db.seed(|s| s.github_policy.legacy_deadline = Some(100.));
    assert!(matches!(
        resolve(&svc, "host-key").await,
        Err(DomainError::Unauthorized(_))
    ));
}
#[tokio::test]
async fn dynamic_grants_precedence_trust_and_revocation() {
    let db = repo();
    let svc = AuthService::new(db.clone(), config());
    db.seed(|s| {
        s.tokens.insert(
            hash("dynamic"),
            (
                MemberTokenRecord {
                    member_id: "Ada".into(),
                    roles: vec!["verifier".into()],
                    ..Default::default()
                },
                None,
            ),
        );
    });
    let ctx = resolve(&svc, "dynamic").await.unwrap();
    assert_eq!(ctx.primary_role.as_deref(), Some("draft_verifier"));
    assert!(!ctx.trusted_verifier);
    db.seed(|s| {
        s.tokens.get_mut(&hash("dynamic")).unwrap().0.roles =
            vec!["trusted_verifier".into(), "prover".into()]
    });
    let ctx = resolve(&svc, "dynamic").await.unwrap();
    assert!(ctx.trusted_verifier);
    assert_eq!(ctx.primary_role.as_deref(), Some("prover"));
    assert!(ctx.authorize(ReadRoute::Tasks).is_ok());
    db.seed(|s| s.tokens.get_mut(&hash("dynamic")).unwrap().1 = Some(99.));
    assert!(matches!(
        resolve(&svc, "dynamic").await,
        Err(DomainError::Unauthorized(_))
    ));
}
#[tokio::test]
async fn github_sessions_require_current_grants_and_devices_narrow_them() {
    let db = repo();
    db.seed(|s| {
        s.github_policy = GitHubPolicyRecord {
            enforced: true,
            legacy_deadline: Some(80.),
        };
        s.github_members.push(GitHubMemberRecord {
            github_id: 1,
            member_id: "Ada".into(),
            roles: vec!["admin".into()],
            ..Default::default()
        });
        for key in ["pm_web_test", "pm_recovery_test"] {
            s.github_sessions.insert(
                hash(key),
                GitHubSessionRecord {
                    github_id: 1,
                    expires_at: 101.,
                    ..Default::default()
                },
            );
        }
        for key in ["pm_dev_test", "pm_device_test"] {
            s.github_devices.insert(
                hash(key),
                GitHubDeviceRecord {
                    github_id: 1,
                    role: "planner".into(),
                    ..Default::default()
                },
            );
        }
    });
    let svc = AuthService::new(db.clone(), config());
    for key in ["pm_web_test", "pm_recovery_test"] {
        let ctx = resolve(&svc, key).await.unwrap();
        assert!(ctx.roles.contains("admin") && ctx.trusted_verifier);
        assert!(matches!(
            svc.resolve_identity(Credentials::Bearer(key), 101.).await,
            Err(DomainError::Unauthorized(_))
        ));
    }
    for key in ["pm_dev_test", "pm_device_test"] {
        assert_eq!(
            resolve(&svc, key).await.unwrap().roles,
            ["planner".to_owned()].into()
        );
    }
    db.seed(|s| s.github_members[0].roles = vec!["prover".into()]);
    assert!(matches!(
        resolve(&svc, "pm_dev_test").await,
        Err(DomainError::Unauthorized(_))
    ));
}
#[tokio::test]
async fn draining_instances_remain_scoped_and_require_a_live_issuer() {
    let db = repo();
    let svc = AuthService::new(db.clone(), config());
    for (key, enabled) in [("pm_inst_test", true), ("pm_agent_test", false)] {
        db.seed(|s| {
            s.prover_instances.insert(
                hash(key),
                ProverInstanceRecord {
                    member_id: "Ada".into(),
                    agent_id: "Ada:1".into(),
                    enabled,
                    issuer_hash: Some(hash("member-key")),
                    last_seen_at: Some(41.),
                    ..Default::default()
                },
            );
        });
        let ctx = resolve(&svc, key).await.unwrap();
        assert_eq!(ctx.primary_role.as_deref(), Some("prover"));
        assert_eq!(ctx.instance_enabled, Some(enabled));
        assert!(matches!(
            ctx.authorize(ReadRoute::Tasks),
            Err(DomainError::Forbidden(_))
        ));
        assert!(matches!(
            svc.resolve_identity(Credentials::Bearer(key), 101.).await,
            Err(DomainError::Unauthorized(_))
        ));
    }
    db.seed(|s| {
        s.prover_instances
            .get_mut(&hash("pm_inst_test"))
            .unwrap()
            .issuer_hash = Some(hash("revoked"))
    });
    assert!(matches!(
        resolve(&svc, "pm_inst_test").await,
        Err(DomainError::Unauthorized(_))
    ));
}
fn task(id: &str, status: &str) -> TaskRecord {
    TaskRecord {
        task_id: id.into(),
        module_name: "Conjectures.Demo.EvenSumBound".into(),
        status: status.into(),
        dispatch_enabled: true,
        ..Default::default()
    }
}
fn node(task: &str, id: &str, status: &str) -> NodeSummaryRecord {
    NodeSummaryRecord {
        task_id: task.into(),
        node_id: id.into(),
        status: status.into(),
        ..Default::default()
    }
}
#[tokio::test]
async fn catalogue_guards_filters_and_overview_visibility() {
    let db = repo();
    db.seed(|s| {
        let mut open = task("active", "ACTIVE");
        open.owner_planner = Some("Ada".into());
        open.co_planners.push("Bo".into());
        let mut paused = task("paused", "ACTIVE");
        paused.tags.push("goldbach:catalogue-paused".into());
        s.tasks.extend([open, paused]);
        s.nodes.push(node("active", "leaf", "OPEN"));
        for status in ["MERGED", "PREFLIGHT_PASSED", "GOLDBACH_PROVED"] {
            let mut done = task(status, status);
            done.merged_source = Some("private artifact".into());
            s.tasks.push(done);
        }
    });
    let svc = WorkbenchService::new(db, TierConfig::default());
    let all = TaskQuery::default();
    assert!(matches!(
        svc.list_tasks(&AuthContext::default(), 100., all).await,
        Err(DomainError::Unauthorized(_))
    ));
    for role in ["trusted_verifier", "draft_verifier"] {
        assert!(matches!(
            svc.list_tasks(&member(role, "V"), 100., all).await,
            Err(DomainError::Forbidden(_))
        ));
    }
    let managed = TaskQuery::parse([("managed_only", "TRUE")]).unwrap();
    let prover = member("prover", "Ada");
    assert!(matches!(
        svc.list_tasks(&prover, 100., managed).await,
        Err(DomainError::Forbidden(_))
    ));
    for (id, count) in [("Ada", 1), ("Bo", 1), ("Cy", 0)] {
        assert_eq!(
            svc.list_tasks(&member("planner", id), 100., managed)
                .await
                .unwrap()
                .len(),
            count
        );
    }
    assert_eq!(
        svc.list_tasks(&member("admin", "A"), 100., managed)
            .await
            .unwrap()
            .len(),
        5
    );
    let available = svc
        .list_tasks(
            &prover,
            100.,
            TaskQuery::parse([("ready_only", "true")]).unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(available.len(), 1);
    assert_eq!(available[0]["task_id"], "active");
    for t in svc.list_tasks(&prover, 100., all).await.unwrap() {
        assert!(t.get("merged_source").is_none());
        match t["task_id"].as_str().unwrap() {
            "active" => assert_eq!(t["open_nodes"], 1),
            "paused" => {
                assert_eq!(t["catalogue_paused"], true);
                assert_eq!(t["tags"], json!([]));
            }
            _ => {
                assert_eq!(t["solvability"]["ready"], true);
                assert_eq!(t["solvability"]["tags"], json!(["solvable"]));
                assert_eq!(t["open_nodes"], 0);
            }
        }
    }
    assert!(matches!(
        svc.get_task_overview(&prover, 100., "missing").await,
        Err(DomainError::NotFound(_))
    ));
    assert!(svc
        .get_task_overview(&prover, 100., "MERGED")
        .await
        .unwrap()
        .get("merged_source")
        .is_none());
    for role in ["planner", "admin"] {
        assert_eq!(
            svc.get_task_overview(&member(role, "Ada"), 100., "MERGED")
                .await
                .unwrap()["merged_source"],
            "private artifact"
        );
    }
    assert_eq!(
        svc.get_task_overview(&prover, 100., "active")
            .await
            .unwrap()["nodes"][0]["node_id"],
        "leaf"
    );
}
#[test]
fn invalid_query_values_are_rejected() {
    for pairs in [
        vec![("ready_only", "")],
        vec![("managed_only", "1")],
        vec![("ready", "true")],
        vec![("ready_only", "false"), ("ready_only", "true")],
    ] {
        assert!(matches!(
            TaskQuery::parse(pairs),
            Err(DomainError::BadRequest(_))
        ));
    }
}
#[test]
fn routing_uses_exact_then_ordered_globs_with_member_privacy() {
    let db = repo();
    let mut tiers = TierConfig {
        tier_overrides: vec![
            ("gemini-*".into(), "C".into()),
            ("gemini-4-?eon".into(), "B".into()),
        ],
        ..Default::default()
    };
    tiers.member_tier_overrides.insert(
        "Ada".into(),
        vec![
            ("gemini-4-neon".into(), "A".into()),
            ("personal".into(), "S".into()),
        ],
    );
    assert_eq!(
        classify_model("google/Gemini_Neon-high", &tiers.tier_overrides)["tier"],
        "C"
    );
    assert_eq!(
        classify_model("anthropic/claude-opus-5.5", &[])["tier"],
        "S"
    );
    assert_eq!(
        classify_model("minimax-m4", &[])["matched_by"],
        "routing_default"
    );
    assert_eq!(classify_model("gpt-6-astra-pro", &[])["tier"], "U");
    let svc = LiveService::new(db.clone(), db, &config(), tiers);
    for auth in [AuthContext::default(), member("prover", "Bo")] {
        let catalog = svc.model_tiers(&auth).unwrap();
        assert!(!catalog.to_string().contains("personal"));
        for t in ["S", "A", "B", "C", "U"] {
            assert!(!catalog["tiers"][t]["models"].as_array().unwrap().is_empty());
        }
        assert!(catalog["tiers"]["C"]["models"]
            .as_array()
            .unwrap()
            .contains(&json!("gemini-4-neon")));
    }
    let ada = member("prover", "Ada");
    assert_eq!(
        svc.model_tiers_for(&ada, Some("gemini-neon")).unwrap()["classification"]["tier"],
        "A"
    );
    for invalid in ["", "host-key", "aws/test"] {
        assert!(matches!(
            svc.model_tiers_for(&ada, Some(invalid)),
            Err(DomainError::BadRequest(_))
        ));
    }
    let catalog = svc.model_tiers(&ada).unwrap();
    assert!(catalog["tiers"]["A"]["models"]
        .as_array()
        .unwrap()
        .contains(&json!("gemini-4-neon")));
    assert!(catalog["tiers"]["S"]["models"]
        .as_array()
        .unwrap()
        .contains(&json!("personal")));
}
#[tokio::test]
async fn dispatch_and_private_live_use_the_callers_tier_without_sharing_exceptions() {
    let db = repo();
    let model = "gpt-6.3-astra";
    db.seed(|s| {
        for name in ["Ada", "Bo"] {
            s.presence.push(MemberPresenceRecord {
                member_key: name.into(),
                roles: vec!["prover".into()],
                last_seen_at: 99.,
                model_id: model.into(),
                ..Default::default()
            });
        }
    });
    let registry = ServiceRegistry::new(
        db.clone(),
        db,
        config(),
        TierConfig {
            tier_overrides: vec![("gpt-*".into(), "A".into())],
            member_tier_overrides: [("Ada".into(), vec![(model.into(), "S".into())])].into(),
        },
    );
    let query = dispatch::DispatchQuery::parse(None, None, None, Some(model), None).unwrap();
    for (name, expected) in [("Ada", "S"), ("Bo", "A")] {
        let auth = member("prover", name);
        let queue = registry
            .workbench
            .dispatch_queue(&auth, 100., &query, "lean")
            .await
            .unwrap();
        assert_eq!(queue["caller_tier"], expected);
        assert_eq!(
            queue["caller_tier"],
            registry.live.model_tiers_for(&auth, Some(model)).unwrap()["classification"]["tier"]
        );
    }
    for (caller, public, ada_tier) in [
        (member("prover", "Ada"), false, "S"),
        (member("admin", "ops"), false, "S"),
        (member("prover", "Bo"), false, "A"),
        (member("prover", "Ada"), true, "A"),
        (AuthContext::default(), true, "A"),
    ] {
        let snapshot = registry
            .live
            .cluster_live(&caller, 100., public, None, 10.)
            .await
            .unwrap();
        let rows = snapshot.payload["online"]["provers"]["members"]
            .as_array()
            .unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["member"], "Ada");
        assert_eq!(rows[0]["model_tier"], ada_tier);
        assert_eq!(rows[1]["member"], "Bo");
        assert_eq!(rows[1]["model_tier"], "A");
    }
}

#[tokio::test]
async fn notice_feeds_apply_route_audience_privacy_and_time() {
    let db = repo();
    db.seed(|s| {
        for (id, audience, public, expires_at, revoked) in [
            (1, "human", true, None, None),
            (2, "human", false, None, None),
            (3, "human", true, Some(100.), None),
            (4, "human", true, None, Some(98.)),
            (5, "agent", false, None, None),
        ] {
            s.notices.push((
                SiteNoticeRecord {
                    id,
                    audience: audience.into(),
                    public,
                    action: "inform".into(),
                    expires_at,
                    ..Default::default()
                },
                revoked,
            ));
        }
    });
    let svc = LiveService::new(db.clone(), db, &config(), Default::default());
    let anon = AuthContext::default();
    let auth = member("prover", "Ada");
    let site = svc.site_notices(&anon, 100., true, None).await.unwrap();
    assert_eq!(site["next_cursor"], 1);
    assert_eq!(site["notices"].as_array().unwrap().len(), 1);
    assert!(site.get("schedule").is_none());
    assert!(site["notices"][0].get("request_key").is_none());
    let private = svc
        .site_notices(&auth, 100., true, Some("human"))
        .await
        .unwrap();
    assert_eq!(private["next_cursor"], 2);
    assert_eq!(private["notices"].as_array().unwrap().len(), 2);
    assert!(matches!(
        svc.site_notices(&auth, 100., true, Some("invalid")).await,
        Err(DomainError::BadRequest(_))
    ));
    assert!(matches!(
        svc.site_notices(&anon, 100., false, None).await,
        Err(DomainError::Unauthorized(_))
    ));
    let agents = svc.site_notices(&auth, 100., false, None).await.unwrap();
    assert_eq!(agents["next_cursor"], 5);
    assert_eq!(agents["schedule"]["mode"], "normal");
}

#[tokio::test]
async fn prover_broadcasts_fetches_notices_and_schedule_in_one_repo_call() {
    struct SingleCallNoticeRepo(MockRepo);

    #[async_trait::async_trait]
    impl pm_data::ClusterRepository for SingleCallNoticeRepo {
        async fn health_check(&self) -> Result<(), DataError> {
            unimplemented!()
        }
        async fn maintenance(&self) -> Result<MaintenanceState, DataError> {
            unimplemented!()
        }
        async fn schedule_policy(&self, _now: f64) -> Result<SchedulePolicyRecord, DataError> {
            panic!("prover_broadcasts must not open a separate schedule_policy query")
        }
        async fn notice_feed(
            &self,
            _now: f64,
            _query: &NoticeFeedQuery,
        ) -> Result<Vec<SiteNoticeRecord>, DataError> {
            panic!("prover_broadcasts must use notice_feed_with_schedule")
        }
        async fn notice_feed_with_schedule(
            &self,
            now: f64,
            query: &NoticeFeedQuery,
        ) -> Result<(Vec<SiteNoticeRecord>, SchedulePolicyRecord), DataError> {
            self.0.notice_feed_with_schedule(now, query).await
        }
        async fn cluster_live_snapshot(
            &self,
            _now: f64,
            _online_window_seconds: f64,
        ) -> Result<ClusterLiveRaw, DataError> {
            unimplemented!()
        }
        async fn live_projection_with_details(
            &self,
            _now: f64,
            _online_window_seconds: f64,
            _private: bool,
            _task_details: bool,
        ) -> Result<ClusterLiveRaw, DataError> {
            unimplemented!()
        }
        async fn dispatch_tasks(&self, _backend: &str) -> Result<Vec<DispatchTaskRow>, DataError> {
            unimplemented!()
        }
        async fn dispatch_nodes(
            &self,
            _task_id: &str,
            _now: f64,
        ) -> Result<Vec<DispatchNodeRow>, DataError> {
            unimplemented!()
        }
        async fn negative_cache_families(
            &self,
            _task_id: &str,
        ) -> Result<Vec<(String, String)>, DataError> {
            unimplemented!()
        }
        async fn skeleton_holes(
            &self,
            _task_id: &str,
        ) -> Result<Vec<SkeletonHoleReceipt>, DataError> {
            unimplemented!()
        }
    }

    let db = repo();
    db.seed(|s| {
        s.notices.push((
            SiteNoticeRecord {
                id: 9,
                audience: "agent".into(),
                body: "Maintenance".into(),
                level: "info".into(),
                action: "inform".into(),
                starts_at: 90.,
                ..Default::default()
            },
            None,
        ));
    });
    let svc = LiveService::new(SingleCallNoticeRepo(db), (), &config(), Default::default());
    let feed = svc.prover_broadcasts("Ada", 100.).await.unwrap();
    assert_eq!(feed["notices"].as_array().unwrap().len(), 1);
    assert_eq!(feed["notices"][0]["id"], 9);
    assert_eq!(feed["next_cursor"], 9);
    assert_eq!(feed["schedule"]["mode"], "normal");
}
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
