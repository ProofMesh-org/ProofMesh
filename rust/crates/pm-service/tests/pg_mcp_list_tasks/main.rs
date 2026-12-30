//! Native task tools against PostgreSQL. Cover the error contract for corrupt
//! task JSON (#807) and validation before creating a task and its root (#785).

use pm_data::{PgPoolConfig, PgPoolHandle, PgRepositories};
use pm_service::auth::{AuthContext, StaticTokenConfig};
use pm_service::live::{tiers::TierConfig, LiveService};
use pm_service::mcp::planner_tools::RepositoryPlannerTools;
use pm_service::mcp::{McpConfig, McpOutcome, McpService, McpSession};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::sync::Arc;

mod dispatch_claim;

struct Cleanup {
    admin: PgPoolHandle,
    schema: String,
}

impl Cleanup {
    async fn finish(self) {
        sqlx::query(&format!("DROP SCHEMA {} CASCADE", self.schema))
            .execute(self.admin.pool())
            .await
            .unwrap();
        self.admin.close().await;
    }
}

async fn fixture() -> Option<(PgPoolHandle, Cleanup)> {
    let Ok(dsn) = std::env::var("PROOFMESH_DATABASE_URL") else {
        assert_ne!(
            std::env::var("PROOFMESH_REQUIRE_PG_TEST").as_deref(),
            Ok("1"),
            "PROOFMESH_REQUIRE_PG_TEST=1 requires PROOFMESH_DATABASE_URL"
        );
        return None;
    };
    let mut nonce = [0u8; 8];
    getrandom::getrandom(&mut nonce).unwrap();
    let schema = format!("pm_mcp_list_{}", hex::encode(nonce));
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
        .await
        .unwrap();
    sqlx::query(&format!("CREATE SCHEMA {schema}"))
        .execute(admin.pool())
        .await
        .unwrap();
    let pool = PgPoolHandle::connect(&PgPoolConfig::new(&dsn).with_schema(&schema))
        .await
        .unwrap();
    pm_data::apply_schema_migrations(
        &pool,
        &pm_data::load_schema_bundle().unwrap(),
        1_700_000_000.,
    )
    .await
    .unwrap();
    Some((pool, Cleanup { admin, schema }))
}

// Keep direct tests at the crate root so their libtest names stay unchanged.
include!("list_and_create.rs");
include!("dispatch_policy.rs");
include!("notice_replay.rs");
include!("replan.rs");
include!("node_claims.rs");
include!("manage_task.rs");
