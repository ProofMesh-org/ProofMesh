//! For parallel PG suites whose fixtures own and drop their own schemas.

use pm_data::PgPoolHandle;

pub async fn create(admin: &PgPoolHandle, prefix: &str) -> String {
    // Keep the complete random suffix within PostgreSQL's 63-byte identifier limit.
    assert!(prefix.len() <= 30 && prefix.bytes().all(|b| b.is_ascii_lowercase() || b == b'_'));
    let suffix: String = sqlx::query_scalar("SELECT replace(gen_random_uuid()::text, '-', '')")
        .fetch_one(admin.pool())
        .await
        .unwrap();
    let schema = format!("{prefix}_{suffix}");
    // Each caller will DROP its schema, so an existing name must fail here.
    sqlx::query(&format!("CREATE SCHEMA {schema}"))
        .execute(admin.pool())
        .await
        .unwrap();
    schema
}
