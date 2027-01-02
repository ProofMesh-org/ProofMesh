//! Background single-active lease reclaimer and lock-free host runtime telemetry for `/metrics`.

#[cfg(test)]
mod tests;
mod writers;
pub(crate) use writers::BackgroundWriters;

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use pm_data::{ExternalVerifierRepository, LeaseReclaimer, PgPoolHandle};
use pm_domain::checkpoint::{CheckpointEvent, CheckpointOutcome, CHECKPOINT_TARGET};
use pm_domain::{HostRuntimeMetrics, ReclaimReport};
use pm_router::{now_seconds, RouterTelemetry};
use pm_service::verifier::ExternalVerifierBridge;
use tokio::sync::{watch, Notify};
use tokio::task::JoinHandle;
use tokio::time::MissedTickBehavior;

/// Live in-process runtime metrics exposed on `GET /metrics`.
pub struct HostTelemetry {
    router: Arc<RouterTelemetry>,
    pub(crate) lean_imports: Arc<pm_service::metrics::LeanImportMetrics>,
    pub(crate) points_outbox: Option<Arc<pm_service::points::PointsOutboxMetrics>>,
    pool: Option<PgPoolHandle>,
    reclaim_leader_runs_total: AtomicU64,
    reclaim_skipped_runs_total: AtomicU64,
    reclaimed_items_total: AtomicU64,
}

impl HostTelemetry {
    pub fn new(router: Arc<RouterTelemetry>, pool: Option<PgPoolHandle>) -> Self {
        Self {
            router,
            lean_imports: Arc::default(),
            points_outbox: None,
            pool,
            reclaim_leader_runs_total: AtomicU64::new(0),
            reclaim_skipped_runs_total: AtomicU64::new(0),
            reclaimed_items_total: AtomicU64::new(0),
        }
    }

    pub fn with_points_outbox(
        mut self,
        metrics: Arc<pm_service::points::PointsOutboxMetrics>,
    ) -> Self {
        self.points_outbox = Some(metrics);
        self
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

    /// Start draining the writers when Axum stops accepting connections. An
    /// outstanding HTTP body or a slow reader must not pin the standby behind
    /// the old slot. Each writer still owns the lock until its last operation
    /// finishes. Accepted requests may enqueue durable work for the next slot.
    pub fn drain_on(
        &self,
        signal: impl std::future::Future<Output = ()> + Send + 'static,
    ) -> impl std::future::Future<Output = ()> + Send + 'static {
        let stop = self.shutdown_tx.clone();
        async move {
            signal.await;
            let _ = stop.send(true);
        }
    }

    /// Also signal on server errors, then await all writers before exiting.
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
/// non-blocking `pg_try_advisory_xact_lock(hashtext('pm_lease_reclaim'), hashtext(current_schema()))`
/// inside [`LeaseReclaimer::reclaim_if_leader`] ensures a single writer at a time.
/// Leadership can pass to another replica between committed batches of a sweep.
pub fn spawn_reclaimer_loop<R>(
    writers: &BackgroundWriters,
    repo: R,
    interval: Duration,
    telemetry: Arc<HostTelemetry>,
    mut shutdown_rx: watch::Receiver<bool>,
) -> JoinHandle<()>
where
    R: LeaseReclaimer + Send + Sync + 'static,
{
    writers.spawn(shutdown_rx.clone(), async move {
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
                            expired_dispatch_guards = report.expired_dispatch_guards,
                            "reclaimed expired leases"
                        );
                    }
                    if tracing::enabled!(target: CHECKPOINT_TARGET, tracing::Level::INFO) {
                        let ev = CheckpointEvent::new("background", "pg_sre", "reclaim.sweep.done")
                            .outcome(CheckpointOutcome::Ok)
                            .elapsed_ms(elapsed_ms)
                            .detail_kv("trigger", serde_json::json!("timer"))
                            .detail_kv("acquired_lock", serde_json::json!(report.acquired_lock))
                            .detail_kv("expired_nodes", serde_json::json!(report.expired_nodes))
                            .detail_kv(
                                "expired_dispatch_guards",
                                serde_json::json!(report.expired_dispatch_guards),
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

const SAME_HOST_PLAN_SWEEP_INTERVAL: Duration = Duration::from_secs(600);
const SAME_HOST_PLAN_MAX_AGE: Duration = Duration::from_secs(300);

/// Spawns the external `ProofMesh-Verifier` reconciliation loop for pending MCP
/// verification jobs and v4 project deliveries.
pub fn spawn_verifier_reconciler_loop<R>(
    writers: &BackgroundWriters,
    bridge: Arc<ExternalVerifierBridge<R>>,
    interval: Duration,
    wake: Arc<Notify>,
    mut shutdown_rx: watch::Receiver<bool>,
) -> JoinHandle<()>
where
    R: ExternalVerifierRepository + Send + Sync + 'static,
{
    writers.spawn(shutdown_rx.clone(), async move {
        if !*shutdown_rx.borrow() {
            tokio::select! {
                _ = shutdown_rx.changed() => {
                    tracing::info!("background external verifier reconciler stopped");
                    return;
                }
                swept = bridge.sweep_stale_same_host_plans(SAME_HOST_PLAN_MAX_AGE) => {
                    if swept > 0 {
                        tracing::info!(swept, "swept stale same-host verifier plans at startup");
                    }
                }
            }
        }
        let mut last_plan_sweep = Instant::now();
        let mut ticker = tokio::time::interval(interval);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);

        loop {
            if *shutdown_rx.borrow() {
                break;
            }
            tokio::select! {
                _ = shutdown_rx.changed() => break,
                _ = ticker.tick() => {}
                _ = wake.notified() => {}
            }
            if *shutdown_rx.borrow() {
                break;
            }
            let stop_check = || *shutdown_rx.borrow();
            let mcp_settled = bridge
                .reconcile_pending_mcp_jobs_until(now_seconds(), &stop_check)
                .await;
            if *shutdown_rx.borrow() {
                break;
            }
            let v4_progressed = bridge
                .reconcile_delivery_verifications_until(&stop_check)
                .await;
            if mcp_settled > 0 || v4_progressed > 0 {
                tracing::info!(
                    mcp_settled,
                    v4_progressed,
                    "reconciled external verification dispatches"
                );
            }
            if !*shutdown_rx.borrow() && last_plan_sweep.elapsed() >= SAME_HOST_PLAN_SWEEP_INTERVAL
            {
                let swept = bridge
                    .sweep_stale_same_host_plans(SAME_HOST_PLAN_MAX_AGE)
                    .await;
                last_plan_sweep = Instant::now();
                if swept > 0 {
                    tracing::info!(swept, "swept stale same-host verifier plans");
                }
            }
        }
        tracing::info!("background external verifier reconciler stopped");
    })
}
