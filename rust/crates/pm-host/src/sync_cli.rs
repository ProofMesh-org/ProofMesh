use pm_data::{PgPoolHandle, PgRepositories};
use pm_host::host_sync::{tick, PublicReader};
use std::error::Error;

pub(super) async fn run(args: Vec<String>) -> Result<(), Box<dyn Error>> {
    let (cli, apply) = match args.as_slice() {
        [path] => (path, false),
        [path, flag] if flag == "--apply" => (path, true),
        _ => return Err("usage: pm-host --sync-goldbach /absolute/path/to/cli [--apply]".into()),
    };
    let site =
        std::env::var("GOLDBACH_SITE").unwrap_or_else(|_| "https://www.goldbach.tech".into());
    let reader =
        PublicReader::new(cli.into(), &site).map_err(|_| "invalid public reader configuration")?;
    let config = crate::migrate_cli::MigrationConfig::from_env()
        .map_err(|_| "invalid database configuration")?;
    let pool = PgPoolHandle::connect_isolated(&config.pool)
        .await
        .map_err(|_| "explicit migrated PostgreSQL schema required")?;
    crate::wiring::verify_startup_schema_migrations(PgRepositories::new(pool.clone()))
        .await
        .map_err(|_| "schema verification failed")?;
    if apply {
        use crate::checkpoint_sink::{CheckpointLayer, CheckpointSinkConfig};
        use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};
        let mut cfg = CheckpointSinkConfig::from_env();
        // The long-running Host owns its archive directory and exclusive lock.
        cfg.archive_dir = None;
        if cfg.enabled {
            let sink = CheckpointLayer::from_config(&cfg)
                .map_err(|_| "checkpoint configuration failed")?;
            tracing_subscriber::registry().with(sink).try_init()?;
        }
    }
    let result = tick(&pool, &reader, pm_router::now_seconds(), apply)
        .await
        .map_err(|_| "Goldbach tick failed; check upstream and database state")?;
    println!("{result}");
    if result["full_read_failed"] == true {
        return Err("full catalogue unavailable".into());
    }
    Ok(())
}
