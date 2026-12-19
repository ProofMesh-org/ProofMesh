//! Unix catalogue discovery and accepted-submission polling through the trusted CLI.
use pm_data::goldbach_sync::scan::{claim_goldbach_sync_scan, DiscoveryRepository, ScanAdmission};
use pm_data::PgPoolHandle;
use pm_domain::checkpoint::{CheckpointEvent, CheckpointOutcome, CHECKPOINT_TARGET};
use pm_host::host_sync::Reader;
use pm_router::now_seconds;
use pm_service::goldbach::catalogue::ReadError;
use std::time::{Duration, Instant};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::MissedTickBehavior;

/// Spawns the opt-in background Goldbach gap-discovery loop (#726 slice 1).
///
/// Each eligible tick claims one incremental `catalogue-status` read and
/// diffs it against local tasks; the discovered-missing list and the health
/// snapshot are persisted under `goldbach_sync_health`. The loop never fetches
/// per-gap details and never writes business rows: task creation stays on the
/// authenticated selective-import path, so the upstream detail endpoint is not
/// scanned and the site rate-limit contract is respected.
///
/// Failures (upstream unavailable or rate limited) are recorded into the
/// snapshot as `last_error`/`retry_after` without touching the last successful
/// counts. `MissedTickBehavior::Skip` keeps a slow scan from stacking.
///
/// Unix-only: the trusted-CLI reader (`host_sync`) that feeds this loop is a
/// Unix host adapter, mirroring the single-round `--sync-goldbach` command.
pub fn spawn_goldbach_sync_scan_loop<R>(
    pool: PgPoolHandle,
    reader: R,
    interval: Duration,
    allow: Vec<String>,
    mut shutdown_rx: watch::Receiver<bool>,
) -> JoinHandle<()>
where
    R: Reader + Send + Sync + 'static,
{
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(interval);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let repo = pm_data::PgRepositories::new(pool);
        // Also retain a local 429 if storage fails after the upstream read.
        let mut retry_after = 0.;

        loop {
            if *shutdown_rx.borrow() {
                break;
            }
            let triggered = tokio::select! {
                _ = shutdown_rx.changed() => false,
                _ = ticker.tick() => true,
            };
            if !triggered || *shutdown_rx.borrow() {
                break;
            }
            let now = now_seconds();
            // Schedule from the actual start, so timer jitter cannot put the
            // next tick just before our own persisted cadence deadline.
            ticker.reset();
            retry_after =
                goldbach_sync_scan_once(&repo, &reader, now, retry_after, interval, &allow).await;
        }
        tracing::info!("background goldbach gap discovery stopped");
    })
}

/// Read shared backoff and claim the scan on every tick, including the first
/// tick after restart. A missing or invalid storage response is not permission
/// to contact the catalogue.
pub async fn goldbach_sync_scan_once(
    repo: &impl DiscoveryRepository,
    reader: &impl Reader,
    now: f64,
    local_retry_after: f64,
    interval: Duration,
    allow: &[String],
) -> f64 {
    let claim = match claim_goldbach_sync_scan(
        repo,
        now,
        local_retry_after,
        interval,
        pm_host::gateway_status::CATALOGUE_TIMEOUT,
    )
    .await
    {
        Ok(ScanAdmission::Ready(claim)) => claim,
        Err(error) => {
            tracing::warn!(error = %error, "goldbach discovery claim failed; skipping tick");
            return local_retry_after;
        }
        Ok(ScanAdmission::Deferred { until, retry_after }) => {
            tracing::info!(
                until,
                retry_after,
                "goldbach gap discovery deferred by shared scan deadline"
            );
            if tracing::enabled!(target: CHECKPOINT_TARGET, tracing::Level::INFO) {
                let ev = CheckpointEvent::new("background", "goldbach_sync", "sync.scan.deferred")
                    .outcome(CheckpointOutcome::Ok)
                    .detail_kv("until", serde_json::json!(until))
                    .detail_kv("retry_after", serde_json::json!(retry_after));
                tracing::info!(
                    target: CHECKPOINT_TARGET,
                    checkpoint_json = %ev.to_json_line()
                );
            }
            return retry_after;
        }
    };
    let started = Instant::now();
    let outcome = reader.catalogue().await;
    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
    let (err_code, retry_after) = match outcome {
        Ok(catalogue) => match claim.complete(repo, &catalogue, allow).await {
            Ok(report) => {
                tracing::info!(
                    open_gaps = report.open_gaps,
                    imported_gaps = report.imported_gaps,
                    missing_total = report.missing_total,
                    candidates = report.candidates,
                    invalid_skipped = report.invalid_skipped,
                    "goldbach gap discovery pass completed"
                );
                if tracing::enabled!(target: CHECKPOINT_TARGET, tracing::Level::INFO) {
                    let ev = CheckpointEvent::new("background", "goldbach_sync", "sync.scan.done")
                        .outcome(CheckpointOutcome::Ok)
                        .elapsed_ms(elapsed_ms)
                        .detail_kv("open_gaps", serde_json::json!(report.open_gaps))
                        .detail_kv("imported_gaps", serde_json::json!(report.imported_gaps))
                        .detail_kv("missing_total", serde_json::json!(report.missing_total))
                        .detail_kv("candidates", serde_json::json!(report.candidates))
                        .detail_kv("invalid_skipped", serde_json::json!(report.invalid_skipped))
                        .detail_kv(
                            "catalogue_revision",
                            serde_json::json!(report.catalogue_revision),
                        );
                    tracing::info!(
                        target: CHECKPOINT_TARGET,
                        checkpoint_json = %ev.to_json_line()
                    );
                }
                return 0.;
            }
            Err(error) => {
                tracing::warn!(error = %error, "goldbach gap discovery scan failed");
                (error.to_string(), 0.)
            }
        },
        Err(ReadError::RateLimited(until)) if until.is_finite() && until > now => {
            tracing::warn!(retry_after = until, "goldbach catalogue rate limited");
            ("rate_limited".to_string(), until)
        }
        Err(error) => {
            tracing::warn!(error = ?error, "goldbach catalogue read failed");
            (format!("{error:?}"), 0.)
        }
    };
    let until = claim
        .fail(repo, &err_code, retry_after)
        .await
        .unwrap_or_else(|error| {
            tracing::warn!(error = %error, "could not persist goldbach discovery failure");
            retry_after
        });
    if tracing::enabled!(target: CHECKPOINT_TARGET, tracing::Level::INFO) {
        let ev = CheckpointEvent::new("background", "goldbach_sync", "sync.scan.done")
            .outcome(CheckpointOutcome::Error)
            .elapsed_ms(elapsed_ms)
            .error_code(Some(err_code))
            .detail_kv("retry_after", serde_json::json!(until));
        tracing::info!(target: CHECKPOINT_TARGET, checkpoint_json = %ev.to_json_line());
    }
    until
}

