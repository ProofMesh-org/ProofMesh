use super::*;
use pm_data::PlannerWriteRepository;
use pm_domain::{PlannerActor, SetNodeDispatchDbParams};

#[tokio::test]
async fn finish_merge_queues_behind_dispatch_on_the_child_before_locking_root() {
    let Some(f) = queue_cas_fixture("pm_merge_order", 4).await else {
        return;
    };
    f.insert_task("t").await;
    sqlx::raw_sql(
        "UPDATE tasks SET owner_planner='owner', merge_version=1 WHERE task_id='t';
         INSERT INTO nodes(task_id,node_id,parent_node_id,status,statement,imports,glue_proof,verified_body)
         VALUES ('t','root',NULL,'DECOMPOSED','True','[]','by trivial',NULL),
                ('t','a','root','VERIFIED','True','[]',NULL,'by trivial')",
    )
    .execute(f.pool.pool())
    .await
    .unwrap();
    let task = f.repo.next_merge_task("").await.unwrap().unwrap();
    let dispatch = SetNodeDispatchDbParams {
        actor: PlannerActor {
            role: "planner".into(),
            member_id: Some("owner".into()),
        },
        actor_label: "owner".into(),
        node_ids: vec!["root".into(), "a".into()],
        paused: true,
        reason: "review".into(),
        category: "MANUAL".into(),
        force_release: false,
        expected_lease_epoch: None,
        now: 100.,
    };
    // Queue dispatch first on 'a', then merge behind dispatch's tuple lock.
    // A merge holding KEY SHARE on root would now deadlock on release.
    let mut gate = f.pool.begin_read_write().await.unwrap();
    let pid = sqlx::query_scalar("SELECT pg_backend_pid() FROM nodes WHERE node_id='a' FOR UPDATE")
        .fetch_one(&mut *gate)
        .await
        .unwrap();
    let (paused, merged) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(f.repo.set_node_dispatch(&dispatch), async {
            let planner = blocked_by(&mut gate, pid).await;
            let (result, ()) = tokio::join!(
                f.repo
                    .finish_merge(&task, Ok(("by trivial", "merge-order"))),
                async {
                    blocked_by(&mut gate, planner).await;
                    gate.commit().await.unwrap();
                }
            );
            result
        })
    })
    .await
    .expect("merge and dispatch must serialize");
    assert!(paused.unwrap().paused);
    assert!(merged.unwrap());
    f.cleanup().await;
}

#[tokio::test]
async fn rejected_proof_holds_node_while_waiting_for_job_after_rollback() {
    let Some(f) = queue_cas_fixture("pm_proof_order", 4).await else {
        return;
    };
    f.insert_task("t").await;
    f.insert_open_node("t", "leaf").await;
    let lease = f.claim("leaf", "Ada:1", "Ada", 100.).await;
    let job_id = format!("vj_{:032x}", 42);
    let job = external_reserve_req(
        "submit_proof",
        &job_id,
        "leaf",
        "t",
        "Ada:1",
        "Ada",
        lease.lease_epoch,
        lease.version,
        "sub",
        101.,
    );
    f.repo.reserve_external_job(&job).await.unwrap();
    let proof = verified_req(
        "leaf",
        "Ada:1",
        "Ada",
        lease.lease_epoch,
        lease.version,
        "sub",
        &job.request_digest,
        102.,
    );
    // Force the verified-leaf CAS to affect zero rows without detaching the job.
    sqlx::raw_sql(
        "CREATE FUNCTION reject_leaf() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN RETURN NULL; END; $$;
         CREATE TRIGGER reject_leaf BEFORE UPDATE ON nodes
         FOR EACH ROW WHEN (NEW.status='VERIFIED') EXECUTE FUNCTION reject_leaf()",
    )
    .execute(f.pool.pool())
    .await
    .unwrap();

    let mut gate = f.pool.begin_read_write().await.unwrap();
    let pid = sqlx::query_scalar(
        "SELECT pg_backend_pid() FROM external_verification_jobs WHERE job_id=$1 FOR UPDATE",
    )
    .bind(&job_id)
    .fetch_one(&mut *gate)
    .await
    .unwrap();
    let settle = || {
        f.repo
            .commit_verified_proof_and_complete_job(&proof, &job_id, "sub", None, 102.)
    };
    let (first, second) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(settle(), async {
            let winner = blocked_by(&mut gate, pid).await;
            let unlocked =
                sqlx::query("SELECT 1 FROM nodes WHERE node_id='leaf' FOR UPDATE SKIP LOCKED")
                    .fetch_optional(&mut *gate)
                    .await
                    .unwrap();
            assert!(
                unlocked.is_none(),
                "settlement reached the job without locking the node"
            );
            // The winner is now past ROLLBACK TO SAVEPOINT and waiting for the
            // job. A second settlement must queue on its node, not on our job.
            let (result, ()) = tokio::join!(settle(), async {
                blocked_by(&mut gate, winner).await;
                gate.commit().await.unwrap();
            });
            result
        })
    })
    .await
    .expect("both settlements must finish without deadlock");
    let settled = first.unwrap();
    assert!(!settled.pending);
    assert_eq!(second.unwrap().result_json, settled.result_json);
    let result: serde_json::Value =
        serde_json::from_str(settled.result_json.as_deref().unwrap()).unwrap();
    assert_eq!(result["execution_class"], "LEASE_CONFLICT");
    assert_eq!(
        f.session_tokens("leaf", lease.lease_epoch).await.0,
        "RELEASED"
    );
    f.cleanup().await;
}
