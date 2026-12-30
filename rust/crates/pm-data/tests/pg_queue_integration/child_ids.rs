//! Cross-task refinement and savepoint retry contracts on PostgreSQL 16.
use super::*;

async fn refinement(
    f: &QueueCasFixture,
    task: &str,
    parent: &str,
    ids: [&str; 2],
) -> CommitDecompositionRequest {
    f.insert_task(task).await;
    f.insert_open_node(task, parent).await;
    let lease = f.claim(parent, "Ada:1", "Ada", 100.).await;
    CommitDecompositionRequest {
        operation: "submit_refinement".into(),
        parent_node_id: parent.into(),
        agent_id: "Ada:1".into(),
        member_key: "Ada".into(),
        lease_epoch: Some(lease.lease_epoch),
        expected_version: Some(lease.version),
        glue_proof: "by trivial".into(),
        children: ids
            .into_iter()
            .zip(["2 + 2 = 4", "1 < 3"])
            .map(|(id, statement)| ChildNodeSpec {
                node_id: id.into(),
                statement: statement.into(),
                difficulty: "normal".into(),
                ..Default::default()
            })
            .collect(),
        now: 110.,
        ..Default::default()
    }
}

#[tokio::test]
async fn opposite_child_orders_serialize_before_parent_locks_and_preserve_sequence() {
    let Some(f) = queue_cas_fixture("pm_child_order", 4).await else {
        return;
    };
    let first = refinement(&f, "a", "parent_a", ["Y", "X"]).await;
    let second = refinement(&f, "b", "parent_b", ["X", "Y"]).await;

    // Pause A on its parent. B must wait on A's child keys before taking
    // its own parent, even though the two tasks share no existing rows.
    let mut gate = f.pool.begin_read_write().await.unwrap();
    let holder = sqlx::query_scalar(
        "SELECT pg_backend_pid() FROM nodes WHERE node_id='parent_a' FOR UPDATE",
    )
    .fetch_one(&mut *gate)
    .await
    .unwrap();
    let race = async {
        tokio::join!(f.repo.commit_decomposition(&first), async {
            let writer = blocked_by(&mut gate, holder).await;
            let (result, ()) = tokio::join!(f.repo.commit_decomposition(&second), async {
                let waiter = blocked_by(&mut gate, writer).await;
                // The winner owns both keys and the loser blocks on the first one.
                let locks: (i64, i64, i64) = sqlx::query_as(
                    "SELECT count(*) FILTER (WHERE pid=$1 AND granted),
                            count(*) FILTER (WHERE pid=$2 AND granted),
                            count(*) FILTER (WHERE pid=$2 AND NOT granted)
                     FROM pg_locks WHERE locktype='advisory' AND pid IN ($1, $2)",
                )
                .bind(writer)
                .bind(waiter)
                .fetch_one(&mut *gate)
                .await
                .unwrap();
                assert_eq!(locks, (2, 0, 1));
                sqlx::query("SELECT 1 FROM nodes WHERE node_id='parent_b' FOR UPDATE NOWAIT")
                    .fetch_one(&mut *gate)
                    .await
                    .unwrap();
                gate.rollback().await.unwrap();
            });
            result
        })
    };
    let (winner, loser) = tokio::time::timeout(Duration::from_secs(10), race)
        .await
        .expect("refinements must serialize on the child IDs");
    let outcome = winner.unwrap();
    assert_eq!(
        outcome
            .children
            .iter()
            .map(|c| c.node_id.as_str())
            .collect::<Vec<_>>(),
        ["Y", "X"]
    );
    assert!(
        matches!(loser, Err(DataError::Conflict(ref msg)) if msg.contains("already exists")),
        "{loser:?}"
    );
    let inserted: Vec<String> = sqlx::query_scalar(
        "SELECT node_id FROM nodes WHERE parent_node_id='parent_a' ORDER BY seq",
    )
    .fetch_all(f.pool.pool())
    .await
    .unwrap();
    assert_eq!(inserted, ["Y", "X"]);
    f.cleanup().await;
}

#[tokio::test]
async fn deadlock_inside_decomposition_savepoint_leaves_job_pending_for_retry() {
    let Some(f) = queue_cas_fixture("pm_child_retry", 4).await else {
        return;
    };
    let req = refinement(&f, "a", "parent_a", ["X", "Y"]).await;
    let job = external_reserve_req(
        "submit_refinement",
        &format!("vj_{:032x}", 1),
        "parent_a",
        "a",
        "Ada:1",
        "Ada",
        1,
        1,
        "sub",
        105.,
    );
    f.repo.reserve_external_job(&job).await.unwrap();

    // Force the victim SQLSTATE after the first INSERT without relying on
    // PostgreSQL's choice of victim or the server's deadlock_timeout.
    sqlx::raw_sql(
        "CREATE FUNCTION fail_second_child() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN RAISE EXCEPTION 'forced deadlock' USING ERRCODE = '40P01'; END $$;
         CREATE TRIGGER fail_child BEFORE INSERT ON nodes
         FOR EACH ROW WHEN (NEW.node_id = 'Y') EXECUTE FUNCTION fail_second_child()",
    )
    .execute(f.pool.pool())
    .await
    .unwrap();
    let settle = || {
        f.repo.commit_decomposition_and_complete_job(
            &req,
            &job.job_id,
            &job.verifier_request_json,
            None,
            req.now,
        )
    };
    assert!(matches!(settle().await, Err(DataError::Unavailable(_))));
    let pending = f.repo.get_external_job(&job.job_id).await.unwrap().unwrap();
    assert!(pending.pending && pending.result_json.is_none());
    let counts: (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM nodes WHERE parent_node_id='parent_a'),
                (SELECT count(*) FROM verifications WHERE node_id='parent_a')",
    )
    .fetch_one(f.pool.pool())
    .await
    .unwrap();
    assert_eq!(counts, (0, 0));

    sqlx::query("DROP TRIGGER fail_child ON nodes")
        .execute(f.pool.pool())
        .await
        .unwrap();
    let done = settle().await.unwrap();
    assert!(!done.pending);
    let result: serde_json::Value =
        serde_json::from_str(done.result_json.as_deref().unwrap()).unwrap();
    assert_eq!(result["ok"], true);
    f.cleanup().await;
}
