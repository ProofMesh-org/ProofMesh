//! Database-backed congestion and task-breaker checks.
use pm_domain::checkpoint::{CheckpointEvent, CheckpointOutcome, CHECKPOINT_TARGET};
use pm_router::now_seconds;
use pm_service::{RefluxCongestionService, TaskBreakerService};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::MissedTickBehavior;

/// #726 slice 2: periodic reflux congestion pass. Opt-in through the
/// `reflux_congestion_enabled` runtime_settings switch (default off); each
/// pass evaluates the snapshot-owned stall clock and persists the takeover
/// list. Platform-neutral: it only reads the database and never dispatches.
pub fn spawn_reflux_congestion_loop(
    service: Arc<RefluxCongestionService>,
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
            match service.run_pass_if_enabled(now_seconds()).await {
                Ok(None) => continue,
                Ok(Some(snapshot)) => {
                    tracing::info!(
                        congested = snapshot.records.len(),
                        "reflux congestion pass completed"
                    );
                    if !snapshot.records.is_empty()
                        && tracing::enabled!(target: CHECKPOINT_TARGET, tracing::Level::INFO)
                    {
                        let ev = CheckpointEvent::new(
                            "background",
                            "reflux_congestion",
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
    service: Arc<TaskBreakerService>,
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
            match service.run_pass_if_enabled(now_seconds()).await {
                Ok(None) => continue,
                Ok(Some(outcome)) => {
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
