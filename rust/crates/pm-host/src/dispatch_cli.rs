use pm_data::{goldbach_receipt::PendingObservation, PgPoolHandle, PgRepositories};
use pm_domain::goldbach_receipt::Observation;
use pm_router::now_seconds;
use std::{error::Error, path::Path};

pub(super) async fn run(args: Vec<String>) -> Result<(), Box<dyn Error>> {
    let (cli, state, id, key, apply) = match args.as_slice() {
        [cli, state, id, key] => (cli, state, id, key, false),
        [cli, state, id, key, flag] if flag == "--apply" => (cli, state, id, key, true),
        _ => {
            return Err(
                "usage: pm-host --dispatch-goldbach /ABS/CLI /ABS/STATE TASK KEY [--apply]".into(),
            )
        }
    };
    let config = crate::migrate_cli::MigrationConfig::from_env()
        .map_err(|_| "invalid database configuration")?;
    let pool = PgPoolHandle::connect_isolated(&config.pool)
        .await
        .map_err(|_| "explicit migrated PostgreSQL schema required")?;
    crate::wiring::verify_startup_schema_migrations(PgRepositories::new(pool.clone()))
        .await
        .map_err(|_| "schema verification failed")?;
    let guard = pm_host::gateway_dispatch::dispatch(
        &pool,
        Path::new(cli),
        Path::new(state),
        id,
        key,
        apply,
    )
    .await?;
    if !apply {
        println!("would_dispatch");
        return Ok(());
    }
    let unknown = "upload unconfirmed; reconcile before any retry";
    let pending = PendingObservation::start(&pool, key, now_seconds())
        .await
        .map_err(|_| unknown)?
        .ok_or(unknown)?;
    let (status, requested) =
        crate::upload_recovery::read_evidence(Path::new(cli), &guard.checkout).ok_or(unknown)?;
    let result = pending
        .finish(
            &pool,
            now_seconds(),
            Observation {
                status: &status,
                requested: &requested,
            },
            true,
        )
        .await
        .map_err(|_| unknown)?;
    crate::upload_recovery::report(result, true)
}
