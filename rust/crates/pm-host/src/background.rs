//! Background single-active lease reclaimer, opt-in result-patrol loop
//! (#642), PostgreSQL `LISTEN/NOTIFY` queue listener, and lock-free host
//! runtime telemetry for `/metrics`.

mod auto_import;
#[cfg(unix)]
mod goldbach;
mod task_health;
#[cfg(test)]
mod tests;

pub use auto_import::*;
#[cfg(unix)]
pub use goldbach::*;
pub use task_health::{spawn_reflux_congestion_loop, spawn_task_breaker_loop};

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use pm_data::{DataError, LeaseReclaimer, PatrolRepository, PgPoolHandle, PgQueueNotifier};
use pm_domain::checkpoint::{CheckpointEvent, CheckpointOutcome, CHECKPOINT_TARGET};
use pm_domain::{HostRuntimeMetrics, QueueEvent, ReclaimReport};
use pm_router::{now_seconds, RouterTelemetry};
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
