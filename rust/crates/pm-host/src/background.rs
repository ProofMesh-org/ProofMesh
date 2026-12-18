//! Background single-active lease reclaimer, opt-in result-patrol loop
//! (#642), PostgreSQL `LISTEN/NOTIFY` queue listener, and lock-free host
//! runtime telemetry for `/metrics`.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[cfg(unix)]
use pm_data::goldbach_sync::scan::{claim_goldbach_sync_scan, DiscoveryRepository, ScanAdmission};
use pm_data::{DataError, LeaseReclaimer, PatrolRepository, PgPoolHandle, PgQueueNotifier};
use pm_domain::checkpoint::{CheckpointEvent, CheckpointOutcome, CHECKPOINT_TARGET};
use pm_domain::{HostRuntimeMetrics, QueueEvent, ReclaimReport};
#[cfg(unix)]
use pm_host::host_sync::Reader;
use pm_router::{now_seconds, RouterTelemetry};
#[cfg(unix)]
use pm_service::goldbach::catalogue::ReadError;
use pm_service::run_result_patrol;
use tokio::sync::{broadcast, watch};
use tokio::task::JoinHandle;
use tokio::time::MissedTickBehavior;

const NOTIFY_RECONNECT_MIN: Duration = Duration::from_millis(250);
const NOTIFY_RECONNECT_MAX: Duration = Duration::from_secs(5);

/// Live in-process runtime metrics exposed on `GET /metrics`.
pub struct HostTelemetry {
    router: Arc<RouterTelemetry>,
    pool: Option<PgPoolHandle>,
    reclaim_leader_runs_total: AtomicU64,
    reclaim_skipped_runs_total: AtomicU64,
    reclaimed_items_total: AtomicU64,
    queue_notify_events_total: AtomicU64,
    queue_notify_reconnects_total: AtomicU64,
}

impl HostTelemetry {
    pub fn new(router: Arc<RouterTelemetry>, pool: Option<PgPoolHandle>) -> Self {
        Self {
            router,
            pool,
            reclaim_leader_runs_total: AtomicU64::new(0),
            reclaim_skipped_runs_total: AtomicU64::new(0),
            reclaimed_items_total: AtomicU64::new(0),
            queue_notify_events_total: AtomicU64::new(0),
            queue_notify_reconnects_total: AtomicU64::new(0),
        }
    }

