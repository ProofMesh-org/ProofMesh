//! Presence, lease, and completion snapshot redaction and bounds tests against real PG16.

use pm_data::{PgPoolConfig, PgPoolHandle, PgRepositories, PgSystemRepository};
use pm_domain::{RuntimeInfo, HOST_VERSION};
use pm_service::{
    auth::{AuthContext, StaticMember, StaticTokenConfig},
    live::LiveService,
};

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
    let schema = format!("pm_pres_{suffix}");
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

fn member(role: &str, id: &str) -> AuthContext {
    AuthContext {
        primary_role: Some(role.into()),
        roles: [role.into()].into(),
        member_id: Some(id.into()),
        ..Default::default()
    }
}

#[tokio::test]
async fn public_live_snapshot_clips_legacy_presence_fields() {
    run_pg(|pool, repo| async move {
        sqlx::query(
            "INSERT INTO member_presence \
             (member_key, role, roles, harness, model_id, last_seen_at, last_action) \
             VALUES ('Mallory', 'prover', '[\"prover\"]', $1, $2, 99., 'report_presence')",
        )
        .bind(format!("{}\n{}", "h".repeat(512), "tail"))
        .bind("m".repeat(4096))
        .execute(pool.pool())
        .await
        .unwrap();
        let svc = LiveService::new(
            repo,
            PgSystemRepository::new(pool, runtime_info()),
            &config(),
            Default::default(),
        );
        let live = svc
            .cluster_live(&AuthContext::default(), 100., true, Some(80.), 10.)
            .await
            .unwrap();
        let provers = live.payload["online"]["provers"]["members"]
            .as_array()
            .unwrap();
        let row = provers
            .iter()
            .find(|m| m["member"] == "Mallory")
            .expect("presence row");
        assert_eq!(row["model_id"].as_str().unwrap().chars().count(), 96);
        assert_eq!(row["harness"].as_str().unwrap().chars().count(), 64);
        assert!(!row["harness"].as_str().unwrap().contains('\n'));
        assert!(live.payload.to_string().len() < 64 * 1024);
    })
    .await;
}

