//! Reclaim uses real row locks in an independently migrated test schema.
use super::{queue_cas_fixture, QueueCasFixture};
use pm_data::LeaseReclaimer;
use std::time::Duration;

async fn expired_leases(count: i32) -> Option<QueueCasFixture> {
    let f = queue_cas_fixture("pm_reclaim_batch", 4).await?;
    f.insert_task("t").await;
    sqlx::query(
        "WITH leases AS (
             INSERT INTO nodes(
                 task_id, node_id, status, statement, imports, claimed_by, lease_epoch,
                 lease_expires_at, initial_activity_deadline_at, session_deadline_at,
                 max_verify_attempts, token_budget, verify_attempts_used
             )
             SELECT 't', 'n' || lpad(i::text, 3, '0'), 'LEASED', 'True', '[]', 'Ada:1',
                    2, 1000, CASE WHEN i % 2 = 0 THEN 1000 END, 1200, 5, 1000, 2
             FROM generate_series(1, $1) i
             RETURNING node_id, initial_activity_deadline_at
         )
         INSERT INTO contribution_sessions(
             task_id, node_id, lease_epoch, agent_id, member_key, started_at, last_activity_at
         )
         SELECT 't', node_id, 2, 'Ada:1', 'Ada', 900,
                CASE WHEN initial_activity_deadline_at IS NULL THEN 940 ELSE 899 END
         FROM leases ORDER BY node_id DESC",
    )
    .bind(count)
    .execute(f.pool.pool())
    .await
    .unwrap();
    Some(f)
}

async fn sweep(f: &QueueCasFixture, now: f64) -> u64 {
    let report = tokio::time::timeout(Duration::from_secs(5), f.repo.reclaim_if_leader(now))
        .await
        .expect("reclaim must not wait for a competing row lock or loop on a busy page")
        .unwrap();
    assert!(report.acquired_lock);
    report.expired_nodes
}

#[tokio::test]
async fn reclaimer_skips_locked_head_rechecks_renewal_and_settles_only_current_epoch_once() {
    let Some(f) = expired_leases(4).await else {
        return;
    };
    sqlx::query(
        "INSERT INTO contribution_sessions(
             task_id, node_id, lease_epoch, agent_id, member_key, started_at, last_activity_at,
             outcome, ended_at, active_seconds
         ) VALUES ('t', 'n003', 1, 'Ada:2', 'Ada', 800, 810, 'ACTIVE', NULL, 0),
                  ('t', 'n003', 2, 'Ada:2', 'Ada', 800, 810, 'CHECKPOINT', 850, 10)",
    )
    .execute(f.pool.pool())
    .await
    .unwrap();

    let mut writer = f.pool.begin_read_write().await.unwrap();
    sqlx::query("SELECT node_id FROM nodes WHERE node_id = 'n001' FOR UPDATE")
        .fetch_one(&mut *writer)
        .await
        .unwrap();
    sqlx::query("UPDATE nodes SET lease_expires_at = 1500 WHERE node_id = 'n004'")
        .execute(&mut *writer)
        .await
        .unwrap();
    assert_eq!(sweep(&f, 1000.).await, 2);
    assert_eq!(sweep(&f, 1001.).await, 0);
    writer.commit().await.unwrap();

    assert_eq!(sweep(&f, 1002.).await, 1);
    assert_eq!(sweep(&f, 1003.).await, 0);
    let sessions: Vec<(String, Option<f64>, f64)> = sqlx::query_as(
        "SELECT outcome, ended_at, active_seconds FROM contribution_sessions
         ORDER BY agent_id, node_id, lease_epoch",
    )
    .fetch_all(f.pool.pool())
    .await
    .unwrap();
    assert_eq!(
        sessions,
        [
            ("EXPIRED".into(), Some(1002.), 40.),
            ("EXPIRED_INITIAL_INACTIVITY".into(), Some(1000.), 0.),
            ("EXPIRED".into(), Some(1000.), 40.),
            ("ACTIVE".into(), None, 0.),
            ("ACTIVE".into(), None, 0.),
            ("CHECKPOINT".into(), Some(850.), 10.),
        ]
    );
    let (cleared, renewed): (i64, i64) = sqlx::query_as(
        "SELECT count(*) FILTER (WHERE status = 'OPEN' AND claimed_by IS NULL
                     AND lease_expires_at IS NULL AND initial_activity_deadline_at IS NULL
                     AND session_deadline_at IS NULL AND max_verify_attempts IS NULL
                     AND token_budget IS NULL AND verify_attempts_used = 0),
                count(*) FILTER (WHERE node_id = 'n004' AND status = 'LEASED'
                     AND lease_expires_at = 1500 AND verify_attempts_used = 2)
         FROM nodes",
    )
    .fetch_one(f.pool.pool())
    .await
    .unwrap();
    assert_eq!((cleared, renewed), (3, 1));
    f.cleanup().await;
}