    pub fn record_reclaim(&self, report: &ReclaimReport) {
        if report.acquired_lock {
            self.reclaim_leader_runs_total
                .fetch_add(1, Ordering::Relaxed);
            let reclaimed = report.total_reclaimed();
            if reclaimed > 0 {
                self.reclaimed_items_total
                    .fetch_add(reclaimed, Ordering::Relaxed);
            }
        } else {
            self.reclaim_skipped_runs_total
                .fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn record_notify_event(&self) {
        self.queue_notify_events_total
            .fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_notify_reconnect(&self) {
        self.queue_notify_reconnects_total
            .fetch_add(1, Ordering::Relaxed);
    }

    pub fn snapshot(&self) -> HostRuntimeMetrics {
        let (db_pool_connections, db_pool_idle_connections) = match &self.pool {
            Some(handle) => (handle.pool().size(), handle.pool().num_idle()),
            None => (0, 0),
        };
        let (
            http_requests_total,
            http_request_duration_seconds_sum,
            http_request_duration_seconds_count,
        ) = self.router.snapshot();
        HostRuntimeMetrics {
            db_pool_connections,
            db_pool_idle_connections,
            reclaim_leader_runs_total: self.reclaim_leader_runs_total.load(Ordering::Relaxed),
            reclaim_skipped_runs_total: self.reclaim_skipped_runs_total.load(Ordering::Relaxed),
            reclaimed_items_total: self.reclaimed_items_total.load(Ordering::Relaxed),
            queue_notify_events_total: self.queue_notify_events_total.load(Ordering::Relaxed),
            queue_notify_reconnects_total: self
                .queue_notify_reconnects_total
                .load(Ordering::Relaxed),
            http_requests_total,
            http_request_duration_seconds_sum,
            http_request_duration_seconds_count,
        }
    }
}

/// Handle controlling spawned host background tasks with graceful shutdown.
pub struct BackgroundTasks {
    shutdown_tx: watch::Sender<bool>,
    handles: Vec<JoinHandle<()>>,
}

impl BackgroundTasks {
    pub fn empty() -> Self {
        let (shutdown_tx, _) = watch::channel(false);
        Self {
            shutdown_tx,
            handles: Vec::new(),
        }
    }

    pub fn new(shutdown_tx: watch::Sender<bool>, handles: Vec<JoinHandle<()>>) -> Self {
        Self {
            shutdown_tx,
            handles,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.handles.is_empty()
    }

    /// Signals every background task to stop and awaits clean completion.
    pub async fn shutdown(self) {
        let _ = self.shutdown_tx.send(true);
        for handle in self.handles {
            let _ = handle.await;
        }
    }
}

/// Spawns the single-active background lease & queue reclaimer coroutine.
///
/// Multiple `pm-host` replicas may run this loop concurrently; PostgreSQL's
/// non-blocking `pg_try_advisory_xact_lock(hashtext(current_schema()))` inside
/// [`LeaseReclaimer::reclaim_if_leader`] ensures only one leader mutates expired
/// leases per sweep.
pub fn spawn_reclaimer_loop<R>(
    repo: R,
    interval: Duration,
    telemetry: Arc<HostTelemetry>,
    mut shutdown_rx: watch::Receiver<bool>,
) -> JoinHandle<()>
where
    R: LeaseReclaimer + Send + Sync + 'static,
{
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(interval);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);

        loop {
            if *shutdown_rx.borrow() {
                break;
            }
            // Queue events (including our own "reclaimed") only wake claimers.
            // The configured sweep cadence is independent of queue traffic.
            tokio::select! {
                _ = shutdown_rx.changed() => break,
                _ = ticker.tick() => {}
            }
            if *shutdown_rx.borrow() {
                break;
            }
            let sweep_started = Instant::now();
            match repo.reclaim_if_leader(now_seconds()).await {
                Ok(report) => {
                    let elapsed_ms = sweep_started.elapsed().as_secs_f64() * 1000.0;
                    telemetry.record_reclaim(&report);
                    if report.total_reclaimed() > 0 {
                        tracing::info!(
                            expired_nodes = report.expired_nodes,
                            retried_verification_jobs = report.retried_verification_jobs,
                            expired_verification_jobs = report.expired_verification_jobs,
                            expired_certificate_jobs = report.expired_certificate_jobs,
                            retried_build_jobs = report.retried_build_jobs,
                            failed_build_jobs = report.failed_build_jobs,
                            "reclaimed expired leases"
                        );
                    }
                    if tracing::enabled!(target: CHECKPOINT_TARGET, tracing::Level::INFO) {
                        let ev = CheckpointEvent::new("background", "pg_sre", "reclaim.sweep.done")
                            .outcome(CheckpointOutcome::Ok)
                            .elapsed_ms(elapsed_ms)
                            .anomaly_if(
                                report.expired_verification_jobs > 0,
                                "vjob_expired_null_result",
                            )
                            .detail_kv("trigger", serde_json::json!("timer"))
                            .detail_kv("acquired_lock", serde_json::json!(report.acquired_lock))
                            .detail_kv("expired_nodes", serde_json::json!(report.expired_nodes))
                            .detail_kv(
                                "retried_verification_jobs",
                                serde_json::json!(report.retried_verification_jobs),
                            )
                            .detail_kv(
                                "expired_verification_jobs",
                                serde_json::json!(report.expired_verification_jobs),
                            )
                            .detail_kv(
                                "expired_certificate_jobs",
                                serde_json::json!(report.expired_certificate_jobs),
                            )
                            .detail_kv(
                                "retried_build_jobs",
                                serde_json::json!(report.retried_build_jobs),
                            )
                            .detail_kv(
                                "failed_build_jobs",
                                serde_json::json!(report.failed_build_jobs),
                            );
                        tracing::info!(target: CHECKPOINT_TARGET, checkpoint_json = %ev.to_json_line());
                    }
                }
                Err(error) => {
                    let elapsed_ms = sweep_started.elapsed().as_secs_f64() * 1000.0;
                    tracing::warn!(error = %error, "background lease reclaim sweep failed");
                    if tracing::enabled!(target: CHECKPOINT_TARGET, tracing::Level::INFO) {
                        let ev = CheckpointEvent::new("background", "pg_sre", "reclaim.sweep.done")
                            .outcome(CheckpointOutcome::Error)
                            .elapsed_ms(elapsed_ms)
                            .error_code(Some(error.to_string()))
                            .detail_kv("trigger", serde_json::json!("timer"));
                        tracing::info!(target: CHECKPOINT_TARGET, checkpoint_json = %ev.to_json_line());
                    }
                }
            }
        }
        tracing::info!("background lease reclaimer stopped");
    })
}

/// Spawns the opt-in background result-patrol loop (#642).
///
/// Every tick runs one patrol pass ([`run_result_patrol`]): the scan is
/// re-run against the current snapshot and candidates are upserted with
/// dedupe, so repeated passes never duplicate rows and status upgrades are
/// recorded in the candidate history. `MissedTickBehavior::Skip` keeps a
/// slow pass from queueing up back-to-back runs.
///
/// Every `pm-host` replica with `PROOFMESH_RUST_PATROL_INTERVAL_SECS` set
/// runs its own loop. Candidate rows stay deduplicated across replicas, but
/// `seen_count` grows once per replica per tick, so production should enable
/// the loop on exactly one Host per schema.
pub fn spawn_patrol_loop<R>(
    repo: R,
    interval: Duration,
    mut shutdown_rx: watch::Receiver<bool>,
) -> JoinHandle<()>
where
    R: PatrolRepository + Send + Sync + 'static,
{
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
            let started = Instant::now();
            match run_result_patrol(&repo, now_seconds()).await {
                Ok(report) => {
                    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
                    if report.new_candidates.is_empty() && report.status_upgrades.is_empty() {
                        tracing::debug!(
                            total = report.total,
                            reappeared = report.reappeared,
                            "result patrol pass found nothing new"
                        );
                    } else {
                        tracing::info!(
                            total = report.total,
                            new_candidates = report.new_candidates.len(),
                            reappeared = report.reappeared,
                            status_upgrades = report.status_upgrades.len(),
                            "result patrol pass completed"
                        );
                    }
                    if tracing::enabled!(target: CHECKPOINT_TARGET, tracing::Level::INFO) {
                        let ev = CheckpointEvent::new("background", "patrol", "patrol.run.done")
                            .outcome(CheckpointOutcome::Ok)
                            .elapsed_ms(elapsed_ms)
                            .detail_kv("total", serde_json::json!(report.total))
                            .detail_kv(
                                "new_candidates",
                                serde_json::json!(report.new_candidates.len()),
                            )
                            .detail_kv("reappeared", serde_json::json!(report.reappeared))
                            .detail_kv(
                                "status_upgrades",
                                serde_json::json!(report.status_upgrades.len()),
                            );
                        tracing::info!(target: CHECKPOINT_TARGET, checkpoint_json = %ev.to_json_line());
                    }
                }
                Err(error) => {
                    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
                    tracing::warn!(error = %error, "background result patrol pass failed");
                    if tracing::enabled!(target: CHECKPOINT_TARGET, tracing::Level::INFO) {
                        let ev = CheckpointEvent::new("background", "patrol", "patrol.run.done")
                            .outcome(CheckpointOutcome::Error)
                            .elapsed_ms(elapsed_ms)
                            .error_code(Some(error.to_string()));
                        tracing::info!(target: CHECKPOINT_TARGET, checkpoint_json = %ev.to_json_line());
                    }
                }
            }
        }
        tracing::info!("background result patrol stopped");
    })
}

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
#[cfg(unix)]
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
#[cfg(unix)]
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

