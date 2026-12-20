//! Composition root (`pm-host`) for the ProofMesh Rust Host control plane.
//!
//! This is the only crate allowed to wire `pm-data`, `pm-service`, and
//! `pm-router` together, and the only crate allowed to depend on an HTTP client.

#[cfg(unix)]
mod archive_capacity_cli;
mod background;
mod checkpoint_sink;
mod config;
#[cfg(unix)]
mod dispatch_cli;
mod migrate_cli;
#[cfg(unix)]
mod sync_cli;
mod upload_recovery;
mod wiring;

use std::error::Error;

use tokio::net::TcpListener;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{EnvFilter, Layer};

use crate::checkpoint_sink::{CheckpointLayer, CheckpointSinkConfig};
use crate::config::HostConfig;
use crate::wiring::build_host_runtime;

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
}

fn main() -> Result<(), Box<dyn Error>> {
    // Keep local inspection independent of the runtime and Host configuration.
    #[cfg(unix)]
    {
        let mut args = std::env::args_os().skip(1);
        if args.next().is_some_and(|arg| arg == "--archive-capacity") {
            return archive_capacity_cli::run(args);
        }
    }
    run_async()
}

#[tokio::main]
async fn run_async() -> Result<(), Box<dyn Error>> {
    let args = std::env::args().skip(1);
    let mut args = args.peekable();
    #[cfg(unix)]
    if args.peek().is_some_and(|arg| arg == "--dispatch-goldbach") {
        args.next();
        return dispatch_cli::run(args.collect()).await;
    }
    #[cfg(unix)]
    if args.peek().is_some_and(|arg| arg == "--sync-goldbach") {
        args.next();
        return sync_cli::run(args.collect()).await;
    }
    if args.peek().is_some_and(|arg| arg == "--reconcile-upload") {
        args.next();
        return upload_recovery::run(args.collect()).await;
    }
    #[cfg(unix)]
    if args.peek().is_some_and(|arg| arg == "--replay-events") {
        args.next();
        return replay_events(args.collect()).await;
    }
    match migrate_cli::parse_args(args) {
        Ok(migrate_cli::CliCommand::Serve) => run_server().await,
        Ok(migrate_cli::CliCommand::Migrate) => {
            std::process::exit(migrate_cli::run_migration_from_env().await);
        }
        Err(error) => {
            eprintln!("{error}\n{}", migrate_cli::USAGE);
            std::process::exit(1);
        }
    }
}

#[cfg(unix)]
async fn replay_events(args: Vec<String>) -> Result<(), Box<dyn Error>> {
    use pm_data::event_outbox::ReplayRange;
    const USAGE: &str = "usage: pm-host --replay-events cursor|source-ms START END NEW_DIRECTORY";
    let [kind, start, end, dir] = args.as_slice() else {
        return Err(USAGE.into());
    };
    let (start, end) = (start.parse::<i64>()?, end.parse::<i64>()?);
    let range = match kind.as_str() {
        "cursor" => ReplayRange::Cursor(start, end),
        "source-ms" => ReplayRange::SourceMs(start, end),
        _ => return Err(USAGE.into()),
    };
    let config = migrate_cli::MigrationConfig::from_env()
        .map_err(|_| "invalid PostgreSQL replay configuration")?;
    let pool = pm_data::PgPoolHandle::connect(&config.pool)
        .await
        .map_err(|_| "replay database unavailable")?;
    let count = pm_host::archive::replay::export(&pool, range, std::path::Path::new(dir)).await?;
    println!("exported {count} events");
    Ok(())
}

async fn run_server() -> Result<(), Box<dyn Error>> {
    let mut env_filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into());
    if let Ok(directive) = format!("{}=off", pm_domain::CHECKPOINT_TARGET).parse() {
        env_filter = env_filter.add_directive(directive);
    }
    let checkpoint_cfg = CheckpointSinkConfig::from_env();
    let checkpoint_layer = CheckpointLayer::from_config(&checkpoint_cfg)
        .map_err(|error| format!("checkpoint log configuration error: {error}"))?;
    #[cfg(unix)]
    let (archive_maint_tx, archive_maint_rx) = tokio::sync::watch::channel(false);
    #[cfg(unix)]
    let archive_maint_handle = checkpoint_layer.start_maintenance(archive_maint_rx);
    #[cfg(unix)]
    let event_archive = match std::env::var("PROOFMESH_EVENT_CONSUMER").as_deref() {
        Ok("1") => Some(
            checkpoint_layer
                .archive
                .clone()
                .ok_or("event consumer requires PROOFMESH_ARCHIVE_DIR")?,
        ),
        Ok("0") | Err(std::env::VarError::NotPresent) => None,
        _ => return Err("PROOFMESH_EVENT_CONSUMER must be 0 or 1".into()),
    };
    let checkpoint_filter = CheckpointLayer::layer_filter(
        checkpoint_cfg.enabled || checkpoint_cfg.archive_dir.is_some(),
    );
    tracing_subscriber::registry()
        .with(tracing_subscriber::fmt::layer().with_filter(env_filter))
        .with(checkpoint_layer.with_filter(checkpoint_filter))
        .init();

    let config = HostConfig::from_env().map_err(|error| format!("configuration error: {error}"))?;
    let runtime = build_host_runtime(
        &config,
        #[cfg(unix)]
        event_archive,
    )
    .await?;
    let listener = TcpListener::bind(config.bind).await?;
    tracing::info!(
        addr = %config.bind,
        routes = ?config.routes.iter().map(|group| group.as_str()).collect::<Vec<_>>(),
        db_wired = config.database_url.is_some(),
        background_tasks = !runtime.background.is_empty(),
        backend = %config.backend,
        timeout_secs = config.timeout.as_secs(),
        traffic = ?config.traffic,
        public_dashboard = config.public_dashboard,
        github_login = config.github_login,
        metacognition = config.metacognition,
        client_artifacts_hosted = config.client_artifacts_hosted,
        build_commit = config.build_commit.as_deref(),
        deployed_at = config.deployed_at.as_deref(),
        public_live_cache_secs = config.public_live_cache.as_secs(),
        checkpoint_log_enabled = checkpoint_cfg.enabled,
        checkpoint_log_file = checkpoint_cfg.path.is_some(),
        "pm-host listening"
    );

    let serve_result = axum::serve(
        listener,
        runtime
            .router
            .into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal())
    .await;
    runtime.background.shutdown().await;
    #[cfg(unix)]
    {
        let _ = archive_maint_tx.send(true);
        if let Some(handle) = archive_maint_handle {
            let _ = handle.await;
        }
    }
    serve_result?;
    Ok(())
}

#[cfg(test)]
mod tests;