#[tokio::test]
async fn snapshots_redact_secrets_before_clipping_self_reported_fields() {
    const MEMBER_SECRET: &str = "MEMBERSECRET0123456789";
    const HOST_SECRET: &str = "HOSTSECRET9876543210";
    run_pg(|pool, repo| async move {
        let mut cfg = config();
        cfg.host_token = Some(HOST_SECRET.into());
        cfg.members = [(
            MEMBER_SECRET.into(),
            StaticMember {
                member_id: "Ada".into(),
                roles: vec!["prover".into()],
            },
        )]
        .into();
        sqlx::query(
            "INSERT INTO tasks \
             (task_id, module_name, frozen_statement, imports, backend, status, dispatch_enabled) \
             VALUES ('demo', 'Conjectures.Demo.EvenSumBound', 'True', '[]', 'lean', 'ACTIVE', 1)",
        )
        .execute(pool.pool())
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO nodes (node_id, task_id, statement, imports, status) \
             VALUES ('finished', 'demo', 'True', '[]', 'VERIFIED')",
        )
        .execute(pool.pool())
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO member_presence \
             (member_key, role, roles, harness, model_id, last_seen_at, last_action) \
             VALUES ('Mallory', 'prover', '[\"prover\"]', $1, $2, 99., $3)",
        )
        .bind(format!("{}{}", "h".repeat(60), MEMBER_SECRET))
        .bind(format!("{}{}", "m".repeat(90), MEMBER_SECRET))
        .bind(format!("{}{}", "a".repeat(60), HOST_SECRET))
        .execute(pool.pool())
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO member_presence \
             (member_key, role, roles, harness, model_id, last_seen_at, last_action) \
             VALUES ('Scrub', 'prover', '[\"prover\"]', $1, 'gpt-ok', 99., 'report_presence')",
        )
        .bind(format!("note {MEMBER_SECRET}"))
        .execute(pool.pool())
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO nodes \
             (node_id, task_id, statement, imports, status, claimed_by, lease_expires_at, \
              model_id, harness) \
             VALUES ('held', 'demo', 'True', '[]', 'LEASED', 'LeaseOnly:slot', 200., $1, $2)",
        )
        .bind(format!("{}{}", "m".repeat(90), HOST_SECRET))
        .bind(format!("{}{}", "h".repeat(60), HOST_SECRET))
        .execute(pool.pool())
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO contribution_sessions \
             (task_id, node_id, lease_epoch, agent_id, member_key, model_id, harness, \
              started_at, last_activity_at, ended_at, outcome) \
             VALUES ('demo', 'finished', 1, 'Ada:1', 'Ada', $1, $2, 90., 98., 98., 'VERIFIED')",
        )
        .bind(format!("{}{}", "m".repeat(90), MEMBER_SECRET))
        .bind(format!("{}{}", "h".repeat(60), HOST_SECRET))
        .execute(pool.pool())
        .await
        .unwrap();
        let svc = LiveService::new(
            repo,
            PgSystemRepository::new(pool, runtime_info()),
            &cfg,
            Default::default(),
        );
        for (caller, public) in [
            (AuthContext::default(), true),
            (member("planner", "Bo"), false),
        ] {
            let snapshot = svc
                .cluster_live(&caller, 100., public, Some(80.), 10.)
                .await
                .unwrap();
            let text = snapshot.payload.to_string();
            assert!(!text.contains("MEMBER"), "secret prefix leaked: {text}");
            assert!(!text.contains("HOST"), "secret prefix leaked: {text}");
            assert!(text.contains("[redacted]"), "{text}");
        }
    })
    .await;
}

#[tokio::test]
async fn snapshots_clip_control_chars_and_multibyte_text_on_char_boundaries() {
    run_pg(|pool, repo| async move {
        // PostgreSQL UTF-8 TEXT rejects NUL (0x00); NUL stripping is covered in
        // `live::snapshot::tests`, while SOH (\u{1}), BEL (\u{7}), and LF (\n)
        // exercise C0 control-char stripping through real PG16 rows.
        sqlx::query(
            "INSERT INTO member_presence \
             (member_key, role, roles, harness, model_id, last_seen_at, last_action) \
             VALUES ('Mallory', 'prover', '[\"prover\"]', $1, $2, 99., $3)",
        )
        .bind(format!("\u{1}{}\n", "é".repeat(80)))
        .bind("模".repeat(40))
        .bind(format!("a\u{7}b\n{}", "z".repeat(120)))
        .execute(pool.pool())
        .await
        .unwrap();
        let svc = LiveService::new(
            repo,
            PgSystemRepository::new(pool, runtime_info()),
            &config(),
            Default::default(),
        );
        for (caller, public) in [
            (AuthContext::default(), true),
            (member("planner", "Bo"), false),
        ] {
            let snapshot = svc
                .cluster_live(&caller, 100., public, Some(80.), 10.)
                .await
                .unwrap();
            let row = snapshot.payload["online"]["provers"]["members"]
                .as_array()
                .unwrap()
                .iter()
                .find(|m| m["member"] == "Mallory")
                .expect("presence row");
            let harness = row["harness"].as_str().unwrap();
            assert_eq!(harness, "é".repeat(32));
            assert_eq!(harness.len(), 64);
            let model_id = row["model_id"].as_str().unwrap();
            assert_eq!(model_id, "模".repeat(32));
            assert_eq!(model_id.len(), 96);
            let last_action = row["last_action"].as_str().unwrap();
            assert_eq!(last_action.len(), 64);
            assert!(!last_action.chars().any(char::is_control));
            assert!(last_action.starts_with("abz"));
        }
    })
    .await;
}