/// #726 slice 2: periodic reflux congestion pass. Opt-in through the
/// `reflux_congestion_enabled` runtime_settings switch (default off); each
/// pass evaluates the snapshot-owned stall clock and persists the takeover
/// list. Platform-neutral: it only reads the database and never dispatches.
pub fn spawn_reflux_congestion_loop(
    pool: PgPoolHandle,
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
            if !pm_data::reflux_congestion::reflux_congestion_enabled(&pool)
                .await
                .unwrap_or(false)
            {
                continue;
            }
            let threshold = pm_data::reflux_congestion::threshold_seconds(&pool)
                .await
                .unwrap_or(pm_data::reflux_congestion::DEFAULT_THRESHOLD_SECONDS);
            match pm_data::reflux_congestion::run_reflux_congestion_pass(
                &pool,
                now_seconds(),
                threshold,
            )
            .await
            {
                Ok(snapshot) => {
                    tracing::info!(
                        congested = snapshot.records.len(),
                        "reflux congestion pass completed"
                    );
                    if !snapshot.records.is_empty()
                        && tracing::enabled!(target: CHECKPOINT_TARGET, tracing::Level::INFO)
                    {
                        let ev = CheckpointEvent::new(
                            "background",
                            "goldbach_sync",
                            "reflux.congestion",
                        )
                        .outcome(CheckpointOutcome::Error)
                        .detail_kv("congested", serde_json::json!(snapshot.records.len()))
                        .detail_kv(
                            "tasks",
                            serde_json::json!(snapshot
                                .records
                                .iter()
                                .map(|r| serde_json::json!({
                                    "task_id": r.task_id,
                                    "stage": r.stage,
                                    "stalled_seconds": r.stalled_seconds,
                                    "recommended_action": r.recommended_action,
                                }))
                                .collect::<Vec<_>>()),
                        );
                        tracing::info!(
                            target: CHECKPOINT_TARGET,
                            checkpoint_json = %ev.to_json_line()
                        );
                    }
                }
                Err(error) => {
                    tracing::warn!(error = %error, "reflux congestion pass failed");
                }
            }
        }
        tracing::info!("background reflux congestion loop stopped");
    })
}

