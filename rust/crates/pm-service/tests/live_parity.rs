//! The Python driver supplies an isolated database and the reference projection.
use pm_data::{PgPoolConfig, PgPoolHandle, PgRepositories, PgSystemRepository};
use pm_domain::{RuntimeInfo, HOST_VERSION};
use pm_service::{
    auth::{AuthContext, StaticTokenConfig},
    workbench::TaskImportCoverage,
    ServiceRegistry,
};
use serde_json::Value;
use std::env;

#[tokio::test]
#[ignore = "run tests/live_parity.py with PROOFMESH_DATABASE_URL set"]
async fn live_fields_match_python() {
    let reference: Value = serde_json::from_str(&env::var("PM_PARITY_EXPECTED").unwrap()).unwrap();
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
            metacognition: false,
            public_dashboard: true,
            auth_required: false,
            github_login: false,
            client_artifacts_hosted: false,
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
    .with_import_evidence(std::sync::Arc::new(std::collections::HashMap::from([(
        "extension".to_owned(),
        TaskImportCoverage {
            local_compiler: true,
            indexed_modules: ["Custom.Indexed".to_owned()].into(),
            ..Default::default()
        },
    )])));
    let now = reference["runtime"]["server_time"].as_f64().unwrap();
    let actual = svc
        .live
        .cluster_live(&AuthContext::default(), now, true, Some(now), 300.)
        .await
        .unwrap()
        .payload;
    for path in [
        "/tokens",
        "/online/total_nodes",
        "/online/role_counts",
        "/online/verifiers/jobs",
        "/online/verifiers/queued",
        "/recent_activity/recent_notes_count",
        "/outcomes/pending_replan_proposals",
        "/tasks_summary/0/task_id",
        "/tasks_summary/0/solvability/ready_open_nodes",
        "/tasks_summary/0/solvability/environment_ready",
        "/tasks_summary/0/solvability/signature_index_ready",
        "/leaderboards/verifiers/0/jobs_failed_env",
        "/leaderboards/verifiers/0/only_own",
        "/leaderboards/verifiers/0/avg_compile_ms",
        "/leaderboards/verifiers/0/total_compile_seconds",
    ] {
        let expected = reference.pointer(path).expect(path);
        assert_eq!(actual.pointer(path), Some(expected), "{path}");
    }
    pool.close().await;
}
