//! Phase 1 auth, workbench, dispatch-tier, and notice feed tests against real PG16.

use pm_data::{PgPoolConfig, PgPoolHandle, PgRepositories, PgSystemRepository};
use pm_domain::{DomainError, RuntimeInfo, HOST_VERSION};
use pm_service::{
    auth::{AuthContext, AuthService, Credentials, ReadRoute, StaticMember, StaticTokenConfig},
    dispatch::DispatchQuery,
    live::{
        tiers::{classify_model, TierConfig},
        LiveService,
    },
    workbench::{TaskQuery, WorkbenchService},
    ServiceRegistry,
};
use serde_json::json;
use sha2::{Digest, Sha256};

fn test_dsn() -> Option<String> {
    let required = std::env::var("PROOFMESH_REQUIRE_PG_TEST").ok().as_deref() == Some("1");
    match std::env::var("PROOFMESH_DATABASE_URL") {
        Ok(dsn) if !dsn.trim().is_empty() => Some(dsn),
        _ if required => {
            panic!("PROOFMESH_REQUIRE_PG_TEST=1 requires PROOFMESH_DATABASE_URL to be set")
        }
        _ => None,
    }
}

async fn run_pg<F, Fut>(f: F)
where
    F: FnOnce(PgPoolHandle, PgRepositories) -> Fut + 'static,
    Fut: std::future::Future<Output = ()> + 'static,
{
    let Some(dsn) = test_dsn() else {
        return;
    };
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
        .await
        .unwrap();
    let suffix: String = sqlx::query_scalar("SELECT replace(gen_random_uuid()::text, '-', '')")
        .fetch_one(admin.pool())
        .await
        .unwrap();
    let schema = format!("pm_p1_{suffix}");
    sqlx::query(&format!("CREATE SCHEMA {schema}"))
        .execute(admin.pool())
        .await
        .unwrap();
    let cfg = PgPoolConfig::new(dsn).with_schema(&schema);
    let local = tokio::task::LocalSet::new();
    let result = local
        .run_until(local.spawn_local(async move {
            let pool = PgPoolHandle::connect(&cfg).await.unwrap();
            pm_data::apply_schema_migrations(
                &pool,
                &pm_data::load_schema_bundle().unwrap(),
                1_700_000_000.,
            )
            .await
            .unwrap();
            let repo = PgRepositories::new(pool.clone());
            f(pool.clone(), repo).await;
            pool.close().await;
        }))
        .await;
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
    admin.close().await;
    result.unwrap();
}