/// #726 slice 3: periodic task-breaker pass. Opt-in through the
/// `task_breaker_enabled` runtime_settings switch (default off); each pass
/// aggregates per-task failure counts and the lease backlog, alerts tripped
/// poison tasks through the checkpoint channel, and — only when
/// `task_breaker_auto_pause` is on — applies the catalogue pause tag to
/// Goldbach gap tasks (idempotent; resuming stays manual). Platform-neutral:
/// it only reads the database plus that one idempotent tag write.
pub fn spawn_task_breaker_loop(
    pool: PgPoolHandle,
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
            if !pm_data::task_breaker::task_breaker_enabled(&pool)
                .await
                .unwrap_or(false)
            {
                continue;
            }
            let false_threshold = pm_data::task_breaker::false_threshold(&pool)
                .await
                .unwrap_or(pm_data::task_breaker::DEFAULT_FALSE_THRESHOLD);
            let lease_threshold = pm_data::task_breaker::lease_threshold(&pool)
                .await
                .unwrap_or(pm_data::task_breaker::DEFAULT_LEASE_THRESHOLD);
            let auto_pause = pm_data::task_breaker::auto_pause_enabled(&pool)
                .await
                .unwrap_or(false);
            match pm_data::task_breaker::run_task_breaker_pass(
                &pool,
                now_seconds(),
                false_threshold,
                lease_threshold,
                auto_pause,
            )
            .await
            {
                Ok(outcome) => {
                    tracing::info!(
                        tripped = outcome.snapshot.records.len(),
                        alerts = outcome.alerts.len(),
                        paused_now = outcome.paused_now.len(),
                        "task breaker pass completed"
                    );
                    if !outcome.alerts.is_empty()
                        && tracing::enabled!(target: CHECKPOINT_TARGET, tracing::Level::INFO)
                    {
                        let ev = CheckpointEvent::new("background", "task_breaker", "task.breaker")
                            .outcome(CheckpointOutcome::Error)
                            .detail_kv("tripped", serde_json::json!(outcome.snapshot.records.len()))
                            .detail_kv(
                                "tasks",
                                serde_json::json!(outcome
                                    .snapshot
                                    .records
                                    .iter()
                                    .map(|r| serde_json::json!({
                                        "task_id": r.task_id,
                                        "false_count": r.false_count,
                                        "stuck_count": r.stuck_count,
                                        "active_leases": r.active_leases,
                                        "lease_backlog": r.lease_backlog,
                                        "recommended_action": r.recommended_action,
                                    }))
                                    .collect::<Vec<_>>()),
                            );
                        tracing::info!(
                            target: CHECKPOINT_TARGET,
                            checkpoint_json = %ev.to_json_line()
                        );
                    }
                }
                Err(error) => {
                    tracing::warn!(error = %error, "task breaker pass failed");
                }
            }
        }
        tracing::info!("background task breaker loop stopped");
    })
}

