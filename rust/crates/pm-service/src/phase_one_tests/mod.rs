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

mod live_tests;