#[tokio::test]
async fn reclaimer_advances_past_a_full_page_of_busy_sessions_without_partial_settlement() {
    let Some(f) = expired_leases(130).await else {
        return;
    };
    // A second ACTIVE session for one epoch must not close on its own.
    sqlx::query(
        "INSERT INTO contribution_sessions(
             task_id, node_id, lease_epoch, agent_id, member_key, started_at, last_activity_at
         ) VALUES ('t', 'n001', 2, 'Ada:2', 'Ada', 900, 960)",
    )
    .execute(f.pool.pool())
    .await
    .unwrap();
    let mut busy = f.pool.begin_read_write().await.unwrap();
    let held = sqlx::query(
        "SELECT session_id FROM contribution_sessions
         WHERE node_id <= 'n128' AND agent_id = 'Ada:1' ORDER BY session_id FOR UPDATE",
    )
    .fetch_all(&mut *busy)
    .await
    .unwrap();
    assert_eq!(held.len(), 128);

    assert_eq!(sweep(&f, 1000.).await, 2);
    let deferred: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM contribution_sessions s JOIN nodes n USING (node_id)
         WHERE n.node_id <= 'n128' AND n.status = 'LEASED' AND s.outcome = 'ACTIVE'",
    )
    .fetch_one(f.pool.pool())
    .await
    .unwrap();
    assert_eq!(deferred, 129);
    busy.rollback().await.unwrap();
    assert_eq!(sweep(&f, 1001.).await, 128);
    assert_eq!(sweep(&f, 1002.).await, 0);
    let settled: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM contribution_sessions WHERE outcome <> 'ACTIVE'
         AND ended_at = CASE WHEN node_id <= 'n128' THEN 1001 ELSE 1000 END",
    )
    .fetch_one(f.pool.pool())
    .await
    .unwrap();
    assert_eq!(settled, 131);
    f.cleanup().await;
}

#[tokio::test]
async fn reclaimer_retries_only_uncommitted_batches_after_a_session_write_error() {
    let Some(f) = expired_leases(130).await else {
        return;
    };
    sqlx::query(
        "ALTER TABLE contribution_sessions ADD CONSTRAINT fail_next_batch
         CHECK (node_id <> 'n130' OR ended_at IS DISTINCT FROM 1000)",
    )
    .execute(f.pool.pool())
    .await
    .unwrap();
    let err = f.repo.reclaim_if_leader(1000.).await.unwrap_err();
    assert!(matches!(err, pm_data::DataError::Query(_)), "{err}");

    // Retry immediately, with no intervening SQL to give a queued rollback time to finish.
    assert_eq!(sweep(&f, 1001.).await, 2);
    let (first, retried): (i64, i64) = sqlx::query_as(
        "SELECT count(*) FILTER (WHERE node_id <= 'n128' AND ended_at = 1000),
                count(*) FILTER (WHERE node_id IN ('n129', 'n130') AND ended_at = 1001)
         FROM contribution_sessions JOIN nodes USING (node_id)
         WHERE nodes.status = 'OPEN' AND outcome <> 'ACTIVE'",
    )
    .fetch_one(f.pool.pool())
    .await
    .unwrap();
    assert_eq!((first, retried), (128, 2));
    f.cleanup().await;
}

async fn blocked_by(conn: &mut sqlx::PgConnection, holder: i32) -> i32 {
    loop {
        if let Some(pid) = sqlx::query_scalar(
            "SELECT pid FROM pg_locks WHERE NOT granted AND $1 = ANY(pg_blocking_pids(pid))",
        )
        .bind(holder)
        .fetch_optional(&mut *conn)
        .await
        .unwrap()
        {
            return pid;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn reclaimer_reports_committed_batch_when_another_leader_takes_over() {
    let Some(f) = expired_leases(130).await else {
        return;
    };
    // Pause the first leader after it has locked the node batch. Queue
    // a contender on the advisory lock before letting the batch commit.
    let mut gate = f.pool.begin_read_write().await.unwrap();
    sqlx::query("LOCK TABLE contribution_sessions IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *gate)
        .await
        .unwrap();
    let holder: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *gate)
        .await
        .unwrap();
    let mut next = f.pool.begin_read_write().await.unwrap();
    let handoff = async {
        let leader = blocked_by(&mut gate, holder).await;
        let available: Vec<String> =
            sqlx::query_scalar("SELECT node_id FROM nodes ORDER BY node_id FOR UPDATE SKIP LOCKED")
                .fetch_all(&mut *gate)
                .await
                .unwrap();
        assert_eq!(available, ["n129", "n130"]);
        let (acquired, ()) = tokio::join!(
            sqlx::query(
                "SELECT pg_advisory_xact_lock(hashtext('pm_lease_reclaim'), hashtext(current_schema()))",
            )
            .execute(&mut *next),
            async {
                blocked_by(&mut gate, leader).await;
                gate.commit().await.unwrap();
            }
        );
        acquired.unwrap();
    };
    let (first, ()) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(f.repo.reclaim_if_leader(1000.), handoff)
    })
    .await
    .expect("leadership must be released at the first batch boundary");
    let report = first.unwrap();
    assert!(report.acquired_lock);
    assert_eq!(report.expired_nodes, 128);
    assert!(!f.repo.reclaim_if_leader(1001.).await.unwrap().acquired_lock);
    next.rollback().await.unwrap();
    assert_eq!(sweep(&f, 1002.).await, 2);
    assert_eq!(sweep(&f, 1003.).await, 0);
    f.cleanup().await;
}