/// Spawns the PostgreSQL `LISTEN/NOTIFY` queue wakeup listener with bounded
/// reconnect backoff and clean shutdown.
pub fn spawn_queue_notifier_loop(
    pool: PgPoolHandle,
    channel: String,
    fallback_poll: Duration,
    wakeup_tx: broadcast::Sender<()>,
    telemetry: Arc<HostTelemetry>,
    shutdown_rx: watch::Receiver<bool>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        run_queue_notifier(
            &channel,
            || PgQueueNotifier::connect(&pool, channel.clone(), fallback_poll),
            wakeup_tx,
            telemetry,
            shutdown_rx,
        )
        .await;
    })
}

trait QueueListener: Send {
    fn receive(
        &mut self,
    ) -> impl std::future::Future<Output = Result<Option<QueueEvent>, DataError>> + Send;
}

impl QueueListener for PgQueueNotifier {
    async fn receive(&mut self) -> Result<Option<QueueEvent>, DataError> {
        self.wait_for_event().await
    }
}

async fn run_queue_notifier<
    L: QueueListener,
    F: std::future::Future<Output = Result<L, DataError>>,
>(
    channel: &str,
    mut connect: impl FnMut() -> F,
    wakeup_tx: broadcast::Sender<()>,
    telemetry: Arc<HostTelemetry>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let mut backoff = NOTIFY_RECONNECT_MIN;
    'listen: while !*shutdown_rx.borrow() {
        let connected = tokio::select! {
            _ = shutdown_rx.changed() => break,
            res = connect() => res,
        };
        match connected {
            Err(error) => tracing::warn!(
                channel, error = %error, retry_ms = backoff.as_millis() as u64,
                "queue LISTEN/NOTIFY connect failed; retrying"
            ),
            Ok(mut notifier) => {
                tracing::info!(channel, "queue LISTEN/NOTIFY connected");
                loop {
                    let wait_started = Instant::now();
                    let next = tokio::select! {
                        _ = shutdown_rx.changed() => break 'listen,
                        res = notifier.receive() => res,
                    };
                    let wait_ms = wait_started.elapsed().as_secs_f64() * 1000.0;
                    match next {
                        Ok(Some(event)) => {
                            telemetry.record_notify_event();
                            tracing::debug!(
                                channel = %event.channel, payload = %event.payload,
                                "queue notification received"
                            );
                            if tracing::enabled!(target: CHECKPOINT_TARGET, tracing::Level::INFO) {
                                let prefix = event.payload.split(':').next().unwrap_or("");
                                let ev = CheckpointEvent::new(
                                    "background",
                                    "pg_sre",
                                    "notify.loop.event",
                                )
                                .outcome(CheckpointOutcome::Ok)
                                .elapsed_ms(wait_ms)
                                .detail_kv("kind", serde_json::json!("event"))
                                .detail_kv("channel", serde_json::json!(event.channel))
                                .detail_kv("payload_prefix", serde_json::json!(prefix));
                                tracing::info!(target: CHECKPOINT_TARGET, checkpoint_json = %ev.to_json_line());
                            }
                        }
                        Ok(None) => {} // healthy, quiet fallback poll
                        Err(error) => {
                            tracing::warn!(
                                channel, error = %error, retry_ms = backoff.as_millis() as u64,
                                "queue LISTEN/NOTIFY stream interrupted; reconnecting"
                            );
                            if tracing::enabled!(target: CHECKPOINT_TARGET, tracing::Level::INFO) {
                                let ev = CheckpointEvent::new(
                                    "background",
                                    "pg_sre",
                                    "notify.loop.event",
                                )
                                .outcome(CheckpointOutcome::Error)
                                .elapsed_ms(wait_ms)
                                .error_code(Some(error.to_string()))
                                .anomaly("notify_reconnect_loop")
                                .detail_kv("kind", serde_json::json!("err"))
                                .detail_kv("channel", serde_json::json!(channel));
                                tracing::info!(target: CHECKPOINT_TARGET, checkpoint_json = %ev.to_json_line());
                            }
                            break;
                        }
                    }
                    // Connecting alone does not prove the stream is healthy.
                    backoff = NOTIFY_RECONNECT_MIN;
                    let _ = wakeup_tx.send(());
                }
            }
        }

        // The disconnected session has been dropped. Connection failures and
        // broken streams share one interruptible, bounded retry sequence.
        telemetry.record_notify_reconnect();
        tokio::select! {
            _ = shutdown_rx.changed() => break,
            _ = tokio::time::sleep(backoff) => {}
        }
        backoff = (backoff * 2).min(NOTIFY_RECONNECT_MAX);
    }
    tracing::info!("queue LISTEN/NOTIFY listener stopped");
}