fn runtime_info() -> RuntimeInfo {
    RuntimeInfo {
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
    }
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

async fn resolve(
    auth: &AuthService<PgRepositories>,
    key: &str,
) -> Result<AuthContext, DomainError> {
    auth.resolve_identity(Credentials::Bearer(key), 100.).await
}

#[tokio::test]
async fn dashboard_and_legacy_policy() {
    run_pg(|pool, repo| async move {
        let svc = AuthService::new(repo.clone(), config());
        assert!(!svc
            .resolve_identity(Credentials::Anonymous, 100.)
            .await
            .unwrap()
            .authenticated());
        let closed = AuthService::new(repo, StaticTokenConfig::default());
        assert!(matches!(
            closed.resolve_identity(Credentials::Anonymous, 100.).await,
            Err(DomainError::Unauthorized(_))
        ));
        let host = resolve(&svc, "host-key").await.unwrap();
        assert!(host.trusted_verifier && host.planner() && host.member_id.is_none());
        sqlx::query("INSERT INTO github_policy (singleton, legacy_deadline) VALUES (1, 101.)")
            .execute(pool.pool())
            .await
            .unwrap();
        assert_eq!(
            resolve(&svc, "member-key")
                .await
                .unwrap()
                .member_id
                .as_deref(),
            Some("Ada")
        );
        sqlx::query(
            "INSERT INTO github_members \
             (github_id, login, member_id, roles, joined_at, legacy_blocked) \
             VALUES (1, 'ada', 'ada', '[]', 1., 1)",
        )
        .execute(pool.pool())
        .await
        .unwrap();
        assert!(matches!(
            resolve(&svc, "member-key").await,
            Err(DomainError::Unauthorized(_))
        ));
        sqlx::query("UPDATE github_policy SET legacy_deadline = 100. WHERE singleton = 1")
            .execute(pool.pool())
            .await
            .unwrap();
        assert!(matches!(
            resolve(&svc, "host-key").await,
            Err(DomainError::Unauthorized(_))
        ));
    })
    .await;
}

#[tokio::test]
async fn dynamic_grants_precedence_trust_and_revocation() {
    run_pg(|pool, repo| async move {
        let svc = AuthService::new(repo, config());
        let token_hash = hash("dynamic");
        sqlx::query(
            "INSERT INTO member_tokens \
             (token_id, token_hash, token_hint, member_id, role, roles, created_at) \
             VALUES ('t1', $1, 'dyn', 'Ada', 'verifier', '[\"verifier\"]', 50.)",
        )
        .bind(&token_hash)
        .execute(pool.pool())
        .await
        .unwrap();
        let ctx = resolve(&svc, "dynamic").await.unwrap();
        assert_eq!(ctx.primary_role.as_deref(), Some("draft_verifier"));
        assert!(!ctx.trusted_verifier);
        sqlx::query(
            "UPDATE member_tokens SET roles = '[\"trusted_verifier\",\"prover\"]' \
             WHERE token_hash = $1",
        )
        .bind(&token_hash)
        .execute(pool.pool())
        .await
        .unwrap();
        let ctx = resolve(&svc, "dynamic").await.unwrap();
        assert!(ctx.trusted_verifier);
        assert_eq!(ctx.primary_role.as_deref(), Some("prover"));
        assert!(ctx.authorize(ReadRoute::Tasks).is_ok());
        sqlx::query("UPDATE member_tokens SET revoked_at = 99. WHERE token_hash = $1")
            .bind(&token_hash)
            .execute(pool.pool())
            .await
            .unwrap();
        assert!(matches!(
            resolve(&svc, "dynamic").await,
            Err(DomainError::Unauthorized(_))
        ));
    })
    .await;
}

#[tokio::test]
async fn github_sessions_require_current_grants_and_devices_narrow_them() {
    run_pg(|pool, repo| async move {
        sqlx::query("INSERT INTO github_policy (singleton, legacy_deadline) VALUES (1, 80.)")
            .execute(pool.pool())
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO github_members (github_id, login, member_id, roles, joined_at) \
             VALUES (1, 'ada', 'Ada', '[\"admin\"]', 1.)",
        )
        .execute(pool.pool())
        .await
        .unwrap();
        for key in ["pm_web_test", "pm_recovery_test"] {
            sqlx::query(
                "INSERT INTO github_sessions (session_hash, github_id, login, expires_at) \
                 VALUES ($1, 1, 'ada', 101.)",
            )
            .bind(hash(key))
            .execute(pool.pool())
            .await
            .unwrap();
        }
        for key in ["pm_dev_test", "pm_device_test"] {
            sqlx::query(
                "INSERT INTO github_devices (github_id, name, role, token_hash) \
                 VALUES (1, $1, 'planner', $2)",
            )
            .bind(key)
            .bind(hash(key))
            .execute(pool.pool())
            .await
            .unwrap();
        }
        let svc = AuthService::new(repo, config());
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
        sqlx::query("UPDATE github_members SET roles = '[\"prover\"]' WHERE github_id = 1")
            .execute(pool.pool())
            .await
            .unwrap();
        assert!(matches!(
            resolve(&svc, "pm_dev_test").await,
            Err(DomainError::Unauthorized(_))
        ));
    })
    .await;
}

