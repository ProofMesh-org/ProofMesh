use super::*;
use pm_data::{PgPoolConfig, PgRepositories};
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
            ..Default::default()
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

async fn insert_merged_task(pool: &PgPoolHandle, id: &str) {
    sqlx::query(
        "INSERT INTO tasks(task_id, module_name, frozen_statement, imports, backend, status) \
         VALUES ($1, $2, $3, '[]', 'lean', 'MERGED')",
    )
    .bind(id)
    .bind(format!("Mod.{id}"))
    .bind(format!("stmt-{id}"))
    .execute(pool.pool())
    .await
    .unwrap();
}

#[tokio::test]
async fn patrol_loop_persists_candidates_and_stops_on_shutdown() {
    let required = std::env::var("PROOFMESH_REQUIRE_PG_TEST").ok().as_deref() == Some("1");
    let dsn = match std::env::var("PROOFMESH_DATABASE_URL") {
        Ok(dsn) if !dsn.trim().is_empty() => dsn,
        _ if required => {
            panic!("PROOFMESH_REQUIRE_PG_TEST=1 requires PROOFMESH_DATABASE_URL to be set")
        }
        _ => return,
    };
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
        .await
        .unwrap();
    let suffix: String = sqlx::query_scalar("SELECT replace(gen_random_uuid()::text, '-', '')")
        .fetch_one(admin.pool())
        .await
        .unwrap();
    let schema = format!("pm_bg_patrol_{suffix}");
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
    for _ in 0..500 {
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
    tokio::time::sleep(Duration::from_millis(200)).await;
    let stored = repo.list_patrol_candidates().await.unwrap();
    assert_eq!(stored.len(), 1, "loop kept running after shutdown");
    assert!(!stored.iter().any(|c| c.task_id == "L-after"));

    pool.close().await;
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
    admin.close().await;
}