/// #726 slice 4: full-snapshot auto import loop.
///
/// Reads the operator-provided read-only main-site `gaps.json` snapshot on
/// each tick, refreshes the discovery health snapshot (the listing carries no
/// `proved` flag: every gap there is open), and — only when the
/// `goldbach_auto_import_enabled` runtime switch is on — stages tasks matching
/// the configured program/track/priority selectors. Platform-neutral: plain
/// file read + database, no trusted CLI.
pub fn spawn_goldbach_auto_import_loop(
    pool: PgPoolHandle,
    gaps_file: std::path::PathBuf,
    revision: Option<String>,
    policy: pm_data::goldbach_sync::autofill::ImportPolicy,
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
            goldbach_auto_import_once(&pool, &gaps_file, revision.as_deref(), &policy, now).await;
        }
        tracing::info!("background goldbach auto import stopped");
    })
}

/// Size cap for the read-only gaps snapshot (the published file is ~3.3 MiB).
const MAX_GAPS_FILE_BYTES: u64 = 32 * 1024 * 1024;

async fn save_auto_import_state(pool: &PgPoolHandle, state: &serde_json::Value) {
    pm_data::goldbach_sync::autofill::save_auto_import_state(pool, state).await;
}

/// One auto-import tick. Exposed so tests can drive the body directly.
pub async fn goldbach_auto_import_once(
    pool: &PgPoolHandle,
    gaps_file: &std::path::Path,
    revision: Option<&str>,
    policy: &pm_data::goldbach_sync::autofill::ImportPolicy,
    now: f64,
) {
    use pm_data::goldbach_sync::autofill::{
        goldbach_auto_import_enabled, run_goldbach_auto_import,
    };
    // File I/O and JSON parsing run on the blocking pool: the snapshot can be
    // up to 32 MiB and must not stall a Tokio worker thread.
    let path_for_read = gaps_file.to_path_buf();
    let read = tokio::task::spawn_blocking(move || -> Result<serde_json::Value, String> {
        let meta = std::fs::metadata(&path_for_read).map_err(|e| e.to_string())?;
        if !meta.is_file() || meta.len() > MAX_GAPS_FILE_BYTES {
            return Err("gaps snapshot is not a bounded regular file".into());
        }
        let bytes = std::fs::read(&path_for_read).map_err(|e| e.to_string())?;
        serde_json::from_slice(&bytes).map_err(|e| e.to_string())
    })
    .await
    .map_err(|error| format!("gaps snapshot read task failed: {error}"))
    .and_then(|result| result);
    let doc = match read {
        Ok(doc) => doc,
        Err(error) => {
            tracing::warn!(error = %error, "goldbach gaps snapshot read failed");
            save_auto_import_state(
                pool,
                &serde_json::json!({"last_run_at": now, "last_error": error, "created_count": 0}),
            )
            .await;
            return;
        }
    };
    // Validate the snapshot before touching the discovery health table: a
    // truncated/corrupt document ({}) must record an error instead of
    // overwriting `goldbach_sync_health` with open_gaps = 0.
    let Some(raw_rows) = doc["gaps"].as_array() else {
        let error = "gaps snapshot has no `gaps` array";
        tracing::warn!(error, "goldbach gaps snapshot invalid");
        save_auto_import_state(
            pool,
            &serde_json::json!({"last_run_at": now, "last_error": error, "created_count": 0}),
        )
        .await;
        return;
    };
    // Refresh the discovery health snapshot from the same document, keeping
    // each row's own `proved` flag.
    let rows: Vec<serde_json::Value> = raw_rows
        .iter()
        .map(|row| {
            serde_json::json!({
                "id": row["id"],
                "proved": row["proved"].as_bool().unwrap_or(false),
            })
        })
        .collect();
    let synth = serde_json::json!({"catalogue_revision": revision, "gaps": rows});
    if let Err(error) =
        pm_data::goldbach_sync::scan::run_goldbach_sync_scan(pool, &synth, now, &[]).await
    {
        tracing::warn!(error = %error, "goldbach gaps snapshot health refresh failed");
    }
    let enabled = goldbach_auto_import_enabled(pool).await.unwrap_or(false);
    if !enabled {
        save_auto_import_state(
            pool,
            &serde_json::json!({"last_run_at": now, "enabled": false, "created_count": 0, "last_error": null}),
        )
        .await;
        return;
    }
    match run_goldbach_auto_import(pool, &doc, now, policy).await {
        Ok(report) => {
            tracing::info!(
                created = report.created.len(),
                eligible = report.eligible,
                capped = report.capped,
                "goldbach auto import pass completed"
            );
            save_auto_import_state(
                pool,
                &serde_json::json!({
                    "last_run_at": now, "enabled": true, "last_error": null,
                    "created_count": report.created.len(), "created": report.created,
                    "eligible": report.eligible, "skipped_existing": report.skipped_existing,
                    "skipped_invalid": report.skipped_invalid, "capped": report.capped,
                }),
            )
            .await;
        }
        Err(error) => {
            tracing::warn!(error = %error, "goldbach auto import pass failed");
            save_auto_import_state(
                pool,
                &serde_json::json!({"last_run_at": now, "enabled": true, "created_count": 0, "last_error": error.to_string()}),
            )
            .await;
        }
    }
}

