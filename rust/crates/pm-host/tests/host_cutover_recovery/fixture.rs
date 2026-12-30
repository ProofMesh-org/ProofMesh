use super::{host_command, verifier::VerifierStub, PROOF_SUBMISSION};
use pm_data::{PgPoolConfig, PgPoolHandle};
use pm_service::planner::generate_entity_id;
use std::env;

async fn migrate_schema(dsn: &str, schema: &str) {
    let status = host_command(dsn, schema)
        .arg("--migrate")
        .status()
        .expect("run pm-host --migrate");
    assert!(status.success(), "pm-host --migrate failed with {status}");
}

async fn create_fixture() -> Option<(String, PgPoolHandle, String, VerifierStub)> {
    let Ok(dsn) = env::var("PROOFMESH_DATABASE_URL") else {
        assert_ne!(
            env::var("PROOFMESH_REQUIRE_PG_TEST").as_deref(),
            Ok("1"),
            "PROOFMESH_REQUIRE_PG_TEST=1 requires PROOFMESH_DATABASE_URL"
        );
        eprintln!("Skipping Host cutover recovery test (PROOFMESH_DATABASE_URL unset)");
        return None;
    };
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
        .await
        .expect("connect PG16 test database");
    let schema = generate_entity_id("pm_cutover").expect("generate test schema");
    sqlx::query(&format!("CREATE SCHEMA {schema}"))
        .execute(admin.pool())
        .await
        .expect("create isolated test schema");
    migrate_schema(&dsn, &schema).await;
    Some((dsn, admin, schema, VerifierStub::start()))
}

async fn finish_fixture(admin: PgPoolHandle, schema: &str) {
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(admin.pool())
        .await
        .expect("drop isolated test schema");
    admin.close().await;
}

pub(super) async fn durable_state(
    pool: &PgPoolHandle,
    task_id: &str,
    node_id: &str,
) -> (String, i32, i64) {
    let row: (String, i32, i64) = sqlx::query_as(
        "SELECT draft_checkpoint, lease_epoch, count(*) OVER ()
         FROM nodes WHERE task_id=$1 AND node_id=$2",
    )
    .bind(task_id)
    .bind(node_id)
    .fetch_one(pool.pool())
    .await
    .expect("read durable node state");
    row
}

pub(super) async fn durable_counts(pool: &PgPoolHandle, node_id: &str) -> (i64, i64, i64, i64) {
    sqlx::query_as(
        "SELECT
            (SELECT count(*) FROM nodes WHERE node_id=$1),
            (SELECT count(*) FROM contribution_sessions WHERE node_id=$1 AND outcome='ACTIVE'),
            (SELECT count(*) FROM external_verification_jobs WHERE node_id=$1 AND submission_id=$2),
            (SELECT count(*) FROM submission_receipts WHERE node_id=$1)",
    )
    .bind(node_id)
    .bind(PROOF_SUBMISSION)
    .fetch_one(pool.pool())
    .await
    .expect("read durable recovery counts")
}

pub(super) async fn run_fixture<F, Fut>(exercise: F)
where
    F: FnOnce(String, PgPoolHandle, String, String) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let Some((dsn, admin, schema, verifier)) = create_fixture().await else {
        return;
    };
    let cleanup_schema = schema.clone();
    let verifier_url = verifier.url();
    let exercise_pool =
        PgPoolHandle::connect_isolated(&PgPoolConfig::new(&dsn).with_schema(&schema))
            .await
            .expect("connect isolated exercise pool");
    let outcome = tokio::spawn(exercise(dsn, exercise_pool, schema, verifier_url)).await;
    drop(verifier);
    finish_fixture(admin, &cleanup_schema).await;
    outcome.expect("Host recovery exercise task")
}