pub async fn goldbach_accepted_status_once(
    pool: &PgPoolHandle,
    cli: &std::path::Path,
    state_dir: &std::path::Path,
    site: &str,
    now: f64,
    shutdown: Option<&watch::Receiver<bool>>,
) -> usize {
    let mut frozen = 0usize;
    let (outbox, jobs, hook_on) = match pm_data::goldbach_receipt::accepted_poll_inputs(pool).await
    {
        Ok(inputs) => inputs,
        Err(_) => return 0,
    };
    if !hook_on {
        return 0;
    }
    let Some(entries) = outbox["entries"].as_object() else {
        return 0;
    };
    for (key, entry) in entries {
        // Honour a stop request between entries: a large backlog must not hold
        // the runtime past a shutdown signal mid-tick.
        if let Some(rx) = shutdown {
            if *rx.borrow() {
                break;
            }
        }
        if entry["action"].as_str() != Some("submit") {
            continue;
        }
        // Already frozen: never re-run the external status CLI for a historical
        // accepted task on every tick.
        if entry["remote_status"].as_str() == Some("accepted") {
            continue;
        }
        let Some(task) = entry["task_id"].as_str().filter(|t| !t.is_empty()) else {
            continue;
        };
        // task_id becomes a path component under state_dir: reject anything
        // that could escape it.
        if task == "."
            || task == ".."
            || task.contains('/')
            || task.contains('\\')
            || task.contains("..")
        {
            continue;
        }
        let job = &jobs["jobs"][task];
        let attempt = job["attempt"].as_u64().unwrap_or(0);
        let dir = if attempt == 0 {
            state_dir.join(task)
        } else {
            state_dir.join(format!("{task}.{attempt}"))
        };
        if !dir.is_absolute() {
            continue;
        }
        // A symlink under state_dir could point outside it; when the target
        // exists, require its canonical path to stay under state_dir.
        if let (Ok(canonical_state), Ok(canonical_dir)) =
            (state_dir.canonicalize(), dir.canonicalize())
        {
            if !canonical_dir.starts_with(&canonical_state) {
                continue;
            }
        }
        let cli = cli.to_path_buf();
        let site_owned = site.to_string();
        let dir_for_read = dir.clone();
        let status = match tokio::task::spawn_blocking(move || {
            pm_host::gateway_status::read_status_at(&cli, &dir_for_read, &site_owned)
        })
        .await
        {
            Ok(Ok(status)) => status,
            _ => continue,
        };
        if status["state"].as_str() != Some("accepted")
            || status["verdict"].as_str() != Some("ACCEPTED")
        {
            continue;
        }
        let desk = job["problem"].as_str().unwrap_or("goldbach");
        match pm_data::goldbach_receipt::record_accepted_status(pool, key, now, &status, desk).await
        {
            Ok(true) => frozen += 1,
            Ok(false) => {}
            Err(err) => {
                tracing::warn!(target: "proofmesh.report", %err, key = %key, "accepted freeze rejected")
            }
        }
    }
    frozen
}

/// Opt-in background loop around [`goldbach_accepted_status_once`].
pub fn spawn_goldbach_accepted_status_loop(
    pool: PgPoolHandle,
    cli: std::path::PathBuf,
    state_dir: std::path::PathBuf,
    site: String,
    interval: Duration,
    mut shutdown_rx: watch::Receiver<bool>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(interval);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
        loop {
            if *shutdown_rx.borrow() {
                break;
            }
            let triggered = tokio::select! {
                _ = shutdown_rx.changed() => false,
                _ = ticker.tick() => true,
            };
            if !triggered || *shutdown_rx.borrow() {
                break;
            }
            let now = now_seconds();
            let frozen = goldbach_accepted_status_once(
                &pool,
                &cli,
                &state_dir,
                &site,
                now,
                Some(&shutdown_rx),
            )
            .await;
            if frozen > 0 {
                tracing::info!(target: "proofmesh.report", frozen, "accepted statuses frozen");
            }
            // Mirror newly credited main-site heartbeat (保底) hours into the
            // local ledger as floor events; the ledger switch gates the write.
            match pm_data::score_ledger::ingest_floor_credits(&pool, now).await {
                Ok(floor) if floor > 0 => {
                    tracing::info!(target: "proofmesh.report", floor, "floor credits ingested")
                }
                Ok(_) => {}
                Err(err) => {
                    tracing::warn!(target: "proofmesh.report", %err, "floor credit ingest failed")
                }
            }
        }
        tracing::info!("background goldbach accepted status loop stopped");
    })
}