#[cfg(unix)]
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
#[cfg(unix)]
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

#[cfg(test)]
mod tests {
    use super::*;
    use pm_data::{PgPoolConfig, PgPoolHandle, PgRepositories};
    use pm_domain::patrol::PatrolReviewState;

    use std::collections::VecDeque;

    impl QueueListener for VecDeque<Option<QueueEvent>> {
        async fn receive(&mut self) -> Result<Option<QueueEvent>, DataError> {
            self.pop_front()
                .ok_or_else(|| DataError::Unavailable("disconnected".into()))
        }
    }

    #[tokio::test(start_paused = true)]
    async fn disconnect_backoff_survives_relisten_and_resets_only_after_a_healthy_poll() {
        use tokio::sync::mpsc;
        use tokio::time::Instant;

        let telemetry = Arc::new(HostTelemetry::new(Arc::new(RouterTelemetry::new()), None));
        let counters = telemetry.clone();
        let (attempts, mut observed) = mpsc::unbounded_channel();
        let (wakes, mut wake_rx) = broadcast::channel(8);
        let (shutdown, stop) = watch::channel(false);
        let start = Instant::now();
        let handle = tokio::spawn(async move {
            let mut next_attempt = 0;
            run_queue_notifier(
                "queue",
                || {
                    let attempt = next_attempt;
                    next_attempt += 1;
                    attempts.send(Instant::now()).unwrap();
                    std::future::ready(match attempt {
                        0 => Err(DataError::Unavailable("connection refused".into())),
                        7 => Ok(VecDeque::from([Some(QueueEvent {
                            channel: "queue".into(),
                            payload: "reclaimed".into(),
                        })])),
                        9 => Ok(VecDeque::from([None])),
                        _ => Ok(VecDeque::new()),
                    })
                },
                wakes,
                counters,
                stop,
            )
            .await;
        });

        let mut previous = start;
        for (attempt, delay) in [0, 250, 500, 1000, 2000, 4000, 5000, 5000, 250, 500, 250]
            .into_iter()
            .enumerate()
        {
            let at = observed.recv().await.unwrap();
            assert_eq!(
                at - previous,
                Duration::from_millis(delay),
                "attempt {attempt}"
            );
            previous = at;
            if matches!(attempt, 7 | 9) {
                wake_rx
                    .try_recv()
                    .expect("one event or quiet fallback wake");
            }
            assert!(matches!(
                wake_rx.try_recv(),
                Err(broadcast::error::TryRecvError::Empty)
            ));
        }
        let snapshot = telemetry.snapshot();
        assert_eq!(snapshot.queue_notify_events_total, 1);
        assert_eq!(snapshot.queue_notify_reconnects_total, 11);
        shutdown.send(true).unwrap();
        handle.await.unwrap();
        assert_eq!(Instant::now(), previous, "shutdown must interrupt backoff");
    }

