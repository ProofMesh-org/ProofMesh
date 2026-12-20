#![allow(dead_code)]

//! Isolated PostgreSQL test schema helper for `pm-host` integration tests.

use pm_data::PgPoolHandle;

const MAX_PG_IDENT_LEN: usize = 63;
/// `queue_channel_for_schema` prepends `"pmq_"` (4 bytes) and silently falls back to the
/// global channel when `schema.len() + 4 > MAX_PG_IDENT_LEN`.
const MAX_SCHEMA_LEN: usize = MAX_PG_IDENT_LEN - 4;
/// `prefix` + `'_'` + 32-char UUID hex must fit inside `MAX_SCHEMA_LEN` (59 bytes).
const MAX_PREFIX_LEN: usize = 26;

/// Create a freshly isolated PostgreSQL schema using 128-bit `gen_random_uuid()`.
///
/// Uses bare `CREATE SCHEMA` (never `IF NOT EXISTS`) so any unexpected collision fails fast.
pub async fn create(admin: &PgPoolHandle, prefix: &str) -> String {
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
    sqlx::query(&format!("CREATE SCHEMA {schema}"))
        .execute(admin.pool())
        .await
        .unwrap();
    schema
}
