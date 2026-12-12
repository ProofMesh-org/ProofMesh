//! Use the same embedded migrations as pm-host. Each caller owns a disposable schema.
use pm_data::{PgPoolConfig, PgPoolHandle};

pub async fn migrate(config: &PgPoolConfig) {
    let schema = config.schema.as_deref().expect("explicit test schema");
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&config.dsn))
        .await
        .unwrap();
    pm_data::ensure_migration_schema(&admin, schema)
        .await
        .unwrap();
    admin.close().await;
    let pool = PgPoolHandle::connect(config).await.unwrap();
    pm_data::apply_schema_migrations(
        &pool,
        &pm_data::load_schema_bundle().unwrap(),
        1_700_000_000.,
    )
    .await
    .unwrap();
    pool.close().await;
}
