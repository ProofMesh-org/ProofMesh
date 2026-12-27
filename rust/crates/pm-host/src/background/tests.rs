use super::*;
use pm_data::DataError;

#[derive(Default)]
struct StubReclaimState {
    leases: Vec<(&'static str, Option<f64>)>,
    events: Vec<&'static str>,
}

#[derive(Clone, Default)]
struct StubReclaimer {
    state: Arc<std::sync::Mutex<StubReclaimState>>,
}

#[async_trait::async_trait]
impl LeaseReclaimer for StubReclaimer {
    async fn reclaim_if_leader(&self, now: f64) -> Result<ReclaimReport, DataError> {
        let mut state = self.state.lock().unwrap();
        let mut expired_nodes = 0;
        for (status, expires_at) in &mut state.leases {
            if *status == "LEASED" && expires_at.is_some_and(|exp| exp <= now) {
                *status = "OPEN";
                *expires_at = None;
                expired_nodes += 1;
            }
        }
        if expired_nodes > 0 {
            state.events.push("reclaimed");
        }
        Ok(ReclaimReport {
            acquired_lock: true,
            expired_nodes,
            expired_dispatch_guards: 0,
        })
    }
}

#[tokio::test(start_paused = true)]
async fn expired_lease_waits_for_the_configured_sweep_and_is_reclaimed_once() {
    let repo = StubReclaimer::default();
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
    {
        let mut state = repo.state.lock().unwrap();
        state.leases.push(("LEASED", Some(1.0)));
        state.leases.push(("LEASED", Some(now_seconds() + 3600.0)));
    }
    tokio::time::sleep(Duration::from_secs(28)).await;
    assert_eq!(telemetry.snapshot().reclaim_leader_runs_total, 1);
    assert!(repo.state.lock().unwrap().events.is_empty());
    tokio::time::sleep(Duration::from_secs(2)).await;
    {
        let state = repo.state.lock().unwrap();
        assert_eq!(state.leases[0], ("OPEN", None));
        assert_eq!(state.leases[1].0, "LEASED");
        assert_eq!(state.events, ["reclaimed"]);
    }
    assert_eq!(telemetry.snapshot().reclaim_leader_runs_total, 2);
    tokio::time::sleep(Duration::from_secs(30)).await;
    let snapshot = telemetry.snapshot();
    assert_eq!(snapshot.reclaim_leader_runs_total, 3);
    assert_eq!(snapshot.reclaimed_items_total, 1);
    assert_eq!(repo.state.lock().unwrap().events, ["reclaimed"]);
    shutdown.send(true).unwrap();
    handle.await.unwrap();
}
