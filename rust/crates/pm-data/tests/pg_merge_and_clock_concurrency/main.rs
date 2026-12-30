//! READ COMMITTED merge fencing and cross-replica lease admission on real PostgreSQL.
use pm_data::{
    DataError, ExternalVerifierRepository, NodeWriteRepository, PgPoolConfig, PgPoolHandle,
    PgRepositories,
};
use pm_domain::{
    ClaimCandidate, ClaimNextNodeRequest, ClaimNodeRequest, CreateExternalVerificationJobRequest,
    RenewLeaseRequest, SaveCheckpointRequest,
};
use std::time::Duration;

#[path = "../common/test_schema.rs"]
mod test_schema;

async fn fixture() -> Option<(String, String, PgPoolHandle, PgRepositories)> {
    let Ok(dsn) = std::env::var("PROOFMESH_DATABASE_URL") else {
        assert_ne!(
            std::env::var("PROOFMESH_REQUIRE_PG_TEST").as_deref(),
            Ok("1")
        );
        return None;
    };
    let schema = test_schema::create_and_migrate(&dsn, "pm_merge_clock").await;
    let pool = PgPoolHandle::connect(&PgPoolConfig {
        max_connections: 2,
        ..PgPoolConfig::new(&dsn).with_schema(&schema)
    })
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,merge_version)
         VALUES ('t','Demo','True','[]','lean',1)",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let repo = PgRepositories::new(pool.clone());
    Some((dsn, schema, pool, repo))
}

fn claim(node: &str, now: f64) -> ClaimNodeRequest {
    ClaimNodeRequest {
        node_id: node.into(),
        member_key: "Ada".into(),
        agent_id: "Ada:1".into(),
        max_active_leases_per_member: Some(1),
        lease_ttl_seconds: 600.,
        now,
        ..Default::default()
    }
}

async fn db_now(pool: &PgPoolHandle) -> f64 {
    sqlx::query_scalar("SELECT extract(epoch FROM clock_timestamp())::float8")
        .fetch_one(pool.pool())
        .await
        .unwrap()
}

// Keep the integration tests at the crate root for exact-name filters.
include!("merge_recovery.rs");
include!("quota_clock.rs");
include!("lease_expiry.rs");
