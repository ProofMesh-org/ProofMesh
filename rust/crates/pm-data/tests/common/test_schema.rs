#![allow(dead_code)]

//! For parallel PG suites whose fixtures own and drop their own schemas.

use pm_data::{PgPoolConfig, PgPoolHandle};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_PG_IDENT_LEN: usize = 63;
/// `queue_channel_for_schema` prepends `"pmq_"` (4 bytes) and silently falls back to the
/// global channel when `schema.len() + 4 > MAX_PG_IDENT_LEN`.
const MAX_SCHEMA_LEN: usize = MAX_PG_IDENT_LEN - 4;
/// `prefix` + `'_'` + 32-char UUID hex must fit inside `MAX_SCHEMA_LEN` (59 bytes).
const MAX_PREFIX_LEN: usize = 26;
static NEXT_SCHEMA_SEQ: AtomicU64 = AtomicU64::new(0);

fn validate_prefix(prefix: &str) {
    let mut bytes = prefix.bytes();
    assert!(
        !prefix.is_empty()
            && prefix.len() <= MAX_PREFIX_LEN
            && bytes
                .next()
                .is_some_and(|b| b.is_ascii_lowercase() || b == b'_')
            && bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'),
        "invalid PostgreSQL test schema prefix (must be 1..={MAX_PREFIX_LEN} lowercase ASCII/digit/underscore): {prefix:?}"
    );
}

/// Generate a collision-free schema name without creating it in PostgreSQL.
///
/// Used only by tests that explicitly verify missing-schema rejection or
/// `ensure_migration_schema` / migration bootstrap behavior.
pub fn unique_name(prefix: &str) -> String {
    validate_prefix(prefix);
    let pid = std::process::id();
    let seq = NEXT_SCHEMA_SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as u64;
    let schema = format!("{prefix}_{pid:x}_{seq:x}_{nanos:016x}");
    assert!(
        schema.len() <= MAX_SCHEMA_LEN,
        "generated PostgreSQL schema name exceeds {MAX_SCHEMA_LEN}-byte limit: {schema} ({} bytes)",
        schema.len()
    );
    schema
}

/// Create an isolated PostgreSQL schema using 128-bit `gen_random_uuid()`.
///
/// Uses bare `CREATE SCHEMA` (never `IF NOT EXISTS`) so any collision fails fast.
pub async fn create(admin: &PgPoolHandle, prefix: &str) -> String {
    validate_prefix(prefix);
    let suffix: String = sqlx::query_scalar("SELECT replace(gen_random_uuid()::text, '-', '')")
        .fetch_one(admin.pool())
        .await
        .unwrap();
    let schema = format!("{prefix}_{suffix}");
    assert!(
        schema.len() <= MAX_SCHEMA_LEN,
        "generated PostgreSQL schema name exceeds {MAX_SCHEMA_LEN}-byte limit: {schema} ({} bytes)",
        schema.len()
    );
    // Each caller will DROP its schema, so an existing name must fail here.
    sqlx::query(&format!("CREATE SCHEMA {schema}"))
        .execute(admin.pool())
        .await
        .unwrap();
    schema
}

/// Create an isolated schema via `create` and apply the embedded migration bundle.
pub async fn create_and_migrate(dsn: &str, prefix: &str) -> String {
    let admin = PgPoolHandle::connect(&PgPoolConfig {
        max_connections: 1,
        ..PgPoolConfig::new(dsn)
    })
    .await
    .unwrap();
    let schema = create(&admin, prefix).await;
    admin.close().await;
    let config = PgPoolConfig::new(dsn).with_schema(&schema);
    let pool = PgPoolHandle::connect(&config).await.unwrap();
    pm_data::apply_schema_migrations(
        &pool,
        &pm_data::load_schema_bundle().unwrap(),
        1_700_000_000.,
    )
    .await
    .unwrap();
    pool.close().await;
    schema
}

/// Drop a disposable test schema using a dedicated single-connection admin pool.
pub async fn drop(dsn: &str, schema: &str) {
    let admin = PgPoolHandle::connect(&PgPoolConfig {
        max_connections: 1,
        ..PgPoolConfig::new(dsn)
    })
    .await
    .unwrap();
    sqlx::query(&format!("DROP SCHEMA IF EXISTS \"{schema}\" CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
    admin.close().await;
}
