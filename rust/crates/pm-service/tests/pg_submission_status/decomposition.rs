use super::*;
use pm_data::AccountAdminRepository;
use std::time::Duration;

// Observe the actual lock queue before releasing the blocker. When a second
// transaction queues behind settlement, follow that specific PID as well.
async fn wait_for_blocked(holder: &mut sqlx::PgConnection, blocker: Option<i32>) -> i32 {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let waiting = sqlx::query_scalar(
                "SELECT pid FROM pg_locks WHERE NOT granted
                 AND COALESCE($1, pg_backend_pid()) = ANY(pg_blocking_pids(pid))",
            )
            .bind(blocker)
            .fetch_optional(&mut *holder)
            .await
            .unwrap();
            if let Some(pid) = waiting {
                return pid;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("expected a blocked transaction")
}

#[tokio::test]
async fn retained_child_serializes_with_instance_disable_and_revoke() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    let repo = PgRepositories::new(pool.clone());
    insert_task(&pool, "t").await;
    insert_leased(&pool, "t", "parent", "Ada:1", "Ada", 3).await;
    sqlx::query(
        "INSERT INTO prover_instances(member_id,slot,agent_id,enabled,session_hash)
                 VALUES ('Ada',1,'Ada:1',1,'session')",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let mut req = decomp_req(
        "submit_refinement",
        "parent",
        "Ada:1",
        "Ada",
        3,
        "sub",
        &["child"],
        &[],
        &"a".repeat(64),
    );
    req.keep_child_id = Some("child".into());

    // Without a quota, the instance must still be locked before the parent.
    let mut holder = pool.begin_read_write().await.unwrap();
    sqlx::query("UPDATE prover_instances SET enabled=0 WHERE agent_id='Ada:1'")
        .execute(&mut *holder)
        .await
        .unwrap();
    let disable = async {
        wait_for_blocked(&mut holder, None).await;
        sqlx::query("SELECT 1 FROM nodes WHERE node_id='parent' FOR UPDATE NOWAIT")
            .fetch_one(&mut *holder)
            .await
            .unwrap();
        holder.commit().await.unwrap();
    };
    let (result, ()) = tokio::join!(repo.commit_decomposition(&req), disable);
    assert!(matches!(result, Err(DataError::Conflict(msg)) if msg.contains("INSTANCE_STOPPING")));

    // Transfer wins the instance lock. Revocation must take its snapshot of
    // leased nodes only after the child and its session become visible.
    sqlx::query("UPDATE prover_instances SET enabled=1 WHERE agent_id='Ada:1'")
        .execute(pool.pool())
        .await
        .unwrap();
    req.max_active_leases_per_member = Some(1);
    let mut holder = pool.begin_read_write().await.unwrap();
    sqlx::query("SELECT 1 FROM nodes WHERE node_id='parent' FOR UPDATE")
        .fetch_one(&mut *holder)
        .await
        .unwrap();
    let revoke = async {
        let transfer = wait_for_blocked(&mut holder, None).await;
        let release = async {
            wait_for_blocked(&mut holder, Some(transfer)).await;
            holder.commit().await.unwrap();
        };
        let (result, ()) = tokio::join!(
            repo.prover_revoke("Ada", "Ada:1", "session", NOW + 20.0),
            release
        );
        result.unwrap();
    };
    let (result, ()) = tokio::join!(repo.commit_decomposition(&req), revoke);
    assert_eq!(result.unwrap().kept_claim.unwrap().node_id, "child");
    let row: (i32, String, Option<String>, String) = sqlx::query_as(
        "SELECT i.enabled,n.status,n.claimed_by,s.outcome FROM nodes n
         JOIN contribution_sessions s USING(node_id,lease_epoch)
         JOIN prover_instances i ON i.agent_id=s.agent_id WHERE n.node_id='child'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(row, (0, "OPEN".into(), None, "RELEASED".into()));
    assert!(repo.commit_decomposition(&req).await.unwrap().replayed);
    pool.close().await;
    cleanup.finish().await;
}

#[tokio::test]
async fn decomposition_and_full_auto_close_use_the_post_lock_lease_clock() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    let repo = PgRepositories::new(pool.clone());
    let op = "submit_refinement";
    for (number, node, auto_close, renew) in [
        (1, "expired", false, false),
        (2, "closed-expired", true, false),
        (3, "renewed", false, true),
        (4, "closed-renewed", true, true),
    ] {
        insert_task(&pool, node).await;
        insert_leased(&pool, node, node, "Ada", "Ada", 3).await;
        let id = reserve_job(&repo, number, op, node, node, "Ada", "Ada", 3, "sub", None).await;
        let job = repo.get_external_job(&id).await.unwrap().unwrap();
        let child = format!("{node}-child");
        let mut req = decomp_req(
            op,
            node,
            "Ada",
            "Ada",
            3,
            "sub",
            &[&child],
            &[],
            &job.request_digest,
        );
        req.now = EXPIRY - 0.03;
        if auto_close {
            req.children.clear();
            let plan = json!({"auto_close":[child]});
            repo.replace_decomposition_plan(&job, "inline", "{}", &plan.to_string(), NOW + 1.0)
                .await
                .unwrap()
                .unwrap();
        } else {
            req.keep_child_id = Some(child.clone());
        }
        let mut holder = pool.begin_read_write().await.unwrap();
        sqlx::query("UPDATE nodes SET lease_expires_at=$2 WHERE node_id=$1")
            .bind(node)
            .bind(if renew { EXPIRY + 600.0 } else { EXPIRY })
            .execute(&mut *holder)
            .await
            .unwrap();
        let release = async {
            wait_for_blocked(&mut holder, None).await;
            tokio::time::sleep(Duration::from_millis(100)).await;
            holder.commit().await.unwrap();
        };
        let (result, ()) = tokio::join!(
            repo.commit_decomposition_and_complete_job(&req, &id, "{}", None, req.now),
            release
        );
        let settled = result.unwrap();
        assert!(!settled.pending);
        assert!(settled.updated_at >= EXPIRY);
        let verdict: Value = serde_json::from_str(settled.result_json.as_deref().unwrap()).unwrap();
        let state: (String, String, Option<f64>, i64, Option<f64>) = sqlx::query_as(
            "SELECT n.status,s.outcome,s.ended_at,
                (SELECT count(*) FROM submission_receipts WHERE node_id=$1),
                (SELECT started_at FROM contribution_sessions WHERE node_id=$2)
             FROM nodes n JOIN contribution_sessions s USING(node_id,lease_epoch)
             WHERE n.node_id=$1",
        )
        .bind(node)
        .bind(&child)
        .fetch_one(pool.pool())
        .await
        .unwrap();
        if renew {
            assert_eq!(verdict["ok"], true, "{verdict}");
            let status = if auto_close { "VERIFIED" } else { "DECOMPOSED" };
            assert_eq!(
                state,
                (
                    status.into(),
                    status.into(),
                    Some(settled.updated_at),
                    1,
                    (!auto_close).then_some(settled.updated_at)
                )
            );
        } else {
            assert_eq!(verdict["execution_class"], "LEASE_CONFLICT");
            assert_eq!(state, ("LEASED".into(), "ACTIVE".into(), None, 0, None));
        }
    }
    pool.close().await;
    cleanup.finish().await;
}
