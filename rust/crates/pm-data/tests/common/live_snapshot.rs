use pm_data::{ClusterRepository, PgPoolHandle, PgRepositories};
use pm_domain::ClusterLiveRaw;
use std::time::Duration;

pub async fn consistent_across_write(pool: &PgPoolHandle) {
    let repo = PgRepositories::new(pool.clone());
    let mut writer = pool.begin_read_write().await.unwrap();
    // Capacity reads verifier_host after task summaries and before task details.
    // Hold the reader here while publishing a new task priority and node version.
    sqlx::query("LOCK TABLE verifier_host IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *writer)
        .await
        .unwrap();
    let reader = repo.clone();
    let snapshot = tokio::spawn(async move { reader.live_projection(100., 10., true).await });
    tokio::time::timeout(Duration::from_secs(4), async {
        loop {
            let blocked: bool = sqlx::query_scalar(
                "SELECT EXISTS (
                    SELECT FROM pg_locks
                    WHERE relation = 'verifier_host'::regclass AND mode = 'AccessShareLock'
                      AND NOT granted AND pg_backend_pid() = ANY(pg_blocking_pids(pid))
                )",
            )
            .fetch_one(&mut *writer)
            .await
            .unwrap();
            if blocked {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("live projection did not reach the capacity read");
    sqlx::query("UPDATE tasks SET priority=priority+1 WHERE task_id='t'")
        .execute(&mut *writer)
        .await
        .unwrap();
    sqlx::query("UPDATE nodes SET version=2 WHERE node_id='expired'")
        .execute(&mut *writer)
        .await
        .unwrap();
    writer.commit().await.unwrap();

    let before = snapshot.await.unwrap().unwrap();
    let after = repo.live_projection(100., 10., true).await.unwrap();
    assert_generation(&before, 10, 1, 2);
    assert_generation(&after, 11, 2, 0);

    let mut restore = pool.begin_read_write().await.unwrap();
    sqlx::query("UPDATE tasks SET priority=10 WHERE task_id='t'")
        .execute(&mut *restore)
        .await
        .unwrap();
    sqlx::query("UPDATE nodes SET version=1 WHERE node_id='expired'")
        .execute(&mut *restore)
        .await
        .unwrap();
    restore.commit().await.unwrap();
}

fn assert_generation(snapshot: &ClusterLiveRaw, priority: i32, version: i32, classes: usize) {
    let task = snapshot.tasks.iter().find(|t| t.task_id == "t").unwrap();
    let node = snapshot.task_nodes["t"]
        .iter()
        .find(|n| n.node_id == "expired")
        .unwrap();
    let failures = snapshot
        .task_failures
        .get("t")
        .map(Vec::as_slice)
        .unwrap_or_default();
    assert_eq!(
        (task.priority, node.version, failures.len()),
        (priority, version, classes)
    );
}
