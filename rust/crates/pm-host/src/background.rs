//! Background single-active lease reclaimer, PostgreSQL `LISTEN/NOTIFY` queue
//! listener, and lock-free host runtime telemetry for `/metrics`.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use pm_data::{LeaseReclaimer, PgPoolHandle, PgQueueNotifier};
use pm_domain::{HostRuntimeMetrics, ReclaimReport};
use pm_router::{now_seconds, RouterTelemetry};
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
    mut wakeup_rx: Option<broadcast::Receiver<()>>,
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
            let should_run = tokio::select! {
                _ = shutdown_rx.changed() => false,
                _ = ticker.tick() => true,
                _ = wait_optional_wakeup(&mut wakeup_rx) => true,
            };
            if !should_run || *shutdown_rx.borrow() {
                break;
            }
            match repo.reclaim_if_leader(now_seconds()).await {
                Ok(report) => {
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
                }
                Err(error) => {
                    tracing::warn!(error = %error, "background lease reclaim sweep failed");
                }
            }
        }
        tracing::info!("background lease reclaimer stopped");
    })
}

async fn wait_optional_wakeup(rx: &mut Option<broadcast::Receiver<()>>) {
    match rx.as_mut() {
        Some(receiver) => loop {
            match receiver.recv().await {
                Ok(()) | Err(broadcast::error::RecvError::Lagged(_)) => return,
                Err(broadcast::error::RecvError::Closed) => {
                    std::future::pending::<()>().await;
                }
            }
        },
        None => std::future::pending::<()>().await,
    }
}

/// Spawns the PostgreSQL `LISTEN/NOTIFY` queue wakeup listener with bounded
/// reconnect backoff and clean shutdown.
pub fn spawn_queue_notifier_loop(
    pool: PgPoolHandle,
    channel: String,
    fallback_poll: Duration,
    wakeup_tx: broadcast::Sender<()>,
    telemetry: Arc<HostTelemetry>,
    mut shutdown_rx: watch::Receiver<bool>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut backoff = NOTIFY_RECONNECT_MIN;

        loop {
            if *shutdown_rx.borrow() {
                break;
            }
            let connected = tokio::select! {
                _ = shutdown_rx.changed() => break,
                res = PgQueueNotifier::connect(&pool, channel.clone(), fallback_poll) => res,
            };
            let mut notifier = match connected {
                Ok(notifier) => {
                    backoff = NOTIFY_RECONNECT_MIN;
                    tracing::info!(channel = %notifier.channel(), "queue LISTEN/NOTIFY connected");
                    notifier
                }
                Err(error) => {
                    telemetry.record_notify_reconnect();
                    tracing::warn!(
                        channel = %channel,
                        error = %error,
                        retry_ms = backoff.as_millis() as u64,
                        "queue LISTEN/NOTIFY connect failed; retrying"
                    );
                    tokio::select! {
                        _ = shutdown_rx.changed() => break,
                        _ = tokio::time::sleep(backoff) => {}
                    }
                    backoff = (backoff * 2).min(NOTIFY_RECONNECT_MAX);
                    continue;
                }
            };

            loop {
                if *shutdown_rx.borrow() {
                    tracing::info!("queue LISTEN/NOTIFY listener stopped");
                    return;
                }
                let next = tokio::select! {
                    _ = shutdown_rx.changed() => {
                        tracing::info!("queue LISTEN/NOTIFY listener stopped");
                        return;
                    }
                    res = notifier.wait_for_event() => res,
                };
                match next {
                    Ok(Some(event)) => {
                        telemetry.record_notify_event();
                        tracing::debug!(
                            channel = %event.channel,
                            payload = %event.payload,
                            "queue notification received"
                        );
                        let _ = wakeup_tx.send(());
                    }
                    Ok(None) => {
                        let _ = wakeup_tx.send(());
                    }
                    Err(error) => {
                        telemetry.record_notify_reconnect();
                        tracing::warn!(
                            channel = %channel,
                            error = %error,
                            "queue LISTEN/NOTIFY stream interrupted; reconnecting"
                        );
                        break;
                    }
                }
            }
        }
        tracing::info!("queue LISTEN/NOTIFY listener stopped");
    })
}
