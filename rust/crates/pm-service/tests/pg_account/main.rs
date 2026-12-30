//! Account, Prover instance, Personal Access Token (`pmt_`), GitHub Web session,
//! admin control, and schema migration service tests against real PostgreSQL 16 (`PgRepositories`).

use pm_data::{PgPoolConfig, PgPoolHandle, PgRepositories};
use pm_domain::*;
use pm_service::account::{
    migration_checksum, sha256_hex, AdminControlService, GitHubAccountService, PatTokenService,
    ProverInstanceService, SchemaMigrationService, SecretGenerator,
};
use serde_json::json;
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

struct Cleanup {
    admin: PgPoolHandle,
    pool: PgPoolHandle,
    schema: String,
}

impl Cleanup {
    async fn finish(self) {
        self.pool.close().await;
        sqlx::query(&format!("DROP SCHEMA {} CASCADE", self.schema))
            .execute(self.admin.pool())
            .await
            .unwrap();
        self.admin.close().await;
    }
}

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

async fn fixture() -> Option<(PgPoolHandle, PgRepositories, Cleanup)> {
    let dsn = test_dsn()?;
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
        .await
        .unwrap();
    let suffix: String = sqlx::query_scalar("SELECT replace(gen_random_uuid()::text, '-', '')")
        .fetch_one(admin.pool())
        .await
        .unwrap();
    let schema = format!("pm_account_svc_{suffix}");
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
    let repo = PgRepositories::new(pool.clone());
    let cleanup = Cleanup {
        admin,
        pool: pool.clone(),
        schema,
    };
    Some((pool, repo, cleanup))
}

struct FixedSecrets(AtomicU64);

impl FixedSecrets {
    fn new() -> Arc<Self> {
        Arc::new(Self(AtomicU64::new(1)))
    }
}

impl SecretGenerator for FixedSecrets {
    fn random_bytes(&self, len: usize) -> Result<Vec<u8>, DomainError> {
        let n = self.0.fetch_add(1, Ordering::Relaxed) as u8;
        Ok((0..len).map(|i| n.wrapping_add(i as u8)).collect())
    }
}

async fn seed_member(
    pool: &PgPoolHandle,
    github_id: i64,
    login: &str,
    member_id: &str,
    roles: &[&str],
    joined_at: f64,
) {
    let encoded = serde_json::to_string(roles).unwrap();
    sqlx::query(
        "INSERT INTO github_members (github_id, login, member_id, roles, joined_at) \
         VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(github_id)
    .bind(login)
    .bind(member_id)
    .bind(encoded)
    .bind(joined_at)
    .execute(pool.pool())
    .await
    .unwrap();
}

async fn fetch_member_roles(pool: &PgPoolHandle, github_id: i64) -> Option<Vec<String>> {
    let raw: Option<String> =
        sqlx::query_scalar("SELECT roles FROM github_members WHERE github_id = $1")
            .bind(github_id)
            .fetch_optional(pool.pool())
            .await
            .unwrap();
    raw.map(|r| serde_json::from_str(&r).unwrap())
}

async fn member_count(pool: &PgPoolHandle) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM github_members")
        .fetch_one(pool.pool())
        .await
        .unwrap()
}

// Include the tests at the crate root to preserve their libtest names.
include!("schema_migration.rs");
include!("prover_instances.rs");
include!("github_admin.rs");
include!("pat_lifecycle.rs");
include!("pat_auth.rs");