    #[tokio::test(start_paused = true)]
    async fn expired_lease_waits_for_the_configured_sweep_and_is_reclaimed_once() {
        use pm_data::{mock::MockNodeLease, MockQueueRepo};

        let repo = MockQueueRepo::new();
        let telemetry = Arc::new(HostTelemetry::new(Arc::new(RouterTelemetry::new()), None));
        let (shutdown, stop) = watch::channel(false);
        let handle = spawn_reclaimer_loop(
            repo.clone(),
            Duration::from_secs(30),
            telemetry.clone(),
            stop,
        );
        // Let the immediate startup sweep finish before the lease expires.
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(telemetry.snapshot().reclaim_leader_runs_total, 1);
        repo.seed(|state| {
            for (id, expires) in [("expired", 1.), ("active", now_seconds() + 3600.)] {
                state.nodes.push(MockNodeLease {
                    node_id: id.into(),
                    status: "LEASED".into(),
                    lease_expires_at: Some(expires),
                });
            }
        });
        tokio::time::sleep(Duration::from_secs(28)).await;
        assert_eq!(telemetry.snapshot().reclaim_leader_runs_total, 1);
        assert!(repo.emitted_events().is_empty());
        tokio::time::sleep(Duration::from_secs(2)).await;
        repo.seed(|state| {
            assert_eq!(state.nodes[0].status, "OPEN");
            assert_eq!(state.nodes[0].lease_expires_at, None);
            assert_eq!(state.nodes[1].status, "LEASED");
        });
        assert_eq!(repo.emitted_events(), ["reclaimed"]);
        assert_eq!(telemetry.snapshot().reclaim_leader_runs_total, 2);
        tokio::time::sleep(Duration::from_secs(30)).await;
        let snapshot = telemetry.snapshot();
        assert_eq!(snapshot.reclaim_leader_runs_total, 3);
        assert_eq!(snapshot.reclaimed_items_total, 1);
        assert_eq!(repo.emitted_events(), ["reclaimed"]);
        shutdown.send(true).unwrap();
        handle.await.unwrap();
    }

    async fn insert_merged_task(pool: &PgPoolHandle, id: &str) {
        sqlx::query(
            "INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,status) \
             VALUES ($1,'M',$2,'[]','lean','MERGED')",
        )
        .bind(id)
        .bind(format!("stmt-{id}"))
        .execute(pool.pool())
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn patrol_loop_persists_candidates_and_stops_on_shutdown() {
        let Ok(dsn) = std::env::var("PROOFMESH_DATABASE_URL") else {
            assert_ne!(
                std::env::var("PROOFMESH_REQUIRE_PG_TEST").as_deref(),
                Ok("1"),
                "PROOFMESH_REQUIRE_PG_TEST=1 requires PROOFMESH_DATABASE_URL"
            );
            return;
        };
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let schema = format!(
            "pm_bg_patrol_{}_{}",
            std::process::id(),
            nanos % 1_000_000_000
        );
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
        let repo = PgRepositories::new(pool.clone());
        insert_merged_task(&pool, "L-loop").await;

        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let handle = spawn_patrol_loop(repo.clone(), Duration::from_millis(20), shutdown_rx);

        let mut candidate = None;
        for _ in 0..1000 {
            candidate = repo
                .list_patrol_candidates()
                .await
                .unwrap()
                .into_iter()
                .find(|c| c.task_id == "L-loop" && c.node_id.is_empty());
            if candidate.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let candidate = candidate.expect("candidate persisted");
        assert_eq!(candidate.status_class, "merged");
        assert_eq!(candidate.review_state, PatrolReviewState::Pending);

        shutdown_tx.send(true).unwrap();
        handle.await.unwrap();

        // Material appearing after shutdown must not be picked up.
        insert_merged_task(&pool, "L-after").await;
        for _ in 0..20 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let rows = repo.list_patrol_candidates().await.unwrap();
        assert_eq!(rows.len(), 1, "loop kept running after shutdown");
        assert!(rows.iter().all(|c| c.task_id != "L-after"));

        pool.close().await;
        sqlx::query(&format!("DROP SCHEMA IF EXISTS {schema} CASCADE"))
            .execute(admin.pool())
            .await
            .unwrap();
        admin.close().await;
    }
}