#[tokio::test]
async fn draining_instances_remain_scoped_and_require_a_live_issuer() {
    run_pg(|pool, repo| async move {
        let svc = AuthService::new(repo, config());
        for (slot, key, enabled) in [(1_i32, "pm_inst_test", true), (2, "pm_agent_test", false)] {
            sqlx::query(
                "INSERT INTO prover_instances \
                 (member_id, slot, agent_id, enabled, session_hash, issuer_hash, last_seen_at) \
                 VALUES ('Ada', $1, $2, $3, $4, $5, 41.)",
            )
            .bind(slot)
            .bind(format!("Ada:{slot}"))
            .bind(i32::from(enabled))
            .bind(hash(key))
            .bind(hash("member-key"))
            .execute(pool.pool())
            .await
            .unwrap();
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
        sqlx::query("UPDATE prover_instances SET issuer_hash = $1 WHERE session_hash = $2")
            .bind(hash("revoked"))
            .bind(hash("pm_inst_test"))
            .execute(pool.pool())
            .await
            .unwrap();
        assert!(matches!(
            resolve(&svc, "pm_inst_test").await,
            Err(DomainError::Unauthorized(_))
        ));
    })
    .await;
}

#[tokio::test]
async fn catalogue_guards_filters_and_overview_visibility() {
    run_pg(|pool, repo| async move {
        for (id, status, owner, co_planners, tags, merged) in [
            ("active", "ACTIVE", Some("Ada"), r#"["Bo"]"#, "[]", None),
            (
                "paused",
                "ACTIVE",
                None,
                "[]",
                r#"["goldbach:catalogue-paused"]"#,
                None,
            ),
            (
                "MERGED",
                "MERGED",
                None,
                "[]",
                "[]",
                Some("private artifact"),
            ),
            (
                "PREFLIGHT_PASSED",
                "PREFLIGHT_PASSED",
                None,
                "[]",
                "[]",
                Some("private artifact"),
            ),
            (
                "GOLDBACH_PROVED",
                "GOLDBACH_PROVED",
                None,
                "[]",
                "[]",
                Some("private artifact"),
            ),
        ] {
            sqlx::query(
                "INSERT INTO tasks \
                 (task_id, module_name, frozen_statement, imports, backend, status, \
                  owner_planner, co_planners, tags, dispatch_enabled, merged_source) \
                 VALUES ($1, 'Conjectures.Demo.EvenSumBound', 'True', '[]', 'lean', $2, \
                         $3, $4, $5, 1, $6)",
            )
            .bind(id)
            .bind(status)
            .bind(owner)
            .bind(co_planners)
            .bind(tags)
            .bind(merged)
            .execute(pool.pool())
            .await
            .unwrap();
        }
        sqlx::query(
            "INSERT INTO nodes (node_id, task_id, statement, imports, status) \
             VALUES ('leaf', 'active', 'True', '[]', 'OPEN')",
        )
        .execute(pool.pool())
        .await
        .unwrap();
        let svc = WorkbenchService::new(repo, TierConfig::default());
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
    })
    .await;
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
    let svc = LiveService::new((), (), &config(), tiers);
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
    run_pg(|pool, repo| async move {
        let model = "gpt-6.3-astra";
        for name in ["Ada", "Bo"] {
            sqlx::query(
                "INSERT INTO member_presence \
                 (member_key, role, roles, harness, model_id, last_seen_at, last_action) \
                 VALUES ($1, 'prover', '[\"prover\"]', 'unknown', $2, 99., '')",
            )
            .bind(name)
            .bind(model)
            .execute(pool.pool())
            .await
            .unwrap();
        }
        let registry = ServiceRegistry::new(
            repo,
            PgSystemRepository::new(pool, runtime_info()),
            config(),
            TierConfig {
                tier_overrides: vec![("gpt-*".into(), "A".into())],
                member_tier_overrides: [("Ada".into(), vec![(model.into(), "S".into())])].into(),
            },
        );
        let query = DispatchQuery::parse(None, None, None, Some(model), None).unwrap();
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
                registry.live.model_tiers_for(&auth, Some(model)).unwrap()["classification"]
                    ["tier"]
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
    })
    .await;
}

#[tokio::test]
async fn notice_feeds_apply_route_audience_privacy_and_time() {
    run_pg(|pool, repo| async move {
        for (id, audience, public, expires_at, revoked) in [
            (1_i64, "human", 1_i32, None, None),
            (2, "human", 0, None, None),
            (3, "human", 1, Some(100.), None),
            (4, "human", 1, None, Some(98.)),
            (5, "agent", 0, None, None),
        ] {
            sqlx::query(
                "INSERT INTO global_notices \
                 (id, publisher, request_key, audience, body, level, public, action, \
                  created_at, starts_at, expires_at, revoked_at) \
                 VALUES ($1, 'host', $2, $3, '', 'info', $4, 'inform', 0., 0., $5, $6)",
            )
            .bind(id)
            .bind(format!("notice-{id}"))
            .bind(audience)
            .bind(public)
            .bind(expires_at)
            .bind(revoked)
            .execute(pool.pool())
            .await
            .unwrap();
        }
        let svc = LiveService::new(
            repo,
            PgSystemRepository::new(pool, runtime_info()),
            &config(),
            Default::default(),
        );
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
    })
    .await;
}
