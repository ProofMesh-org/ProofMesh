//! Compare Rust live projections with the field-level contract captured before the fixture port.
use pm_data::{PgPoolConfig, PgPoolHandle, PgRepositories, PgSystemRepository};
use pm_domain::{RuntimeInfo, HOST_VERSION};
use pm_service::{
    auth::{AuthContext, StaticTokenConfig},
    workbench::TaskImportCoverage,
    ServiceRegistry,
};
use serde_json::{json, Value};
use std::{env, error::Error};

const NOW: f64 = 1_800_000_000.0;
const SEED: &str = include_str!("fixtures/live_parity_seed.sql");
const EXPECTED: &str = include_str!("fixtures/live_parity_expected.json");
type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;

async fn snapshots(pool: &PgPoolHandle) -> Result<Value> {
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
            .cluster_live(auth, NOW, public, Some(NOW - 30.0), 300.0)
            .await?
            .payload;
    }
    Ok(snapshots)
}

fn compare_fields(actual: &Value, expected: &Value, fields: &[&str]) -> Result<()> {
    for &field in fields {
        let reference = expected
            .pointer(field)
            .ok_or_else(|| format!("reference missing {field}"))?;
        let observed = actual
            .pointer(field)
            .ok_or_else(|| format!("snapshot missing {field}"))?;
        if observed != reference {
            return Err(format!("{field}: expected {reference}, got {observed}").into());
        }
    }
    Ok(())
}

fn row<'a>(array: &'a Value, key: &str, id: &str) -> Result<&'a Value> {
    array
        .as_array()
        .and_then(|rows| rows.iter().find(|r| r[key].as_str() == Some(id)))
        .ok_or_else(|| format!("missing row {key}={id}").into())
}

fn verify(actual: &Value, expected: &Value, reference_model: &Value) -> Result<()> {
    compare_fields(
        actual,
        expected,
        &[
            "/private/online/role_counts/researcher",
            "/private/tokens/self_reported_total",
            "/private/tokens/self_reported_exploration",
            "/private/outcomes/assisted_handoffs",
            "/private/recent_activity/recent_completions/0/member_key",
            "/private/recent_activity/recent_notes/0/content",
            "/private/online/verifiers/queue_wait_ms/p95",
            "/private/online/verifiers/worker_attempt_ms/p50",
            "/private/online/verifiers/build_details/0/diagnostic",
            "/private/online/verifiers/capacity/CERTIFICATE/free_slots",
            "/private/leaderboards/verifiers/0/cached_overlays",
            "/private/leaderboards/verifiers/1/health_status",
            "/private/leaderboards/verifiers/1/cooldown_note",
            "/private/leaderboards/verifiers/1/last_selfcheck/checks/L1/ok",
            "/public/recent_activity/recent_notes",
        ],
    )?;
    let completion = actual
        .pointer("/public/recent_activity/recent_completions/0")
        .and_then(Value::as_object)
        .ok_or("missing public recent completion")?;
    if completion.contains_key("member_key") {
        return Err("public recent completion contains member_key".into());
    }
    let model = reference_model["model_id"]
        .as_str()
        .ok_or("invalid model reference")?;
    let observed = row(
        &actual["private"]["leaderboards"]["models"],
        "model_id",
        model,
    )?;
    compare_fields(
        observed,
        reference_model,
        &["/research_self_reported_tokens"],
    )?;
    for audience in ["private", "public"] {
        let tasks = &actual[audience]["tasks_summary"];
        let reference = &expected[audience]["tasks_summary"];
        compare_fields(
            row(tasks, "task_id", "parity")?,
            row(reference, "task_id", "parity")?,
            &[
                "/status",
                "/solvability/ready",
                "/solvability/tags",
                "/solvability_tags",
            ],
        )?;
    }
    compare_fields(
        row(&actual["private"]["tasks_summary"], "task_id", "unindexed")?,
        row(
            &expected["private"]["tasks_summary"],
            "task_id",
            "unindexed",
        )?,
        &[
            "/solvability/missing_signature_indexes",
            "/solvability/blockers",
            "/solvability/failure_history/by_class",
        ],
    )
}

async fn exercise(dsn: String, schema: String) -> Result<()> {
    let pool = PgPoolHandle::connect(&PgPoolConfig::new(dsn).with_schema(schema)).await?;
    pm_data::apply_schema_migrations(&pool, &pm_data::load_schema_bundle()?, NOW).await?;
    let fixture: Value = serde_json::from_str(EXPECTED)?;
    let mut tx = pool.begin_read_write().await?;
    sqlx::raw_sql(SEED).execute(&mut *tx).await?;
    sqlx::query(
        "UPDATE exploration_events SET model_id='research-model', harness='claude-code'
         WHERE operator='research-only' AND kind='observation'",
    )
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    verify(
        &snapshots(&pool).await?,
        &fixture,
        &fixture["private"]["leaderboards"]["models"][0],
    )?;
    // Exercise the old reader path on the same rows without migration 5's attribution columns.
    sqlx::query("ALTER TABLE exploration_events DROP COLUMN model_id, DROP COLUMN harness")
        .execute(pool.pool())
        .await?;
    let legacy_model =
        serde_json::from_str(include_str!("fixtures/live_parity_legacy_model.json"))?;
    verify(&snapshots(&pool).await?, &fixture, &legacy_model)?;
    pool.close().await;
    Ok(())
}

#[tokio::test]
async fn postgres_live_parity() -> Result<()> {
    let Ok(dsn) = env::var("PROOFMESH_DATABASE_URL") else {
        if env::var("PROOFMESH_REQUIRE_PG_TEST").as_deref() == Ok("1") {
            return Err("PROOFMESH_REQUIRE_PG_TEST=1 requires PROOFMESH_DATABASE_URL".into());
        }
        eprintln!("Skipping PG16 live parity (PROOFMESH_DATABASE_URL unset)");
        return Ok(());
    };
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn)).await?;
    let version: String = sqlx::query_scalar("SHOW server_version_num")
        .fetch_one(admin.pool())
        .await?;
    assert_eq!(
        version.parse::<u32>()? / 10000,
        16,
        "live parity requires PG16"
    );
    let mut nonce = [0u8; 12];
    getrandom::getrandom(&mut nonce).map_err(|err| format!("schema nonce: {err}"))?;
    let schema = format!("pm_parity_{}", hex::encode(nonce));
    sqlx::query(&format!("CREATE SCHEMA {schema}"))
        .execute(admin.pool())
        .await?;
    // Always drop our isolated schema, including when a nested service assertion panics.
    let tasks = tokio::task::LocalSet::new();
    let outcome = tasks
        .run_until(tasks.spawn_local(exercise(dsn, schema.clone())))
        .await;
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(admin.pool())
        .await?;
    outcome?
}

#[test]
fn rejects_status_drift_and_public_identity_leaks() {
    let expected: Value = serde_json::from_str(EXPECTED).unwrap();
    let model = &expected["private"]["leaderboards"]["models"][0];
    let mut sample = expected.clone();
    sample["public"]["recent_activity"]["recent_completions"] = json!([{}]);
    verify(&sample, &expected, model).unwrap();
    sample["public"]["recent_activity"]["recent_completions"][0]["member_key"] = Value::Null;
    assert!(verify(&sample, &expected, model)
        .unwrap_err()
        .to_string()
        .contains("member_key"));
    sample["public"]["recent_activity"]["recent_completions"] = json!([{}]);
    sample["private"]["tasks_summary"][0]["status"] = json!("OPEN");
    assert!(verify(&sample, &expected, model)
        .unwrap_err()
        .to_string()
        .contains("/status"));
}
