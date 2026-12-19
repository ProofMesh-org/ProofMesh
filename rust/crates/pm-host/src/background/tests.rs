use super::*;
use pm_data::MockPatrolRepo;
use pm_domain::patrol::{PatrolReviewState, PatrolSnapshotInput, PatrolTaskRow};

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

fn merged_snapshot(id: &str) -> PatrolSnapshotInput {
    PatrolSnapshotInput {
        tasks: vec![PatrolTaskRow {
            task_id: id.into(),
            frozen_statement: format!("stmt-{id}"),
            status: "MERGED".into(),
            merged_source: None,
            merge_version: None,
        }],
        nodes: Vec::new(),
    }
}

#[tokio::test]
async fn patrol_loop_persists_candidates_and_stops_on_shutdown() {
    let repo = MockPatrolRepo::with_snapshot(merged_snapshot("L-loop"));
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let handle = spawn_patrol_loop(repo.clone(), Duration::from_millis(20), shutdown_rx);

    let mut candidate = None;
    for _ in 0..1000 {
        candidate = repo.get("L-loop", "");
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
    repo.set_snapshot(merged_snapshot("L-after"));
    for _ in 0..20 {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(repo.len(), 1, "loop kept running after shutdown");
    assert!(repo.get("L-after", "").is_none());
}
