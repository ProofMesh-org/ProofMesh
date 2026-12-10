//! The Python driver supplies an isolated database and the reference projection.
use pm_data::{PgPoolConfig, PgPoolHandle, PgRepositories, PgSystemRepository};
use pm_domain::{RuntimeInfo, HOST_VERSION};
use pm_service::{
    auth::{AuthContext, StaticTokenConfig},
    workbench::TaskImportCoverage,
    ServiceRegistry,
};
use serde_json::json;
use std::{env, path::Path, process::Command};

#[test]
fn python_live_parity() {
    if env::var_os("PROOFMESH_DATABASE_URL").is_none() {
        assert_ne!(
            env::var("PROOFMESH_REQUIRE_PG_TEST").as_deref(),
            Ok("1"),
            "PROOFMESH_REQUIRE_PG_TEST=1 requires PROOFMESH_DATABASE_URL"
        );
        eprintln!("Skipping Python live parity (PROOFMESH_DATABASE_URL unset)");
        return;
    }
    let status =
        Command::new(env::var_os("PROOFMESH_TEST_PYTHON").unwrap_or_else(|| "python3".into()))
            .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/live_parity.py"))
            .env("PM_PARITY_TEST_BINARY", env::current_exe().unwrap())
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .status()
            .expect("launch Python parity fixture");
    assert!(status.success(), "Python live parity fixture failed");
}

#[tokio::test]
#[ignore = "run tests/live_parity.py with PROOFMESH_DATABASE_URL set"]
async fn project_fixture_snapshots() {
    let pool = PgPoolHandle::connect(
        &PgPoolConfig::new(env::var("PROOFMESH_DATABASE_URL").unwrap())
            .with_schema(env::var("PM_PARITY_SCHEMA").unwrap()),
    )
    .await
    .unwrap();
    let sys = PgSystemRepository::new(
        pool.clone(),
        RuntimeInfo {
            service: "ProofMesh".into(),
            version: HOST_VERSION.into(),
            api_mode: "headless".into(),
            database_backend: "postgresql".into(),
            backend: "mock".into(),
            verifier_mode: "local".into(),
            public_dashboard: true,
            auth_required: false,
            github_login: false,
            endpoints: Default::default(),
        },
    );
    let svc = ServiceRegistry::new(
        PgRepositories::new(pool.clone()),
        sys,
        StaticTokenConfig {
            public_dashboard: true,
            ..Default::default()
        },
        Default::default(),
    )
    .with_import_evidence(std::sync::Arc::new(std::collections::HashMap::from([
        (
            "extension".to_owned(),
            TaskImportCoverage {
                local_compiler: true,
                indexed_modules: ["Custom.Indexed".to_owned()].into(),
                ..Default::default()
            },
        ),
        (
            "unindexed".into(),
            TaskImportCoverage {
                local_compiler: true,
                ..Default::default()
            },
        ),
    ])));
    let now = env::var("PM_PARITY_NOW").unwrap().parse::<f64>().unwrap();
    let planner = AuthContext {
        member_id: Some("planner".into()),
        primary_role: Some("planner".into()),
        roles: ["planner".into()].into(),
        ..Default::default()
    };
    let mut snapshots = json!({});
    for (audience, auth, public) in [
        ("public", &AuthContext::default(), true),
        ("private", &planner, false),
    ] {
        snapshots[audience] = svc
            .live
            .cluster_live(auth, now, public, Some(now - 30.0), 300.0)
            .await
            .unwrap()
            .payload;
    }
    std::fs::write(env::var("PM_PARITY_OUTPUT").unwrap(), snapshots.to_string()).unwrap();
    pool.close().await;
}
